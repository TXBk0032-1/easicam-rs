//! SC06 的实体键、灯光状态和固件心跳。报文、消抖和握手沿用 4419 的
//! CommonHidComponent.DataProcess 与 Regist。

use crate::device_control::{
    GET_LED_LIGHT, GET_MCU_VERSION, HEARTBEAT_RESPONSE, LightState, TOUCH_LED_OFF, TOUCH_LED_ON,
    output_report,
};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_CAPS, HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetCaps, PHIDP_PREPARSED_DATA,
};
use windows::core::{Error, HRESULT, Result};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::Threading::CreateEventW;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// 4419 的 HidLibrary.WriteAsync 超时。
const WRITE_TIMEOUT_MS: u32 = 500;
const REOPEN_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKey {
    ZoomIn,
    ZoomOut,
    ToggleMinimize,
    RotateCounterClockwise,
    Capture,
}

/// 会话处理的非按键报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// 04/01 固件询问主机是否在线。
    Heartbeat,
    /// 02 回复灯光查询，05 通知状态变化，包括实体灯键。
    Light { on: bool, level: Option<u8> },
    /// 06 MCU 固件版本，四字节十六进制。
    McuVersion(String),
}

/// Windows 报文保留首字节报告 ID。沿用 HidLibrary 的解析方式，从第二字节校验按键前缀。
pub fn parse_report(report: &[u8]) -> Option<DeviceKey> {
    if report.len() < 5 || report[1..4] != [0xBB, 0xCC, 1] {
        return None;
    }
    match report[4] {
        1 => Some(DeviceKey::ZoomIn),
        2 => Some(DeviceKey::ZoomOut),
        3 => Some(DeviceKey::ToggleMinimize),
        4 => Some(DeviceKey::RotateCounterClockwise),
        5 => Some(DeviceKey::Capture),
        _ => None,
    }
}

/// 保留报告 ID 后，第 3、4、7 个索引分别是命令、子命令和第一个数据字节。
pub fn parse_notice(report: &[u8]) -> Option<Notice> {
    if report.len() < 5 || report[1..3] != [0xBB, 0xCC] {
        return None;
    }
    match report[3] {
        2 if report.len() > 9 => Some(Notice::Light {
            on: report[7] == 1,
            level: Some(report[8]),
        }),
        5 if report.len() >= 9 => Some(Notice::Light {
            on: report[7] == 1,
            level: None,
        }),
        4 if report[4] == 1 => Some(Notice::Heartbeat),
        6 if report.len() >= 13 => Some(Notice::McuVersion(
            report[7..11].iter().map(|b| format!("{b:02X}")).collect(),
        )),
        _ => None,
    }
}

/// 按键接收器在设备重连期间保持有效。释放时通知工作线程取消读取并关闭句柄。
pub struct KeyReceiver {
    state: Arc<Mutex<Selection>>,
    worker: Thread,
    events: mpsc::Receiver<(Arc<LightState>, DeviceKey)>,
}

#[derive(Clone)]
struct Target {
    link: String,
    pid: u16,
    light: Arc<LightState>,
}

struct Selection {
    stopped: bool,
    target: Option<Target>,
}

impl Selection {
    fn has_light(&self, light: &Arc<LightState>) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| Arc::ptr_eq(&target.light, light))
    }
}

struct Connection {
    handle: HANDLE,
    input_len: usize,
    /// 以只读方式打开时没有可写报文。
    output_len: Option<usize>,
}

impl KeyReceiver {
    pub fn open(video_link: &str) -> Result<Self> {
        Self::open_with_notify(video_link, Arc::default(), || {})
    }

    /// 按键入队后通知窗口。设备发现、打开与重试均在工作线程执行。
    pub fn open_with_notify(
        video_link: &str,
        light: Arc<LightState>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (_, pid) = crate::camera::usb_ids(video_link)
            .filter(|_| crate::camera::presenter_model(video_link).is_some())
            .ok_or_else(|| failure("Unsupported physical-key camera"))?;
        let state = Arc::new(Mutex::new(Selection {
            stopped: false,
            target: Some(Target {
                link: video_link.to_owned(),
                pid,
                light,
            }),
        }));
        let worker_state = state.clone();
        // 限制窗口滞留的按键数量。
        let (tx, events) = mpsc::sync_channel(32);
        let worker = thread::Builder::new()
            .name("camera-keys".into())
            .spawn(move || run_worker(&worker_state, tx, notify))
            .map_err(|e| failure(&format!("Could not start camera key reader: {e}")))?;
        Ok(Self {
            state,
            worker: worker.thread().clone(),
            events,
        })
    }

