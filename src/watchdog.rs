//! 启动器看门狗（设计文档 §5「崩溃即恢复」）。
//!
//! 等待常驻进程就绪后再唤起，退出和无响应时都以进程句柄确认恢复目标。

use crate::ipc::{self, Command};
use crate::pipe::{
    current_session, current_user_sid, instance_reserved, pipe_name, process_user_sid, wide,
};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_NO_DATA,
    ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeServerProcessId, GetNamedPipeServerSessionId, PeekNamedPipe, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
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
    /// 已核验的常驻进程正在初始化。
    Starting(ServerProcess),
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
    fn from_pipe(file: &File) -> io::Result<Option<Self>> {
        let mut id = 0;
        let mut session = 0;
        // SAFETY: 管道句柄和两个输出指针在调用期间有效。
        unsafe {
            if GetNamedPipeServerProcessId(file.as_raw_handle(), &mut id) == 0
                || GetNamedPipeServerSessionId(file.as_raw_handle(), &mut session) == 0
            {
                let error = io::Error::last_os_error();
                return if pipe_closed(&error) {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
        }
        let handle = match open_process(id, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
        {
            Ok(handle) => handle,
            Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let process = Self { id, handle };
        let peer = process.handle.as_raw_handle();
        let verified = (|| -> io::Result<bool> {
            Ok(session == current_session()?
                && process_user_sid(peer)? == current_user_sid()?
                && file_identity(&process_image(peer)?)?
                    == file_identity(&std::env::current_exe()?)?)
        })();
        if process.wait(Duration::ZERO)? {
            return Ok(None);
        }
        // 已关闭的连接可能仍有旧 PID，先确认对端仍握有这个管道。
        // SAFETY: 管道句柄有效，只检查连接是否可读，无需输出缓冲区。
        if unsafe {
            PeekNamedPipe(
                file.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            return if pipe_closed(&error) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        if !verified? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unexpected resident pipe server",
            ));
        }
        Ok(Some(process))
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        wait_for_exit(&self.handle, timeout)
    }

    fn terminate(&self) -> io::Result<()> {
        if self.id == std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "resident pipe belongs to the launcher",
            ));
        }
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

/// 用映像文件的卷号和文件索引验证身份，兼容大小写、长短路径和硬链接。
pub(crate) fn file_identity(path: &Path) -> io::Result<(u32, u32, u32)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .open(path)?;
    // SAFETY: 结构体全零有效，句柄和输出缓冲区在调用期间有效。
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

fn process_image(process: HANDLE) -> io::Result<PathBuf> {
    let mut name = vec![0u16; 32_768];
    let mut len = name.len() as u32;
    // SAFETY: 进程句柄和 UTF-16 输出缓冲区在调用期间有效。
    if unsafe { QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&name[..len as usize]).into())
}

fn pipe_closed(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        matches!(
            code as u32,
            ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
        )
    })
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
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_FILE_NOT_FOUND) => return disconnected(name),
            Some(ERROR_PIPE_BUSY) => {
                let left = connect_deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(Connection::Busy);
                }
                // 零表示使用管道默认值，显式等待至少一毫秒。
                let left_ms = left.as_millis().clamp(1, u128::from(u32::MAX - 1)) as u32;
                // SAFETY: `wname` is NUL-terminated.
                let waited = unsafe { WaitNamedPipeW(wname.as_ptr(), left_ms) };
                if waited == 0 {
                    let error = io::Error::last_os_error();
                    return match error.raw_os_error().map(|code| code as u32) {
                        Some(ERROR_FILE_NOT_FOUND) => disconnected(name),
                        Some(ERROR_SEM_TIMEOUT) => Ok(Connection::Busy),
                        _ => Err(error),
                    };
                }
            }
            _ if pipe_closed(&error) => return disconnected(name),
            _ => return Err(error),
        }
    };

    // SAFETY: `handle` was just created by CreateFileW and nothing else owns it.
    let file = unsafe { File::from_raw_handle(handle as _) };
    let Some(process) = ServerProcess::from_pipe(&file)? else {
        return disconnected(name);
    };
    Ok(Connection::Connected(file, process))
}

