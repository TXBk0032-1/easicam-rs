//! 启动器看门狗（设计文档 §5「崩溃即恢复」）。
//!
//! 启动时将唤起命令排队，退出时等待进程结束，重复确认无响应后才重启。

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
const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const RECHECK_UNRESPONSIVE: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const QUIT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum Probe {
    /// No resident process owns the pipe.
    NoServer,
    /// The resident process answered the ping. The connection is kept for the next command.
    Alive(File),
    /// 管道可接收命令，常驻进程将在初始化后处理。
    Starting(File),
    /// 常驻进程已进入退出流程。
    Stopping(ServerProcess),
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
        Ok(Ok(Some(Ok(Command::Starting)))) => Ok(Probe::Starting(file)),
        Ok(Ok(Some(Ok(Command::Stopping)))) => Ok(Probe::Stopping(process)),
        _ => Ok(Probe::Unresponsive(process)),
    }
}

/// Probe the production pipe name for this session.
pub fn probe(timeout: Duration) -> io::Result<Probe> {
    probe_on(&pipe_name()?, timeout)
}

/// 请求常驻进程正常退出，并等待 Windows 确认该进程已结束。
pub fn quit() -> io::Result<bool> {
    quit_on(&pipe_name()?, QUIT_TIMEOUT)
}

/// [`quit`] 的指定管道版本。
pub fn quit_on(name: &str, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match connect(name, left.min(PING_TIMEOUT))? {
            Connection::NoServer => return Ok(false),
            Connection::Connected(mut file, process) => {
                // 即使 UI 忙或正在初始化，管道仍能排队接收退出命令。
                let (sent, result) = channel();
                thread::spawn(move || {
                    let _ = sent.send(ipc::write_command(&mut file, Command::Quit));
                });
                let left = deadline.saturating_duration_since(Instant::now());
                match result.recv_timeout(left) {
                    Ok(Err(error)) if !process.wait(Duration::ZERO)? => return Err(error),
                    Err(_) if !process.wait(Duration::ZERO)? => return Err(quit_timeout()),
                    _ => {}
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if process.wait(left)? {
                    return Ok(true);
                }
                return Err(quit_timeout());
            }
            Connection::Busy if Instant::now() < deadline => thread::sleep(RETRY_INTERVAL),
            Connection::Busy => return Err(quit_timeout()),
        }
    }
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
    let first = probe_on(name, timeout)?;
    let mut original_process = None;
    let probe = if let Probe::Unresponsive(process) = first {
        thread::sleep(RECHECK_UNRESPONSIVE);
        original_process = Some(process);
        probe_on(name, timeout)?
    } else {
        first
    };
    match probe {
        Probe::Alive(mut file) | Probe::Starting(mut file) => {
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
            if let Some(original) = original_process
                && original.id() == process.id()
                && !original.wait(Duration::ZERO)?
            {
                process.terminate()?;
                spawn()?;
                show_when_ready(name, timeout, show)?;
                return Ok(Outcome::Restarted);
            }
            show_when_ready(name, timeout, show)?;
            Ok(Outcome::Shown)
        }
        Probe::Stopping(process) => {
            if !process.wait(QUIT_TIMEOUT)? {
                return Err(quit_timeout());
            }
            spawn()?;
            show_when_ready(name, timeout, show)?;
            Ok(Outcome::Started)
        }
    }
}

/// 等待管道可以接收命令，再发送本次的唤起命令。
fn show_when_ready(name: &str, timeout: Duration, show: Command) -> io::Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Probe::Alive(mut file) | Probe::Starting(mut file) = probe_on(name, timeout)? {
            return ipc::write_command(&mut file, show);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident process did not start",
            ));
        }
        thread::sleep(RETRY_INTERVAL);
    }
}

fn quit_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "resident process did not exit")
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
