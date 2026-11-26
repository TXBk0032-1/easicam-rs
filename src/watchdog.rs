//! Launcher-side watchdog (design doc §5 "崩溃即恢复").
//!
//! The launcher connects to the resident process and sends a ping. If no pong arrives
//! within the timeout, the resident process is considered hung: it is terminated and
//! started again. The restart costs one cold start, and there is no separate daemon.

use crate::ipc::{self, Command};
use crate::pipe::{pipe_name, wide};
use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, GetLastError,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

/// Default ping timeout from the design doc (200 ms).
pub const PING_TIMEOUT: Duration = Duration::from_millis(200);

/// How long to wait for a killed process to exit before starting a new one.
const EXIT_WAIT_MS: u32 = 3_000;

#[derive(Debug)]
pub enum Probe {
    /// No resident process owns the pipe.
    NoServer,
    /// The resident process answered the ping. The connection is kept for the next command.
    Alive(File),
    /// A server exists but did not answer in time. `pid` is the server's process id,
    /// if it could be read from the pipe.
    Unresponsive { pid: Option<u32> },
    /// A server exists but every instance is taken, so there is no free one to
    /// connect to in time. Not hung: its idle clients time out, and an instance frees up.
    Busy,
}

/// Connect to the pipe on `name`, ping it, and report the result.
///
/// Waiting for a free instance and waiting for the pong each get `timeout`, so a slow
/// connect never eats into the ping budget.
pub fn probe_on(name: &str, timeout: Duration) -> io::Result<Probe> {
    let wname = wide(name);
    let connect_deadline = Instant::now() + timeout;

    let handle = loop {
        // SAFETY: `wname` is NUL-terminated and outlives the call.
        let h = unsafe {
            CreateFileW(
                wname.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break h;
        }
        // SAFETY: GetLastError has no preconditions.
        match unsafe { GetLastError() } {
            ERROR_FILE_NOT_FOUND => return Ok(Probe::NoServer),
            ERROR_PIPE_BUSY => {
                let left = connect_deadline.saturating_duration_since(Instant::now());
                // 0 would mean "the server's default timeout", so wait at least 1 ms.
                let left_ms = (left.as_millis() as u32).max(1);
                // SAFETY: `wname` is NUL-terminated.
                let waited = unsafe { WaitNamedPipeW(wname.as_ptr(), left_ms) };
                if waited == 0 || Instant::now() >= connect_deadline {
                    return Ok(Probe::Busy);
                }
            }
            _ => return Err(io::Error::last_os_error()),
        }
    };

    let mut server_pid = 0u32;
    // SAFETY: `handle` is a valid pipe handle and `server_pid` is a valid out-pointer.
    let pid = match unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) } {
        0 => None,
        _ => Some(server_pid),
    };

    // SAFETY: `handle` was just created by CreateFileW and nothing else owns it.
    let file = unsafe { File::from_raw_handle(handle as _) };
    let (tx, rx) = channel();
    let mut ping_file = file.try_clone()?;
    // The ping runs on its own thread so a hung server cannot block the caller past
    // the timeout. If the server hangs, the thread stays blocked until the process is killed.
    thread::spawn(move || {
        let result = ipc::write_command(&mut ping_file, Command::Ping)
            .and_then(|_| ipc::read_frame(&mut ping_file));
        let _ = tx.send(result);
    });

    match rx.recv_timeout(timeout) {
        Ok(Ok(Some(Ok(Command::Pong)))) => Ok(Probe::Alive(file)),
        _ => Ok(Probe::Unresponsive { pid }),
    }
}

/// Probe the production pipe name for this session.
pub fn probe(timeout: Duration) -> io::Result<Probe> {
    probe_on(&pipe_name()?, timeout)
}

/// Terminate `pid` and wait until it has exited, so its pipe instances are gone before
/// a new resident process creates the same name.
pub fn kill_process(pid: u32) -> io::Result<()> {
    // SAFETY: plain Win32 calls; the handle is closed on every path below.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let killed = TerminateProcess(h, 1);
        if killed == 0 {
            let err = io::Error::last_os_error();
            CloseHandle(h);
            return Err(err);
        }
        let waited = WaitForSingleObject(h, EXIT_WAIT_MS);
        CloseHandle(h);
        if waited != WAIT_OBJECT_0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "killed process did not exit",
            ));
        }
    }
    Ok(())
}

/// What the launcher did, for the caller to log.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A resident process was running; `Show` was sent to it.
    Shown,
    /// Nothing was running; a new resident process was started.
    Started,
    /// The running process was hung; it was killed and a new one was started.
    Restarted,
}

/// Ensure a healthy resident process exists and ask it to show the window.
///
/// `spawn` starts a new resident process. `timeout` is the ping timeout.
pub fn launch(
    spawn: impl Fn() -> io::Result<()>,
    timeout: Duration,
    debug: bool,
) -> io::Result<Outcome> {
    launch_on(&pipe_name()?, spawn, timeout, debug)
}

/// [`launch`] on the pipe `name`.
pub fn launch_on(
    name: &str,
    spawn: impl Fn() -> io::Result<()>,
    timeout: Duration,
    debug: bool,
) -> io::Result<Outcome> {
    let show = if debug {
        Command::ShowDebug
    } else {
        Command::Show
    };
    match probe_on(name, timeout)? {
        Probe::Alive(mut file) => {
            ipc::write_command(&mut file, show)?;
            Ok(Outcome::Shown)
        }
        Probe::NoServer => {
            spawn()?;
            show_when_ready(name, timeout, show)?;
            Ok(Outcome::Started)
        }
        Probe::Busy => {
            // The running process is fine; wait for an instance and show it there.
            show_when_ready(name, timeout, show)?;
            Ok(Outcome::Shown)
        }
        Probe::Unresponsive { pid } => {
            if let Some(pid) = pid {
                kill_process(pid)?;
            }
            spawn()?;
            show_when_ready(name, timeout, show)?;
            Ok(Outcome::Restarted)
        }
    }
}

/// 等待常驻进程响应，再发送本次的唤起命令。
fn show_when_ready(name: &str, timeout: Duration, show: Command) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match probe_on(name, timeout)? {
            Probe::Alive(mut file) => return ipc::write_command(&mut file, show),
            Probe::NoServer | Probe::Busy | Probe::Unresponsive { .. }
                if Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(50));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "resident process did not start",
                ));
            }
        }
    }
}
