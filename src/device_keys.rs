//! 展台 的实体键、灯光状态和固件心跳。报文、消抖和握手沿用 4419 的
//! CommonHidComponent.DataProcess 与 Regist。

use crate::device_control::{
    DEFAULT_LIGHT_LEVEL, GET_LED_LIGHT, GET_MCU_VERSION, HEARTBEAT_RESPONSE, LightState,
    TOUCH_LED_OFF, TOUCH_LED_ON, light_command, output_report,
};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetPreparsedData,
    HidP_GetCaps, PHIDP_PREPARSED_DATA,
};
use windows::core::{Error, HRESULT, Result};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// 4419 的 HidLibrary.WriteAsync 超时。
const WRITE_TIMEOUT_MS: u32 = 500;
const REOPEN_DELAY: Duration = Duration::from_millis(500);
/// 保留只读连接接收按键，定期尝试恢复完整权限。
const WRITE_RETRY: Duration = Duration::from_secs(2);
const MAX_LIGHT_COMMANDS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKey {
    ZoomIn,
    ZoomOut,
    ToggleMinimize,
    RotateCounterClockwise,
    Capture,
    Cover(bool),
}

fn cover_event(model: &crate::camera::Presenter, report: &[u8]) -> Option<DeviceKey> {
    if model.lens_cover && report.len() >= 9 && report[1..4] == [0xbb, 0xcc, 0x0c] && report[7] <= 1
    {
        Some(DeviceKey::Cover(report[7] == 1))
    } else {
        None
    }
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
    selection: Arc<(Mutex<Selection>, Condvar)>,
    worker: Thread,
    events: Mutex<mpsc::Receiver<(Arc<LightState>, DeviceKey)>>,
}

#[derive(Clone)]
struct Target {
    link: String,
    pid: u16,
    light: Arc<LightState>,
}

#[derive(Default)]
struct Selection {
    stopped: bool,
    target: Option<Target>,
    busy: bool,
    light_commands: VecDeque<LightAction>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LightAction {
    Toggle,
    EnsureOn,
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
    path: String,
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
        crate::camera::presenter(video_link)
            .and_then(|p| p.hid_pid)
            .ok_or_else(|| failure("Unsupported physical-key camera"))?;
        let receiver = Self::start(notify, |_, _| {})?;
        receiver.select(Some((video_link, light)));
        Ok(receiver)
    }

    pub(crate) fn start(
        notify: impl Fn() + Send + 'static,
        light_result: impl Fn(&Arc<LightState>, bool) + Send + 'static,
    ) -> Result<Self> {
        let selection = Arc::new((Mutex::new(Selection::default()), Condvar::new()));
        let worker_state = selection.clone();
        // 限制窗口滞留的按键数量。
        let (tx, events) = mpsc::sync_channel(32);
        let worker = thread::Builder::new()
            .name("camera-keys".into())
            .spawn(move || run_worker(&worker_state, tx, notify, light_result))
            .map_err(|e| failure(&format!("Could not start camera key reader: {e}")))?;
        Ok(Self {
            selection,
            worker: worker.thread().clone(),
            events: Mutex::new(events),
        })
    }

    pub fn try_recv(&self) -> std::result::Result<DeviceKey, mpsc::TryRecvError> {
        self.try_recv_with_light().map(|(_, key)| key)
    }

    pub(crate) fn try_recv_with_light(
        &self,
    ) -> std::result::Result<(Arc<LightState>, DeviceKey), mpsc::TryRecvError> {
        self.events.lock().unwrap().try_recv()
    }

    pub(crate) fn select(&self, camera: Option<(&str, Arc<LightState>)>) {
        let mut state = self.selection.0.lock().unwrap();
        match camera {
            Some((link, light)) if !state.has_light(&light) => {
                let Some(pid) = crate::camera::presenter(link).and_then(|p| p.hid_pid) else {
                    return;
                };
                state.target = Some(Target {
                    link: link.to_owned(),
                    pid,
                    light,
                });
            }
            None if state.target.is_some() => state.target = None,
            _ => return,
        }
        state.light_commands.clear();
        self.worker.unpark();
    }

    pub(crate) fn light(&self, light: &Arc<LightState>, action: LightAction) -> bool {
        let mut state = self.selection.0.lock().unwrap();
        if !state.has_light(light) || state.light_commands.len() == MAX_LIGHT_COMMANDS {
            return false;
        }
        state.light_commands.push_back(action);
        self.worker.unpark();
        true
    }

    /// 采集线程清空目标后，等工作线程完成挂起读写并关闭句柄。
    pub(crate) fn wait_closed(&self, timeout: Duration) -> bool {
        let (state, closed) = &*self.selection;
        let (state, _) = closed
            .wait_timeout_while(state.lock().unwrap(), timeout, |state| state.busy)
            .unwrap();
        !state.busy
    }
}