    pub fn try_recv(&self) -> std::result::Result<DeviceKey, mpsc::TryRecvError> {
        self.try_recv_with_light().map(|(_, key)| key)
    }

    pub(crate) fn try_recv_with_light(
        &self,
    ) -> std::result::Result<(Arc<LightState>, DeviceKey), mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub(crate) fn select(&self, camera: Option<(&str, Arc<LightState>)>) {
        let mut state = self.state.lock().unwrap();
        match camera {
            Some((link, light)) if !state.has_light(&light) => {
                let (_, pid) = crate::camera::usb_ids(link).expect("validated presenter path");
                state.target = Some(Target {
                    link: link.to_owned(),
                    pid,
                    light,
                });
            }
            None if state.target.is_some() => state.target = None,
            _ => return,
        }
        self.worker.unpark();
    }
}

impl Drop for KeyReceiver {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.target = None;
        self.worker.unpark();
    }
}

impl Connection {
    fn open(video_link: &str, pid: u16) -> Result<Self> {
        let path = crate::device_control::matching_hid_path(video_link, pid)?;
        let wide = path.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        unsafe {
            let open = |access| {
                CreateFileW(
                    wide.as_ptr(),
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            let mut writable = true;
            let mut handle = open(GENERIC_READ | GENERIC_WRITE);
            if handle == INVALID_HANDLE_VALUE {
                crate::diagnostic!(
                    "SC06 HID write access refused ({}); keys only, no heartbeat or lamp sync",
                    Error::from_thread()
                );
                writable = false;
                handle = open(GENERIC_READ);
            }
            if handle == INVALID_HANDLE_VALUE {
                return Err(Error::from_thread());
            }
            let caps = match report_caps(handle) {
                Ok(caps) => caps,
                Err(e) => {
                    CloseHandle(handle);
                    return Err(e);
                }
            };
            Ok(Self {
                handle,
                input_len: caps.InputReportByteLength as usize,
                output_len: (writable && caps.OutputReportByteLength > 0)
                    .then_some(caps.OutputReportByteLength as usize),
            })
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

unsafe fn report_caps(handle: HANDLE) -> Result<HIDP_CAPS> {
    unsafe {
        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        if !HidD_GetPreparsedData(windows::Win32::Foundation::HANDLE(handle), &mut preparsed) {
            return Err(Error::from_thread());
        }
        let mut caps = HIDP_CAPS::default();
        let status = HidP_GetCaps(preparsed, &mut caps);
        let _ = HidD_FreePreparsedData(preparsed);
        if status.0 < 0 || caps.InputReportByteLength < 5 {
            return Err(failure("SC06 input report cannot carry physical keys"));
        }
        Ok(caps)
    }
}

/// 工作线程在两次读取之间写入补齐长度的报文。
unsafe fn write_report(handle: HANDLE, event: HANDLE, len: usize, command: &[u8]) -> bool {
    unsafe {
        let Some(report) = output_report(command, len) else {
            return false;
        };
        let mut operation: OVERLAPPED = std::mem::zeroed();
        operation.hEvent = event;
        if WriteFile(
            handle,
            report.as_ptr(),
            report.len() as u32,
            std::ptr::null_mut(),
            &mut operation,
        ) == 0
            && GetLastError() != ERROR_IO_PENDING
        {
            return false;
        }
        let mut written = 0;
        if GetOverlappedResultEx(handle, &operation, &mut written, WRITE_TIMEOUT_MS, 0) == 0 {
            if GetLastError() == WAIT_TIMEOUT {
                CancelIoEx(handle, &operation);
                // 等取消完成后再释放 OVERLAPPED 和报文缓冲。
                GetOverlappedResult(handle, &operation, &mut written, 1);
            }
            return false;
        }
        written as usize == report.len()
    }
}

fn run_worker(
    selection: &Mutex<Selection>,
    tx: mpsc::SyncSender<(Arc<LightState>, DeviceKey)>,
    notify: impl Fn(),
) {
    loop {
        let target = {
            let state = selection.lock().unwrap();
            if state.stopped {
                return;
            }
            state.target.clone()
        };
        let Some(target) = target else {
            thread::park();
            continue;
        };
        let selected = || selection.lock().unwrap().has_light(&target.light);
        if !selected() {
            continue;
        }
        match Connection::open(&target.link, target.pid) {
            Ok(connection) => {
                if selected() {
                    run_session(&connection, &target.light, &selected, &tx, &notify);
                    target.light.reset();
                }
            }
            Err(e) => {
                crate::diagnostic!("camera physical keys: {e}; retrying HID open");
            }
        }
        let retry_at = Instant::now() + REOPEN_DELAY;
        while selected() {
            let Some(wait) = retry_at.checked_duration_since(Instant::now()) else {
                break;
            };
            thread::park_timeout(wait);
        }
    }
}

fn run_session(
    connection: &Connection,
    light: &Arc<LightState>,
    selected: &impl Fn() -> bool,
    tx: &mpsc::SyncSender<(Arc<LightState>, DeviceKey)>,
    notify: &impl Fn(),
) {
    unsafe {
        let handle = connection.handle;
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            return;
        }
        let send = |command: &[u8]| {
            connection
                .output_len
                .is_some_and(|len| write_report(handle, event, len, command))
        };
        if connection.output_len.is_some() {
            // 4419 注册时开启触摸指示灯并查询灯光状态和 MCU 版本。
            for command in [&TOUCH_LED_ON[..], &GET_LED_LIGHT, &GET_MCU_VERSION] {
                if !selected() {
                    break;
                }
                if !send(command) {
                    crate::diagnostic!("SC06 HID handshake write failed: {command:02X?}");
                }
            }
        }
        let mut buf = vec![0u8; connection.input_len];
        let mut last: Option<(DeviceKey, Instant)> = None;
        let mut heartbeat_failed = false;
        'reports: while selected() {
            let mut operation: OVERLAPPED = std::mem::zeroed();
            operation.hEvent = event;
            let mut count = 0;
            if ReadFile(
                handle,
                buf.as_mut_ptr(),
                connection.input_len as u32,
                &mut count,
                &mut operation,
            ) == 0
            {
                if GetLastError() != ERROR_IO_PENDING {
                    break;
                }
                loop {
                    if !selected() {
                        CancelIoEx(handle, &operation);
                        // 等取消完成后再释放 OVERLAPPED 和读取缓冲。
                        GetOverlappedResult(handle, &operation, &mut count, 1);
                        break 'reports;
                    }
                    if GetOverlappedResultEx(handle, &operation, &mut count, 100, 0) != 0 {
                        break;
                    }
                    if GetLastError() != WAIT_TIMEOUT {
                        break 'reports;
                    }
                }
            }
            let report = &buf[..count as usize];
            if let Some(key) = parse_report(report) {
                let now = Instant::now();
                let interval = if matches!(key, DeviceKey::ZoomIn | DeviceKey::ZoomOut) {
                    Duration::from_millis(90)
                } else {
                    Duration::from_millis(800)
                };
                if last.is_some_and(|(previous, at)| {
                    previous == key && now.duration_since(at) < interval
                }) {
                    continue;
                }
                match tx.try_send((light.clone(), key)) {
                    Ok(()) => {
                        last = Some((key, now));
                        notify();
                    }
                    Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
                continue;
            }
            match parse_notice(report) {
                Some(Notice::Heartbeat) => {
                    let ok = send(&HEARTBEAT_RESPONSE);
                    if !ok && !heartbeat_failed && connection.output_len.is_some() {
                        crate::diagnostic!("SC06 heartbeat response write failed");
                    }
                    heartbeat_failed = !ok;
                }
                Some(Notice::Light { on, level }) => {
                    light.update(on, level);
                    crate::diagnostic!("SC06 lamp reported {}", if on { "on" } else { "off" });
                }
                Some(Notice::McuVersion(version)) => {
                    crate::diagnostic!("SC06 MCU version {version}");
                }
                None => {}
            }
        }
        if !selected() {
            // 关闭触摸指示灯。下次打开指示灯时固件会恢复照明灯状态。
            let _ = send(&TOUCH_LED_OFF);
        } else {
            crate::diagnostic!("SC06 HID session lost; reopening");
        }
        CloseHandle(event);
    }
}

fn failure(message: &str) -> Error {
    Error::new(HRESULT(0x80004005u32 as i32), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_reopen_on_same_path_retires_previous_hid_target() {
        let old = Arc::new(LightState::default());
        let new = Arc::new(LightState::default());
        let selection = Selection {
            stopped: false,
            target: Some(Target {
                link: "same path".into(),
                pid: 0x0F8D,
                light: new.clone(),
            }),
        };
        assert!(selection.has_light(&new));
        assert!(!selection.has_light(&old));
        new.update(true, Some(25));
        old.reset();
        assert!(new.is_on());
        assert_eq!(new.level(), 25);
    }

    #[test]
    fn decodes_original_key_mapping_and_ignores_other_reports() {
        for (code, key) in [
            (1, DeviceKey::ZoomIn),
            (2, DeviceKey::ZoomOut),
            (3, DeviceKey::ToggleMinimize),
            (4, DeviceKey::RotateCounterClockwise),
            (5, DeviceKey::Capture),
        ] {
            assert_eq!(parse_report(&[0xAA, 0xBB, 0xCC, 1, code, 0]), Some(key));
        }
        assert_eq!(parse_report(&[0xAA, 0xBB, 0xCC, 2, 5]), None);
        assert_eq!(parse_report(&[0xAA, 0xBB, 0xCC, 1, 0]), None);
        assert_eq!(parse_report(&[0xAA, 0xBB]), None);
    }

    /// 按 SC07 固件的 KSProtocalPackage 格式构造 64 字节报文。
    fn device_report(command: u8, sub: u8, data: &[u8]) -> Vec<u8> {
        let mut report = vec![0u8; 64];
        report[..6].copy_from_slice(&[0xAA, 0xBB, 0xCC, command, sub, data.len() as u8]);
        report[7..7 + data.len()].copy_from_slice(data);
        report
    }

    #[test]
    fn decodes_lamp_state_reply_and_change_notice() {
        assert_eq!(
            parse_notice(&device_report(0x02, 0x01, &[1, 70])),
            Some(Notice::Light {
                on: true,
                level: Some(70)
            })
        );
        assert_eq!(
            parse_notice(&device_report(0x05, 0x00, &[0, 0])),
            Some(Notice::Light {
                on: false,
                level: None
            })
        );
        assert_eq!(parse_report(&device_report(0x05, 0x00, &[1, 0])), None);
    }

    #[test]
    fn decodes_heartbeat_and_mcu_version() {
        assert_eq!(
            parse_notice(&device_report(0x04, 0x01, &[])),
            Some(Notice::Heartbeat)
        );
        // 04/00 是主机答复，04/01 才是心跳询问。
        assert_eq!(parse_notice(&device_report(0x04, 0x00, &[])), None);
        assert_eq!(
            parse_notice(&device_report(0x06, 0x00, &[0x01, 0x02, 0x0A, 0xFF])),
            Some(Notice::McuVersion("01020AFF".into()))
        );
    }

    #[test]
    fn ignores_short_or_foreign_notices() {
        assert_eq!(parse_notice(&[0xAA, 0xBB, 0xCC, 0x02, 0x01, 2, 0, 1]), None);
        assert_eq!(parse_notice(&[0xAA, 0xBB, 0xCD, 0x04, 0x01]), None);
        assert_eq!(parse_notice(&[0xAA, 0xBB]), None);
        assert_eq!(parse_notice(&device_report(0x01, 0x03, &[])), None);
    }
}

#[cfg(test)]
#[path = "fuzz/device_keys.rs"]
mod fuzz;
