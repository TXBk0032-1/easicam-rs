//! SC06 HID session: physical keys, lamp state and the firmware heartbeat.
//! Reports and debounce intervals follow reference-4419/business
//! CommonHidComponent.DataProcess (1371, 1559–1641) and Regist (1656).
//!
//! While the session is open the worker keeps the device's view of the host
//! alive the way 4419 does: it switches the touch indicator (the lamp's master
//! switch) on and asks for the lamp state when it starts, answers every heartbeat,
//! and switches the indicator off when the session is dropped.

use crate::device_control::{
    GET_LED_LIGHT, GET_MCU_VERSION, HEARTBEAT_RESPONSE, LightState, TOUCH_LED_OFF, TOUCH_LED_ON,
    output_report,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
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
/// HidLibrary.WriteAsync timeout used by 4419.
const WRITE_TIMEOUT_MS: u32 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKey {
    ZoomIn,
    ZoomOut,
    ToggleMinimize,
    RotateCounterClockwise,
    Capture,
}

/// Non-key reports the session reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// 04/01: the firmware asks whether the host is still there.
    Heartbeat,
    /// 02 (answer to GetLEDLight) or 05 (state change, including the lamp key).
    Light { on: bool, level: Option<u8> },
    /// 06: MCU firmware version, four bytes as hex.
    McuVersion(String),
}

/// Decode the Windows report including its first report-ID byte. HidLibrary
/// strips that byte before DataProcess checks BB CC 01 key; the ID itself is
/// deliberately unrestricted, matching the original input parser.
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

/// Decode the reports DataProcess handles besides keys. Offsets are one higher
/// than in 4419 because the report ID is kept: [3] command, [4] sub command,
/// [7] first data byte.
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

/// Poll on the UI thread. Dropping requests cancellation; it never waits for a
/// driver on that thread. The worker cancels its one pending read within 100 ms,
/// switches the touch indicator off, drains completion, and closes both handles.
/// A disconnected device closes the channel; reopen when the selected camera is
/// activated again.
pub struct KeyReceiver {
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<DeviceKey>,
}

struct Session {
    input_len: usize,
    /// Output report length, or `None` when the collection only opened for reading.
    output_len: Option<usize>,
    light: Arc<LightState>,
}

impl KeyReceiver {
    pub fn open(video_link: &str) -> Result<Self> {
        Self::open_with_notify(video_link, Arc::default(), || {})
    }

    /// Notify after queueing a key, so a hidden/idle window can drain its mailbox
    /// using a posted window message instead of a periodic poll. `light` receives
    /// the lamp state the device reports.
    pub fn open_with_notify(
        video_link: &str,
        light: Arc<LightState>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (vid, pid) = crate::camera::usb_ids(video_link)
            .filter(|_| crate::camera::presenter_model(video_link).is_some())
            .ok_or_else(|| failure("Unsupported physical-key camera"))?;
        debug_assert_eq!(vid, crate::camera::SEEWO_VID);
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
            let session = Session {
                input_len: caps.InputReportByteLength as usize,
                output_len: (writable && caps.OutputReportByteLength > 0)
                    .then_some(caps.OutputReportByteLength as usize),
                light,
            };
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            // A bounded mailbox prevents an unattended UI from collecting keys.
            let (tx, events) = mpsc::sync_channel(32);
            let raw = handle as usize;
            if let Err(e) = std::thread::Builder::new()
                .name("camera-keys".into())
                .spawn(move || run_session(raw as HANDLE, session, worker_stop, tx, notify))
            {
                CloseHandle(handle);
                return Err(failure(&format!("Could not start camera key reader: {e}")));
            }
            Ok(Self { stop, events })
        }
    }

    pub fn try_recv(&self) -> std::result::Result<DeviceKey, mpsc::TryRecvError> {
        self.events.try_recv()
    }
}

impl Drop for KeyReceiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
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

/// Write one padded output report on the overlapped session handle. Only the
/// session worker calls this, between reads, so no other I/O is in flight.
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
                // OVERLAPPED and report must outlive the canceled operation.
                GetOverlappedResult(handle, &operation, &mut written, 1);
            }
            return false;
        }
        written as usize == report.len()
    }
}

unsafe fn run_session(
    handle: HANDLE,
    session: Session,
    stop: Arc<AtomicBool>,
    tx: mpsc::SyncSender<DeviceKey>,
    notify: impl Fn(),
) {
    unsafe {
        let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event.is_null() {
            CloseHandle(handle);
            return;
        }
        let send = |command: &[u8]| {
            session
                .output_len
                .is_some_and(|len| write_report(handle, event, len, command))
        };
        session.light.reset();
        if session.output_len.is_some() {
            // 4419 Regist: TurnOnTouchLight, GetLEDLight, GetMCUVersion.
            for command in [&TOUCH_LED_ON[..], &GET_LED_LIGHT, &GET_MCU_VERSION] {
                if !send(command) {
                    crate::diagnostic!("SC06 HID handshake write failed: {command:02X?}");
                }
            }
        }
        let mut buf = vec![0u8; session.input_len];
        let mut last: Option<(DeviceKey, Instant)> = None;
        let mut heartbeat_failed = false;
        'reports: while !stop.load(Ordering::Acquire) {
            let mut operation: OVERLAPPED = std::mem::zeroed();
            operation.hEvent = event;
            let mut count = 0;
            if ReadFile(
                handle,
                buf.as_mut_ptr(),
                session.input_len as u32,
                &mut count,
                &mut operation,
            ) == 0
            {
                if GetLastError() != ERROR_IO_PENDING {
                    break;
                }
                loop {
                    if stop.load(Ordering::Acquire) {
                        CancelIoEx(handle, &operation);
                        // OVERLAPPED and buf must outlive the canceled operation.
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
                match tx.try_send(key) {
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
                    if !ok && !heartbeat_failed && session.output_len.is_some() {
                        crate::diagnostic!("SC06 heartbeat response write failed");
                    }
                    heartbeat_failed = !ok;
                }
                Some(Notice::Light { on, level }) => {
                    session.light.update(on, level);
                    crate::diagnostic!("SC06 lamp reported {}", if on { "on" } else { "off" });
                }
                Some(Notice::McuVersion(version)) => {
                    crate::diagnostic!("SC06 MCU version {version}");
                }
                None => {}
            }
        }
        if stop.load(Ordering::Acquire) {
            // 4419 TurnOffLights. The firmware remembers the lamp state and restores
            // it when the next session switches the indicator on again.
            let _ = send(&TOUCH_LED_OFF);
        }
        CloseHandle(event);
        CloseHandle(handle);
    }
}

fn failure(message: &str) -> Error {
    Error::new(HRESULT(0x80004005u32 as i32), message)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// A 64-byte report the way the SC07 firmware's KSProtocalPackage builds it.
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
        // Lamp reports are not keys.
        assert_eq!(parse_report(&device_report(0x05, 0x00, &[1, 0])), None);
    }

    #[test]
    fn decodes_heartbeat_and_mcu_version() {
        assert_eq!(
            parse_notice(&device_report(0x04, 0x01, &[])),
            Some(Notice::Heartbeat)
        );
        // Our own 04/00 response is not a heartbeat request.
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
