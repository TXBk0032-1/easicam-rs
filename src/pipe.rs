//! Control-pipe server (design doc §4.1, §4.3).
//!
//! The resident process listens on a byte-mode named pipe. Each client connection is
//! served on its own thread, which decodes frames and forwards them to the main loop
//! through a channel. [`Command::Ping`] and [`Command::Release`] wait for an answer.
//! The main loop answers a ping only while the UI thread takes messages, so a stalled
//! loop or a hung UI thread makes the ping fail (§5 看门狗).
//!
//! The pipe is private to the current user (DACL grants access to the user's SID
//! only) and to the current session (the session id is part of the name). A client
//! that stays silent for [`IDLE_TIMEOUT`] is disconnected, so idle clients cannot
//! hold every instance and lock the launcher out.

use crate::ipc::{self, Command, Request};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_CONNECTED, GetLastError,
    HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenMutexW,
    OpenProcessToken, OpenThread, PROCESS_SYNCHRONIZE, THREAD_TERMINATE,
};

/// 管道名称前缀，后接会话 ID 和用户 SID。
pub const PIPE_PREFIX: &str = r"\\.\pipe\easicam-control-v1";

/// How long a connection waits for the main loop to answer a ping. Longer than the
/// launcher's ping timeout, so the server never gives up before the client does.
pub const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

/// A client that sends no complete frame for this long is disconnected.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_INSTANCES: u32 = 4;
const BUF_SIZE: u32 = 4096;

/// Wait before retrying when a new instance cannot be created (all instances busy).
const BUSY_RETRY: Duration = Duration::from_millis(50);

/// NUL-terminated UTF-16 string for Win32 calls.
pub fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 管道命名空间在本机共享，用会话 ID 和用户 SID 区分不同登录实例。
pub fn pipe_name() -> io::Result<String> {
    Ok(format!(
        "{PIPE_PREFIX}-{}-{}",
        current_session()?,
        current_user_sid()?
    ))
}

pub(crate) fn current_session() -> io::Result<u32> {
    let mut session = 0u32;
    // SAFETY: `session` is a valid out-pointer.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(session)
}

/// Security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is plain memory owned by this value and only read by Win32.
unsafe impl Send for SecurityDescriptor {}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated with LocalAlloc by the conversion function, freed once.
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) fn current_user_sid() -> io::Result<String> {
    // SAFETY: GetCurrentProcess 返回当前进程的伪句柄。
    process_user_sid(unsafe { GetCurrentProcess() })
}

/// 读取有效进程句柄对应的用户 SID。
pub(crate) fn process_user_sid(process: HANDLE) -> io::Result<String> {
    // SAFETY: 调用方在查询期间持有进程句柄。令牌和 SID 字符串在退出时释放。
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let token = token.as_raw_handle();
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 缓冲区满足 TOKEN_USER 的对齐要求。
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);

        let mut s: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut s) == 0 {
            return Err(io::Error::last_os_error());
        }
        let n = (0..).take_while(|&i| *s.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s.cast());
        Ok(sid)
    }
}

/// DACL that allows only the current user: no access for other users, and none of the
/// default read access for Everyone / Anonymous.
fn current_user_only() -> io::Result<SecurityDescriptor> {
    let sddl = wide(&format!("D:P(A;;GA;;;{})", current_user_sid()?));
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated; `sd` is a valid out-pointer.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SecurityDescriptor(sd))
}

fn lock_name(pipe: &str) -> Vec<u16> {
    let pipe = pipe.rsplit('\\').next().unwrap_or(pipe);
    wide(&format!(r"Local\easicam-resident-{pipe}"))
}