fn disconnected(name: &str) -> io::Result<Connection> {
    if instance_reserved(name)? {
        return Ok(Connection::Busy);
    }
    Ok(Connection::NoServer)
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
        Ok(Ok(Some(Ok(Command::Starting)))) => Ok(Probe::Starting(process)),
        Ok(Ok(Some(Ok(Command::Stopping)))) => Ok(Probe::Stopping(process)),
        _ if process.wait(Duration::ZERO)? => match disconnected(name)? {
            Connection::Busy => Ok(Probe::Busy),
            _ => Ok(Probe::NoServer),
        },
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

/// 安装程序只可结束空闲常驻。true 表示没有进程或已确认退出，false 表示课堂仍开着。
pub fn prepare_upgrade() -> io::Result<bool> {
    prepare_upgrade_on(&pipe_name()?, QUIT_TIMEOUT)
}

pub fn prepare_upgrade_on(name: &str, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    let (mut file, process) = match connect(name, timeout.min(PING_TIMEOUT))? {
        Connection::NoServer => return Ok(true),
        Connection::Busy => return Err(quit_timeout()),
        Connection::Connected(file, process) => (file, process),
    };
    let (tx, rx) = channel();
    thread::spawn(move || {
        let result = ipc::write_command(&mut file, Command::QuitIfIdle)
            .and_then(|()| ipc::read_frame(&mut file));
        let _ = tx.send(result);
    });
    let left = || deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(left()) {
        Ok(Ok(Some(Ok(Command::ClassActive)))) => return Ok(false),
        Ok(Ok(Some(Ok(Command::Starting)))) => return Err(io::ErrorKind::WouldBlock.into()),
        // 进程可能比回包先结束，必须以操作系统确认的退出为准。
        _ => {}
    }
    if process.wait(left())? {
        Ok(true)
    } else {
        Err(quit_timeout())
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    Starting,
    Unresponsive,
}

fn send_show(file: &mut File, show: Command) -> io::Result<()> {
    let mut id = 0;
    // SAFETY: 管道已完成身份核验，id 是有效的输出参数。
    unsafe {
        if GetNamedPipeServerProcessId(file.as_raw_handle(), &mut id) != 0 {
            let _ = AllowSetForegroundWindow(id);
        }
    }
    ipc::write_command(file, show)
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

pub fn launch_from_whiteboard(
    spawn: impl Fn() -> io::Result<()>,
    timeout: Duration,
) -> io::Result<Outcome> {
    launch_command_on(&pipe_name()?, spawn, timeout, Command::ShowFromWhiteboard)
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
    launch_command_on(name, spawn, timeout, show)
}

fn launch_command_on(
    name: &str,
    spawn: impl Fn() -> io::Result<()>,
    timeout: Duration,
    show: Command,
) -> io::Result<Outcome> {
    let mut outcome = Outcome::Shown;
    let mut deadline = Instant::now() + START_TIMEOUT;
    let mut suspect: Option<(ServerProcess, Failure, Instant)> = None;
    loop {
        let fault = match probe_on(name, timeout)? {
            Probe::Alive(mut file) => {
                match send_show(&mut file, show) {
                    Ok(()) => return Ok(outcome),
                    Err(error) if pipe_closed(&error) => {}
                    Err(error) => return Err(error),
                }
                None
            }
            Probe::NoServer if outcome == Outcome::Shown => {
                spawn()?;
                outcome = Outcome::Started;
                deadline = Instant::now() + START_TIMEOUT;
                suspect = None;
                None
            }
            Probe::NoServer | Probe::Busy => None,
            Probe::Stopping(process) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if process.wait(left.min(QUIT_TIMEOUT))? {
                    // 另一个同时唤起的启动器可能已经创建新实例，先重新探测。
                    suspect = None;
                } else {
                    if outcome == Outcome::Restarted {
                        return Err(quit_timeout());
                    }
                    process.terminate()?;
                    spawn()?;
                    outcome = Outcome::Restarted;
                    deadline = Instant::now() + START_TIMEOUT;
                    suspect = None;
                }
                None
            }
            Probe::Unresponsive(process) => Some((process, Failure::Unresponsive)),
            Probe::Starting(process) => Some((process, Failure::Starting)),
        };
        if let Some((process, failure)) = fault {
            let now = Instant::now();
            if let Some((previous, earlier_failure, since)) = &suspect
                && previous.id == process.id
                && *earlier_failure == failure
                && !previous.wait(Duration::ZERO)?
            {
                let should_restart = match failure {
                    Failure::Starting => now >= deadline,
                    Failure::Unresponsive => now.duration_since(*since) >= RECHECK_UNRESPONSIVE,
                };
                if should_restart && outcome != Outcome::Restarted {
                    process.terminate()?;
                    spawn()?;
                    outcome = Outcome::Restarted;
                    deadline = Instant::now() + START_TIMEOUT;
                    suspect = None;
                }
            } else {
                suspect = Some((process, failure, now));
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "resident process did not become ready",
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