impl Drop for KeyReceiver {
    fn drop(&mut self) {
        let mut state = self.selection.0.lock().unwrap();
        state.stopped = true;
        state.target = None;
        self.worker.unpark();
    }
}

impl Connection {
    fn open(video_link: &str, pid: u16) -> Result<Self> {
        let path = crate::device_control::matching_hid_path(video_link, pid)?;
        Self::open_path(&path, pid, true)
    }

    fn open_path(path: &str, pid: u16, allow_read_only: bool) -> Result<Self> {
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
            if handle == INVALID_HANDLE_VALUE && allow_read_only {
                crate::diagnostic!(
                    "展台 HID write access refused ({}); keys only, no heartbeat or lamp sync",
                    Error::from_thread()
                );
                writable = false;
                handle = open(GENERIC_READ);
            }
            if handle == INVALID_HANDLE_VALUE {
                return Err(Error::from_thread());
            }
            let caps = match report_caps(handle, pid) {
                Ok(caps) => caps,
                Err(e) => {
                    CloseHandle(handle);
                    return Err(e);
                }
            };
            Ok(Self {
                handle,
                path: path.to_owned(),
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

unsafe fn report_caps(handle: HANDLE, pid: u16) -> Result<HIDP_CAPS> {
    unsafe {
        let handle = windows::Win32::Foundation::HANDLE(handle);
        let mut attrs = HIDD_ATTRIBUTES {
            Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        if !HidD_GetAttributes(handle, &mut attrs)
            || (attrs.VendorID, attrs.ProductID) != (crate::camera::SEEWO_VID, pid)
        {
            return Err(failure(
                "Matched HID collection does not belong to this 展台 model",
            ));
        }
        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        if !HidD_GetPreparsedData(handle, &mut preparsed) {
            return Err(Error::from_thread());
        }
        let mut caps = HIDP_CAPS::default();
        let status = HidP_GetCaps(preparsed, &mut caps);
        let _ = HidD_FreePreparsedData(preparsed);
        if status.0 < 0 || caps.InputReportByteLength < 5 {
            return Err(failure("展台 input report cannot carry physical keys"));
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
        ResetEvent(event);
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
        if WaitForSingleObject(event, WRITE_TIMEOUT_MS) != WAIT_OBJECT_0 {
            cancel_and_wait(handle, &operation);
            return false;
        }
        GetOverlappedResult(handle, &operation, &mut written, 0) != 0
            && written as usize == report.len()
    }
}

unsafe fn cancel_and_wait(handle: HANDLE, operation: &OVERLAPPED) {
    unsafe {
        CancelIoEx(handle, operation);
        // 取消完成后内核才不会再访问 OVERLAPPED 或缓冲区。
        GetOverlappedResult(handle, operation, &mut 0, 1);
    }
}

fn run_worker(
    selection: &(Mutex<Selection>, Condvar),
    tx: mpsc::SyncSender<(Arc<LightState>, DeviceKey)>,
    notify: impl Fn(),
    light_result: impl Fn(&Arc<LightState>, bool),
) {
    let (state, closed) = selection;
    loop {
        let target = {
            let mut state = state.lock().unwrap();
            if state.stopped {
                return;
            }
            state.busy = state.target.is_some();
            state.target.clone()
        };
        let Some(target) = target else {
            thread::park();
            continue;
        };
        let selected = || state.lock().unwrap().has_light(&target.light);
        let next_light = || {
            let mut state = state.lock().unwrap();
            if state.has_light(&target.light) {
                state.light_commands.pop_front()
            } else {
                None
            }
        };
        match Connection::open(&target.link, target.pid) {
            Ok(mut connection) => {
                while selected() {
                    match run_session(
                        &connection,
                        &target,
                        &selected,
                        &next_light,
                        &tx,
                        &notify,
                        &light_result,
                    ) {
                        Some(writable) => connection = writable,
                        None => break,
                    }
                }
                target.light.reset();
            }
            Err(e) => {
                crate::diagnostic!("camera physical keys: {e}; retrying HID open");
                while let Some(action) = next_light() {
                    if action == LightAction::Toggle {
                        light_result(&target.light, false);
                    }
                }
            }
        }
        // Connection 的 Drop 已完成，采集线程此时可以确认释放。
        state.lock().unwrap().busy = false;
        closed.notify_all();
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
    target: &Target,
    selected: &impl Fn() -> bool,
    next_light: &impl Fn() -> Option<LightAction>,
    tx: &mpsc::SyncSender<(Arc<LightState>, DeviceKey)>,
    notify: &impl Fn(),
    light_result: &impl Fn(&Arc<LightState>, bool),
) -> Option<Connection> {
    unsafe {
        let handle = connection.handle;
        let light = &target.light;
        let read_event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if read_event.is_null() {
            return None;
        }
        let write_event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if write_event.is_null() {
            CloseHandle(read_event);
            return None;
        }
        let send = |command: &[u8]| {
            connection
                .output_len
                .is_some_and(|len| write_report(handle, write_event, len, command))
        };
        let model = crate::camera::presenter(&target.link)?;
        if connection.output_len.is_some() {
            // 4419 注册时开启触摸指示灯并查询灯光状态和 MCU 版本。
            for command in [&TOUCH_LED_ON[..], &GET_LED_LIGHT, &GET_MCU_VERSION] {
                if command == GET_LED_LIGHT && model.lamp == crate::camera::Lamp::None {
                    continue;
                }
                if !selected() {
                    break;
                }
                if !send(command) {
                    crate::diagnostic!("展台 HID handshake write failed: {command:02X?}");
                }
            }
        }
        let mut buf = vec![0u8; connection.input_len];
        let mut last: Option<(DeviceKey, Instant)> = None;
        let mut heartbeat_failed = false;
        let mut probe_at = Instant::now() + WRITE_RETRY;
        let mut upgraded = None;
        let mut service = || {
            if connection.output_len.is_none() && Instant::now() >= probe_at {
                probe_at = Instant::now() + WRITE_RETRY;
                if let Ok(writable) = Connection::open_path(&connection.path, target.pid, false)
                    && writable.output_len.is_some()
                {
                    upgraded = Some(writable);
                    return false;
                }
            }
            if let Some(action) = next_light() {
                let level = match action {
                    LightAction::Toggle => light.next_level(target.pid),
                    LightAction::EnsureOn if light.is_on() => return true,
                    LightAction::EnsureOn => DEFAULT_LIGHT_LEVEL,
                };
                let on = level != 0;
                let ok = send(&light_command(on, level));
                if ok {
                    light.update(on, on.then_some(level));
                }
                if !ok || action == LightAction::Toggle {
                    light_result(light, ok);
                }
            }
            true
        };
        'reports: while selected() {
            if !service() {
                break;
            }
            let mut operation: OVERLAPPED = std::mem::zeroed();
            operation.hEvent = read_event;
            ResetEvent(read_event);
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
                    if !selected() || !service() {
                        cancel_and_wait(handle, &operation);
                        break 'reports;
                    }
                    match WaitForSingleObject(read_event, 100) {
                        WAIT_OBJECT_0 => {
                            if GetOverlappedResult(handle, &operation, &mut count, 0) == 0 {
                                break 'reports;
                            }
                            break;
                        }
                        WAIT_TIMEOUT => {}
                        _ => {
                            cancel_and_wait(handle, &operation);
                            break 'reports;
                        }
                    }
                }
            }
            let report = &buf[..count as usize];
            if let Some(key) = parse_report(report).or_else(|| cover_event(model, report)) {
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
                        crate::diagnostic!("展台 heartbeat response write failed");
                    }
                    heartbeat_failed = !ok;
                }
                Some(Notice::Light { on, level }) => {
                    light.update(on, level);
                    crate::diagnostic!("展台 lamp reported {}", if on { "on" } else { "off" });
                }
                Some(Notice::McuVersion(version)) => {
                    crate::diagnostic!("展台 MCU version {version}");
                }
                None => {}
            }
        }
        if !selected() {
            // 关闭触摸指示灯。下次打开指示灯时固件会恢复照明灯状态。
            let _ = send(&TOUCH_LED_OFF);
        } else if upgraded.is_none() {
            crate::diagnostic!("展台 HID session lost; reopening");
        }
        CloseHandle(read_event);
        CloseHandle(write_event);
        upgraded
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
            target: Some(Target {
                link: "same path".into(),
                pid: 0x0F8D,
                light: new.clone(),
            }),
            ..Default::default()
        };
        assert!(selection.has_light(&new));
        assert!(!selection.has_light(&old));
        new.update(true, Some(25));
        old.reset();
        assert!(new.is_on());
        assert_eq!(new.level(), 25);
    }

    #[test]
    fn cover_events_are_sc13_only_and_reject_partial_reports() {
        let sc13 = crate::camera::presenter("vid_1ff7&pid_0f81").unwrap();
        let sc06 = crate::camera::presenter("vid_1ff7&pid_0f51").unwrap();
        let report = [0xaa, 0xbb, 0xcc, 12, 0, 0, 0, 1, 0];
        assert_eq!(cover_event(sc13, &report), Some(DeviceKey::Cover(true)));
        assert_eq!(cover_event(sc06, &report), None);
        assert_eq!(cover_event(sc13, &report[..8]), None);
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