/// 持有命名互斥量的唯一句柄，贯穿常驻进程的初始化和清理。
pub fn reserve_instance(pipe: &str) -> io::Result<OwnedHandle> {
    let name = lock_name(pipe);
    let sd = current_user_only()?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: 名称和安全描述符在调用期间有效。
    let (handle, error) = unsafe { (CreateMutexW(&sa, 0, name.as_ptr()), GetLastError()) };
    if handle.is_null() {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    // SAFETY: CreateMutexW 返回进程拥有的新句柄。
    let guard = unsafe { OwnedHandle::from_raw_handle(handle) };
    if error == ERROR_ALREADY_EXISTS {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(guard)
}

pub(crate) fn instance_reserved(pipe: &str) -> io::Result<bool> {
    let name = lock_name(pipe);
    // SAFETY: 名称以 NUL 结尾，在调用期间有效。
    let handle = unsafe { OpenMutexW(PROCESS_SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // SAFETY: 关闭 OpenMutexW 返回的新句柄。
    unsafe { CloseHandle(handle) };
    Ok(true)
}

fn create_instance(name: &[u16], first: bool, sd: &SecurityDescriptor) -> io::Result<File> {
    // 首个管道拒绝已经使用此名称的服务端。
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: `name` is NUL-terminated; `name`, `sa` and `sd` outlive the call.
    let h = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            mode,
            MAX_INSTANCES,
            BUF_SIZE,
            BUF_SIZE,
            0,
            &sa,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `h` is a new handle that nothing else owns.
    Ok(unsafe { File::from_raw_handle(h as _) })
}

/// A bound pipe: the first instance exists, so the name is taken and clients can connect.
pub struct Listener {
    name: Vec<u16>,
    first: File,
    sd: SecurityDescriptor,
    lifecycle: Lifecycle,
}

/// 由常驻主线程更新，让管道能在服务主循环之外报告启动和退出状态。
#[derive(Clone, Default)]
pub struct Lifecycle(Arc<Mutex<Option<Command>>>);

impl Lifecycle {
    pub fn starting(&self) {
        *self.0.lock().unwrap() = Some(Command::Starting);
    }

    pub fn ready(&self) {
        *self.0.lock().unwrap() = None;
    }

    pub fn stopping(&self) {
        *self.0.lock().unwrap() = Some(Command::Stopping);
    }

    fn ping_reply(&self) -> Option<Command> {
        *self.0.lock().unwrap()
    }
}

/// Create the first instance of `name`. Fails if another server already owns the name.
///
/// Binding is separate from [`Listener::serve`] so the caller learns synchronously
/// whether it is the only resident process.
pub fn bind(name: &str) -> io::Result<Listener> {
    let name = wide(name);
    let sd = current_user_only()?;
    let first = create_instance(&name, true, &sd)?;
    Ok(Listener {
        name,
        first,
        sd,
        lifecycle: Lifecycle::default(),
    })
}

impl Listener {
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle.clone()
    }

    /// Accept connections forever and forward commands to `tx`.
    ///
    /// 管道暂时满员时稍后再尝试创建新的监听实例。
    pub fn serve(self, tx: Sender<Request>) {
        let mut next = Some(self.first);
        loop {
            let pipe = match next.take() {
                Some(pipe) => pipe,
                None => match create_instance(&self.name, false, &self.sd) {
                    Ok(pipe) => pipe,
                    Err(_) => {
                        thread::sleep(BUSY_RETRY);
                        continue;
                    }
                },
            };
            let h = pipe.into_raw_handle();
            // SAFETY: `h` is a valid pipe instance handle we own.
            let connected = unsafe { ConnectNamedPipe(h as HANDLE, std::ptr::null_mut()) };
            // SAFETY: GetLastError has no preconditions; ownership of `h` moves back into a File.
            let ok = connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
            let file = unsafe { File::from_raw_handle(h) };
            if !ok {
                continue;
            }
            let tx = tx.clone();
            let lifecycle = self.lifecycle.clone();
            thread::spawn(move || handle_connection(file, tx, &lifecycle));
        }
    }
}

/// Bind `name` and serve it. Returns only if binding fails.
pub fn serve_on(name: &str, tx: Sender<Request>) -> io::Result<()> {
    bind(name)?.serve(tx);
    Ok(())
}

/// Handle to a thread, closed on drop.
struct ThreadHandle(HANDLE);

// SAFETY: a thread handle may be used from any thread.
unsafe impl Send for ThreadHandle {}

impl ThreadHandle {
    /// Handle to the calling thread with the access CancelSynchronousIo needs.
    fn current() -> Option<Self> {
        // SAFETY: plain Win32 call.
        let h = unsafe { OpenThread(THREAD_TERMINATE, 0, GetCurrentThreadId()) };
        (!h.is_null()).then_some(Self(h))
    }
}

impl Drop for ThreadHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned by this value.
        unsafe { CloseHandle(self.0) };
    }
}

/// Serve one client until it disconnects, sends a malformed frame or goes idle.
fn handle_connection(mut file: File, tx: Sender<Request>, lifecycle: &Lifecycle) {
    let closing = Arc::new(AtomicBool::new(false));
    let (activity, idle) = channel();
    if let Some(me) = ThreadHandle::current() {
        let closing = closing.clone();
        thread::spawn(move || idle_watch(me, idle, &closing));
    }

    loop {
        if closing.load(Ordering::SeqCst) {
            return;
        }
        let cmd = match ipc::read_frame(&mut file) {
            Ok(Some(Ok(cmd))) => cmd,
            // Clean EOF, I/O error (including a cancelled read), or a bad frame.
            _ => return,
        };
        let _ = activity.send(if cmd == Command::Release {
            Duration::from_secs(6)
        } else {
            IDLE_TIMEOUT
        });
        if matches!(cmd, Command::Ping | Command::QuitIfIdle)
            && let Some(reply) = lifecycle.ping_reply()
        {
            if ipc::write_command(&mut file, reply).is_err() {
                return;
            }
            continue;
        }
        let (reply_tx, reply_rx) = channel();
        if tx
            .send(Request {
                cmd,
                reply: reply_tx,
            })
            .is_err()
        {
            // Main loop is gone; nothing left to serve.
            return;
        }
        if matches!(cmd, Command::Ping | Command::Release | Command::QuitIfIdle) {
            let timeout = if cmd == Command::Release {
                std::time::Duration::from_secs(4)
            } else {
                REPLY_TIMEOUT
            };
            match reply_rx.recv_timeout(timeout) {
                Ok(answer) => {
                    if ipc::write_command(&mut file, answer).is_err() {
                        return;
                    }
                }
                // Main loop did not answer in time: close, the launcher will treat
                // this as unresponsive.
                Err(_) => return,
            }
            let _ = activity.send(IDLE_TIMEOUT);
        }
    }
}

/// Cancel the connection thread's blocking I/O once no frame has arrived for
/// [`IDLE_TIMEOUT`]. Returns when the connection thread finishes.
fn idle_watch(conn: ThreadHandle, activity: Receiver<Duration>, closing: &AtomicBool) {
    let mut timeout = IDLE_TIMEOUT;
    loop {
        match activity.recv_timeout(timeout) {
            Ok(next) => {
                timeout = next;
            }
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    closing.store(true, Ordering::SeqCst);
    // The connection thread may be between the flag check and its next read, where a
    // cancel finds nothing to cancel; repeat until it exits.
    loop {
        // SAFETY: `conn` is a valid thread handle with THREAD_TERMINATE access.
        unsafe { CancelSynchronousIo(conn.0) };
        if let Err(RecvTimeoutError::Disconnected) = activity.recv_timeout(BUSY_RETRY) {
            return;
        }
    }
}

#[cfg(test)]
#[path = "fuzz/pipe.rs"]
mod fuzz;
