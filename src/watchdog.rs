//! Launcher-side watchdog (design doc §5 "崩溃即恢复").
//!
//! The launcher connects to the resident process and sends a ping. If no pong arrives
//! within the timeout, the resident process is considered hung: it is terminated and
//! started again. The restart costs one cold start, and there is no separate daemon.

use crate::ipc::{self, Command};
use crate::pipe::{current_user_sid, pipe_name, process_user_sid, wide};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE,
    GetLastError, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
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
    /// 已核验服务端的身份，但它未能及时响应。
    Unresponsive(ServerProcess),
    /// A server exists but every instance is taken, so there is no free one to
    /// connect to in time. Not hung: its idle clients time out, and an instance frees up.
    Busy,
}

#[derive(Debug)]
pub struct ServerProcess {
    id: u32,
    handle: OwnedHandle,
}

impl ServerProcess {
    fn from_pipe(file: &File) -> io::Result<Self> {
        let mut id = 0;
        // SAFETY: file 持有有效的管道句柄，id 是有效的输出参数。
        if unsafe { GetNamedPipeServerProcessId(file.as_raw_handle(), &mut id) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let handle = open_process(id, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)?;
        if process_user_sid(handle.as_raw_handle())? != current_user_sid()? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "resident pipe server belongs to another user",
            ));
        }
        Ok(Self { id, handle })
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        wait_for_exit(&self.handle, timeout)
    }

    fn terminate(&self) -> io::Result<()> {
        let handle = open_process(self.id, PROCESS_TERMINATE);
        // 只有原进程仍在运行时才使用新句柄，防止 PID 重用时终止另一个进程。
        if self.wait(Duration::ZERO)? {
            return Ok(());
        }
        let handle = handle?;
        // SAFETY: handle 是已核验服务端进程的终止句柄。
        if unsafe { TerminateProcess(handle.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();
            if !self.wait(Duration::ZERO)? {
                return Err(error);
            }
        }
        if !self.wait(Duration::from_millis(u64::from(EXIT_WAIT_MS)))? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "killed process did not exit",
            ));
        }
        Ok(())
    }
}

fn open_process(id: u32, access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: 返回空指针表示失败，其他返回值是调用方拥有的新句柄。
    let handle = unsafe { OpenProcess(access, 0, id) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn wait_for_exit(handle: &OwnedHandle, timeout: Duration) -> io::Result<bool> {
    let timeout_ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    // SAFETY: handle 是调用方持有且具有 SYNCHRONIZE 权限的进程句柄。
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

enum Connection {
    NoServer,
    Busy,
    Connected(File, ServerProcess),
}

fn connect(name: &str, timeout: Duration) -> io::Result<Connection> {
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
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break h;
        }
        // SAFETY: GetLastError has no preconditions.
        match unsafe { GetLastError() } {
            ERROR_FILE_NOT_FOUND => return Ok(Connection::NoServer),
            ERROR_ACCESS_DENIED => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "access denied to the resident control pipe",
                ));
            }
            ERROR_PIPE_BUSY => {
                let left = connect_deadline.saturating_duration_since(Instant::now());
                // 0 would mean "the server's default timeout", so wait at least 1 ms.
                let left_ms = (left.as_millis() as u32).max(1);
                // SAFETY: `wname` is NUL-terminated.
                let waited = unsafe { WaitNamedPipeW(wname.as_ptr(), left_ms) };
                if waited == 0 || Instant::now() >= connect_deadline {
                    return Ok(Connection::Busy);
                }
            }
            _ => return Err(io::Error::last_os_error()),
        }
    };

    // SAFETY: `handle` was just created by CreateFileW and nothing else owns it.
    let file = unsafe { File::from_raw_handle(handle as _) };
    let process = ServerProcess::from_pipe(&file)?;
    Ok(Connection::Connected(file, process))
}

/// 连接已核验的服务端并探测状态。连接与 Ping 各有独立的超时预算。
pub fn probe_on(name: &str, timeout: Duration) -> io::Result<Probe> {
    let (file, process) = match connect(name, timeout)? {
        Connection::NoServer => return Ok(Probe::NoServer),
        Connection::Busy => return Ok(Probe::Busy),
        Connection::Connected(file, process) => (file, process),
    };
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
        _ => Ok(Probe::Unresponsive(process)),
    }
}

/// Probe the production pipe name for this session.
pub fn probe(timeout: Duration) -> io::Result<Probe> {
    probe_on(&pipe_name()?, timeout)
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
        Probe::Unresponsive(process) => {
            process.terminate()?;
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
            Probe::NoServer | Probe::Busy | Probe::Unresponsive(_) if Instant::now() < deadline => {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminate_waits_for_the_process_handle() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let process = ServerProcess {
            id: child.id(),
            handle: open_process(child.id(), PROCESS_SYNCHRONIZE).unwrap(),
        };
        process.terminate().unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }
}
