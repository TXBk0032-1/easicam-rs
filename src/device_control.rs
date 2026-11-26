//! SC06 controls: DirectShow interfaces on the Media Foundation source, plus the
//! lamp commands sent through the camera's vendor HID collection.

use std::mem::size_of;
use std::sync::atomic::{AtomicU16, Ordering};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid,
    HidD_GetPreparsedData, HidP_GetCaps, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
    CameraControl_Focus, IAMCameraControl, IAMVideoProcAmp, VideoProcAmp_Brightness,
    VideoProcAmp_Contrast, VideoProcAmp_Flags_Manual, VideoProcAmp_Saturation,
    VideoProcAmp_Sharpness, VideoProcAmpProperty,
};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, KSCATEGORY_VIDEO_CAMERA, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0,
    KSPROPERTY_TYPE_SET, KSPROPERTY_VIDEOPROCAMP_FLAGS_MANUAL,
    KSPROPERTY_VIDEOPROCAMP_POWERLINE_FREQUENCY, KSPROPERTY_VIDEOPROCAMP_S,
    PROPSETID_VIDCAP_VIDEOPROCAMP,
};
use windows::Win32::Media::MediaFoundation::IMFMediaSource;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
};
use windows::core::{Error, HRESULT, Interface, PCWSTR, Result};

#[derive(Clone, Copy)]
pub enum PictureMode {
    Image,
    Text,
    Dynamic,
}

pub fn brightness(source: &IMFMediaSource, step: i32) -> Result<()> {
    unsafe {
        let amp: IAMVideoProcAmp = source.cast()?;
        let (mut min, mut max, mut delta, mut value, mut flags) = (0, 0, 0, 0, 0);
        amp.GetRange(
            VideoProcAmp_Brightness.0,
            &mut min,
            &mut max,
            &mut delta,
            &mut value,
            &mut flags,
        )?;
        amp.Get(VideoProcAmp_Brightness.0, &mut value, &mut flags)?;
        let value = (value.saturating_add(step.saturating_mul(delta.max(1)))).clamp(min, max);
        amp.Set(
            VideoProcAmp_Brightness.0,
            value,
            VideoProcAmp_Flags_Manual.0,
        )
    }
}

/// 对焦: automatic, or locked at the current distance (ECCommands.LockFocus).
pub fn focus(source: &IMFMediaSource, auto: bool) -> Result<()> {
    unsafe {
        let control: IAMCameraControl = source.cast()?;
        let (mut value, mut flags) = (0, 0);
        control.Get(CameraControl_Focus.0, &mut value, &mut flags)?;
        let flags = if auto {
            CameraControl_Flags_Auto.0
        } else {
            CameraControl_Flags_Manual.0
        };
        control.Set(CameraControl_Focus.0, value, flags)
    }
}

/// 4419's "auto" for a picture setting (VideoProcAmpController
/// .SetAutoVideoProcAmpParameter): the device default, set as a manual value.
/// UVC has no automatic brightness; the picture follows the light through auto
/// exposure, which [`start_preview`] turns on.
unsafe fn procamp_default(amp: &IAMVideoProcAmp, property: VideoProcAmpProperty) -> Result<()> {
    unsafe {
        let (mut min, mut max, mut delta, mut default, mut caps) = (0, 0, 0, 0, 0);
        amp.GetRange(
            property.0,
            &mut min,
            &mut max,
            &mut delta,
            &mut default,
            &mut caps,
        )?;
        amp.Set(property.0, default, VideoProcAmp_Flags_Manual.0)
    }
}

pub fn auto_brightness(source: &IMFMediaSource) -> Result<()> {
    unsafe { procamp_default(&source.cast()?, VideoProcAmp_Brightness) }
}

/// What 4419 sets before every preview starts (CameraController.SetAuto, then the
/// power line frequency): auto exposure and focus, picture settings at their
/// defaults, 50 Hz anti-flicker. Each setting is tried on its own; the names of
/// the ones the device refused come back.
pub fn start_preview(source: &IMFMediaSource) -> Vec<&'static str> {
    let mut failed = Vec::new();
    unsafe {
        match source.cast::<IAMCameraControl>() {
            Ok(control) => {
                for (property, name) in [
                    (CameraControl_Exposure, "exposure"),
                    (CameraControl_Focus, "focus"),
                ] {
                    if control
                        .Set(property.0, 0, CameraControl_Flags_Auto.0)
                        .is_err()
                    {
                        failed.push(name);
                    }
                }
            }
            Err(_) => failed.push("camera control"),
        }
        match source.cast::<IAMVideoProcAmp>() {
            Ok(amp) => {
                for (property, name) in [
                    (VideoProcAmp_Brightness, "brightness"),
                    (VideoProcAmp_Contrast, "contrast"),
                    (VideoProcAmp_Saturation, "saturation"),
                    (VideoProcAmp_Sharpness, "sharpness"),
                ] {
                    if procamp_default(&amp, property).is_err() {
                        failed.push(name);
                    }
                }
            }
            Err(_) => failed.push("video proc amp"),
        }
        if powerline_50hz(source).is_err() {
            failed.push("power line frequency");
        }
    }
    failed
}

/// KSPROPERTY_VIDEOPROCAMP_POWERLINE_FREQUENCY = 1 (50 Hz), as 4419's
/// VideoCapturePlayer.SetFreq sends with the default PowerlineFrequency of 50.
unsafe fn powerline_50hz(source: &IMFMediaSource) -> Result<()> {
    unsafe {
        let ks: IKsControl = source.cast()?;
        let mut s = KSPROPERTY_VIDEOPROCAMP_S {
            Property: KSIDENTIFIER {
                Anonymous: KSIDENTIFIER_0 {
                    Anonymous: KSIDENTIFIER_0_0 {
                        Set: PROPSETID_VIDCAP_VIDEOPROCAMP,
                        Id: KSPROPERTY_VIDEOPROCAMP_POWERLINE_FREQUENCY.0 as u32,
                        Flags: KSPROPERTY_TYPE_SET,
                    },
                },
            },
            Value: 1,
            Flags: KSPROPERTY_VIDEOPROCAMP_FLAGS_MANUAL as u32,
            Capabilities: KSPROPERTY_VIDEOPROCAMP_FLAGS_MANUAL as u32,
        };
        let len = size_of::<KSPROPERTY_VIDEOPROCAMP_S>() as u32;
        let mut returned = 0;
        let p = &mut s as *mut KSPROPERTY_VIDEOPROCAMP_S;
        ks.KsProperty(p.cast(), len, p.cast(), len, &mut returned)
    }
}

pub fn picture_mode(source: &IMFMediaSource, pid: u16, mode: PictureMode) -> Result<()> {
    unsafe {
        let amp: IAMVideoProcAmp = source.cast()?;
        match mode {
            PictureMode::Text => {
                let (brightness, contrast) = if pid == 0x0F8D { (90, 80) } else { (20, 76) };
                amp.Set(
                    VideoProcAmp_Brightness.0,
                    brightness,
                    VideoProcAmp_Flags_Manual.0,
                )?;
                amp.Set(
                    VideoProcAmp_Contrast.0,
                    contrast,
                    VideoProcAmp_Flags_Manual.0,
                )
            }
            // GeneralSeewoCameraController.SwitchToImageMode / SwitchToDynamicMode.
            PictureMode::Image => {
                procamp_default(&amp, VideoProcAmp_Brightness)?;
                procamp_default(&amp, VideoProcAmp_Contrast)?;
                procamp_default(&amp, VideoProcAmp_Sharpness)?;
                procamp_default(&amp, VideoProcAmp_Saturation)
            }
            PictureMode::Dynamic => {
                procamp_default(&amp, VideoProcAmp_Brightness)?;
                procamp_default(&amp, VideoProcAmp_Contrast)?;
                procamp_default(&amp, VideoProcAmp_Sharpness)
            }
        }
    }
}

// Presenter HID protocol ("KSProtocal" in the SC07 firmware, CommonCommandSet in
// 4419). Every report is 64 bytes: AA (report ID) BB CC, main command, sub command,
// data length, parameter, data. The firmware does not verify the trailing checksum.
//
// Two outputs are involved. 02/02 drives the illumination lamp. 03/02 drives the
// touch indicator, which the firmware also uses as the lamp's master switch:
// turning it off forces the lamp off, and turning it on restores the lamp when the
// last 02/02 state was on. The firmware also sends 04/01 heartbeats about every
// 3.5 s and expects 04/00 back.

/// CommonCommandSet.SetTouchLedOn, sent when the HID session starts.
pub const TOUCH_LED_ON: [u8; 8] = [0xAA, 0xBB, 0xCC, 0x03, 0x02, 0x01, 0x00, 0x01];
/// CommonCommandSet.SetTouchLedOff, sent when the HID session ends.
pub const TOUCH_LED_OFF: [u8; 8] = [0xAA, 0xBB, 0xCC, 0x03, 0x02, 0x01, 0x00, 0x00];
/// CommonCommandSet.GetLEDLight; the device answers with an 02/01 state report.
pub const GET_LED_LIGHT: [u8; 4] = [0xAA, 0xBB, 0xCC, 0x02];
/// CommonCommandSet.GetMCUVersion; the device answers with an 06 report.
pub const GET_MCU_VERSION: [u8; 4] = [0xAA, 0xBB, 0xCC, 0x06];
/// CommonCommandSet.HeartbeatResponse, the reply to each 04/01 heartbeat.
pub const HEARTBEAT_RESPONSE: [u8; 5] = [0xAA, 0xBB, 0xCC, 0x04, 0x00];

/// 4419 未指定灯光档位时使用的亮度。
pub(crate) const DEFAULT_LIGHT_LEVEL: u8 = 50;
const THREE_LEVEL_LIGHT_PID: u16 = 0x0F8D;
const LIGHT_ON: u16 = 1 << 8;

/// CommonCommandSet 的开灯报文附带亮度字节，关灯报文使用零。
pub fn light_command(turn_on: bool, level: u8) -> [u8; 9] {
    if turn_on {
        [0xAA, 0xBB, 0xCC, 0x02, 0x02, 0x02, 0x00, 0x01, level]
    } else {
        [0xAA, 0xBB, 0xCC, 0x02, 0x02, 0x02, 0x00, 0x00, 0x00]
    }
}

/// 采集线程与 HID 会话共享灯光状态，开关与亮度作为一个快照更新。
#[derive(Debug, Default)]
pub struct LightState {
    state: AtomicU16,
}

impl LightState {
    pub fn is_on(&self) -> bool {
        self.state.load(Ordering::Acquire) & LIGHT_ON != 0
    }

    pub fn level(&self) -> u8 {
        self.state.load(Ordering::Acquire) as u8
    }

    /// 记录设备上报或刚发送的灯光状态。主动通知只更新开关。
    pub fn update(&self, on: bool, level: Option<u8>) {
        let flag = if on { LIGHT_ON } else { 0 };
        // 4419 将上报的 25、50 和其余值分别视为第一、第二和第三档。
        let level = level.map(|level| match level {
            25 | 50 => level,
            _ => 70,
        });
        self.state
            .update(Ordering::AcqRel, Ordering::Acquire, |state| {
                flag | u16::from(level.unwrap_or(state as u8))
            });
    }

    /// 普通款开关切换，三档款按 25、50、70 的顺序循环。零表示关灯。
    pub fn next_level(&self, pid: u16) -> u8 {
        let state = self.state.load(Ordering::Acquire);
        let on = state & LIGHT_ON != 0;
        if pid == THREE_LEVEL_LIGHT_PID {
            match (on, state as u8) {
                (false, _) | (true, 0) => 25,
                (true, 25) => 50,
                (true, 50) => 70,
                (true, _) => 0,
            }
        } else if on {
            0
        } else {
            DEFAULT_LIGHT_LEVEL
        }
    }

    /// HID 连接中断后清除上一轮状态。
    pub fn reset(&self) {
        self.state.store(0, Ordering::Release);
    }
}

/// 通过当前 Media Foundation 摄像头对应的 HID 接口控制灯光。
pub fn set_light(video_link: &str, pid: u16, turn_on: bool, level: u8) -> Result<()> {
    send_hid_command(video_link, pid, &light_command(turn_on, level))
}

/// Pad a command to the device's full output report, as HidLibrary does in 4419.
/// The command's first byte is the report ID.
pub(crate) fn output_report(command: &[u8], report_len: usize) -> Option<Vec<u8>> {
    if report_len == 0 || report_len < command.len() {
        return None;
    }
    let mut report = vec![0u8; report_len];
    report[..command.len()].copy_from_slice(command);
    Some(report)
}

fn send_hid_command(video_link: &str, pid: u16, command: &[u8]) -> Result<()> {
    let path = matching_hid_path(video_link, pid)?;
    unsafe {
        let path_wide = path.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
        let handle = CreateFileW(
            PCWSTR::from_raw(path_wide.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )?;
        let result = write_hid_report(handle, command);
        let _ = CloseHandle(handle);
        result
    }
}

pub(crate) fn matching_hid_path(video_link: &str, pid: u16) -> Result<String> {
    let (video_vid, video_pid) = crate::camera::usb_ids(video_link)
        .ok_or_else(|| failure("Camera path has no USB VID/PID"))?;
    if video_vid != crate::camera::SEEWO_VID || video_pid != pid {
        return Err(failure(
            "Camera PID does not match its Media Foundation path",
        ));
    }
    let video_chain = interface_chain(&KSCATEGORY_VIDEO_CAMERA, video_link)?
        .ok_or_else(|| failure("Could not resolve camera device instance"))?;
    let hid_guid = unsafe { HidD_GetHidGuid() };
    let candidates = interface_chains(&hid_guid)?;
    let Some(path) = select_hid_path(&candidates, &video_chain, pid) else {
        crate::diagnostic!(
            "SC06 HID not found: video={video_link}, video_chain={video_chain:?}, HID interfaces={candidates:?}"
        );
        return Err(failure(
            "No matching SC06 HID collection belongs to this camera",
        ));
    };

    crate::diagnostic!("SC06 HID selected: video={video_link}, HID={path}");
    Ok(path.to_owned())
}

fn select_hid_path<'a>(
    candidates: &'a [(String, Vec<String>)],
    video_chain: &[String],
    pid: u16,
) -> Option<&'a str> {
    let ids = (crate::camera::SEEWO_VID, pid);
    // 4419 prefers COL01 but falls back when the firmware exposes a single
    // collection without a COL suffix. Keep both choices on this physical camera.
    candidates
        .iter()
        .filter(|(path, chain)| {
            crate::camera::usb_ids(path) == Some(ids)
                && chain.iter().any(|id| {
                    crate::camera::usb_ids(id) == Some(ids)
                        && video_chain
                            .iter()
                            .any(|video_id| video_id.eq_ignore_ascii_case(id))
                })
        })
        .min_by_key(|(path, _)| !path.to_ascii_uppercase().contains("&COL01"))
        .map(|(path, _)| path.as_str())
}

unsafe fn write_hid_report(handle: HANDLE, command: &[u8]) -> Result<()> {
    unsafe {
        let mut attributes = HIDD_ATTRIBUTES {
            Size: size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };
        if !HidD_GetAttributes(handle, &mut attributes) {
            return Err(Error::from_thread());
        }
        if attributes.VendorID != crate::camera::SEEWO_VID
            || ![0x0F51, 0x0F8D].contains(&attributes.ProductID)
        {
            return Err(failure(
                "Matched HID collection is not an approved SC06 device",
            ));
        }
        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        if !HidD_GetPreparsedData(handle, &mut preparsed) {
            return Err(Error::from_thread());
        }
        let mut caps = HIDP_CAPS::default();
        let caps_status = HidP_GetCaps(preparsed, &mut caps);
        let _ = HidD_FreePreparsedData(preparsed);
        if caps_status.0 < 0 {
            return Err(failure("Could not inspect SC06 HID report capabilities"));
        }
        let report_len = caps.OutputReportByteLength as usize;
        let Some(report) = output_report(command, report_len) else {
            return Err(failure(
                "SC06 output report is shorter than the known light command",
            ));
        };
        let mut written = 0u32;
        WriteFile(handle, Some(&report), Some(&mut written), None)?;
        if written as usize != report_len {
            return Err(failure("SC06 HID output report was only partially written"));
        }
        Ok(())
    }
}

fn interface_chain(class: &windows::core::GUID, path: &str) -> Result<Option<Vec<String>>> {
    Ok(interface_chains(class)?
        .into_iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(path))
        .map(|(_, chain)| chain))
}

fn interface_chains(class: &windows::core::GUID) -> Result<Vec<(String, Vec<String>)>> {
    unsafe {
        let set = SetupDiGetClassDevsW(
            Some(class),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )?;
        let _cleanup = DeviceInfoSet(set);
        let mut result = Vec::new();
        for index in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, None, class, index, &mut interface).is_err() {
                break;
            }
            let mut needed = 0u32;
            let _ =
                SetupDiGetDeviceInterfaceDetailW(set, &interface, None, 0, Some(&mut needed), None);
            if needed < (size_of::<u32>() + size_of::<u16>()) as u32 {
                continue;
            }
            let mut bytes = vec![0u8; needed as usize];
            let detail = bytes
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            (*detail).cbSize = if size_of::<usize>() == 8 { 8 } else { 6 };
            let mut info = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                Some(detail),
                needed,
                None,
                Some(&mut info),
            )
            .is_err()
            {
                continue;
            }
            let path_ptr = bytes.as_ptr().add(size_of::<u32>()).cast::<u16>();
            let path_len = (needed as usize - size_of::<u32>()) / size_of::<u16>();
            let path_slice = std::slice::from_raw_parts(path_ptr, path_len);
            let path_end = path_slice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(path_slice.len());
            let path = String::from_utf16_lossy(&path_slice[..path_end]);
            let chain = instance_chain(info.DevInst);
            result.push((path, chain));
        }
        Ok(result)
    }
}

unsafe fn instance_chain(mut devinst: u32) -> Vec<String> {
    unsafe {
        let mut chain = Vec::new();
        for _ in 0..32 {
            let mut id = [0u16; 512];
            if CM_Get_Device_IDW(devinst, &mut id, 0) != CR_SUCCESS {
                break;
            }
            let end = id.iter().position(|&c| c == 0).unwrap_or(id.len());
            chain.push(String::from_utf16_lossy(&id[..end]));
            let mut parent = 0u32;
            if CM_Get_Parent(&mut parent, devinst, 0) != CR_SUCCESS || parent == devinst {
                break;
            }
            devinst = parent;
        }
        chain
    }
}

struct DeviceInfoSet(HDEVINFO);

impl Drop for DeviceInfoSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn failure(message: &str) -> Error {
    Error::new(HRESULT(0x80004005u32 as i32), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain(instance: &str) -> Vec<String> {
        vec![
            format!(r"USB\VID_1FF7&PID_0F51\{instance}"),
            r"USB\ROOT_HUB30\HUB".into(),
        ]
    }

    fn candidate(collection: &str, instance: &str) -> (String, Vec<String>) {
        (
            format!(r"\\?\hid#vid_1ff7&pid_0f51{collection}#{instance}"),
            chain(instance),
        )
    }

    #[test]
    fn hid_falls_back_to_collection_without_col01() {
        let candidates = vec![candidate("", "CAMERA_A")];
        assert_eq!(
            select_hid_path(&candidates, &chain("CAMERA_A"), 0x0F51),
            Some(candidates[0].0.as_str())
        );
    }

    #[test]
    fn hid_prefers_col01_on_the_same_camera() {
        let candidates = vec![
            candidate("", "CAMERA_A"),
            candidate("&col02", "CAMERA_A"),
            candidate("&col01", "CAMERA_A"),
        ];
        assert_eq!(
            select_hid_path(&candidates, &chain("CAMERA_A"), 0x0F51),
            Some(candidates[2].0.as_str())
        );
    }

    #[test]
    fn hid_does_not_fall_back_to_another_camera_on_the_same_hub() {
        let candidates = vec![candidate("&col01", "CAMERA_B"), candidate("", "CAMERA_A")];
        assert_eq!(
            select_hid_path(&candidates, &chain("CAMERA_A"), 0x0F51),
            Some(candidates[1].0.as_str())
        );
        assert_eq!(
            select_hid_path(&candidates[..1], &chain("CAMERA_A"), 0x0F51),
            None
        );
    }

    #[test]
    fn light_commands_match_4419_command_set() {
        assert_eq!(
            light_command(true, 50),
            [0xAA, 0xBB, 0xCC, 0x02, 0x02, 0x02, 0x00, 0x01, 50]
        );
        assert_eq!(
            light_command(false, 70),
            [0xAA, 0xBB, 0xCC, 0x02, 0x02, 0x02, 0x00, 0x00, 0x00]
        );
        assert_eq!(TOUCH_LED_ON[3..], [0x03, 0x02, 0x01, 0x00, 0x01]);
        assert_eq!(TOUCH_LED_OFF[3..], [0x03, 0x02, 0x01, 0x00, 0x00]);
        assert_eq!(HEARTBEAT_RESPONSE, [0xAA, 0xBB, 0xCC, 0x04, 0x00]);
    }

    #[test]
    fn three_level_lamp_cycles_and_ordinary_lamp_toggles() {
        let state = LightState::default();
        for expected in [25, 50, 70, 0, 25] {
            let level = state.next_level(0x0F8D);
            assert_eq!(level, expected);
            state.update(level != 0, (level != 0).then_some(level));
        }
        assert_eq!(state.next_level(0x0F51), 0);
        state.update(false, None);
        assert_eq!(state.next_level(0x0F51), 50);
    }

    #[test]
    fn light_state_ignores_missing_levels_and_resets() {
        let state = LightState::default();
        assert!(!state.is_on());
        state.update(true, Some(25));
        state.update(true, None);
        assert!(state.is_on());
        assert_eq!(state.level(), 25);
        state.update(true, Some(33));
        assert_eq!(state.level(), 70);
        assert_eq!(state.next_level(0x0F8D), 0);
        state.reset();
        assert!(!state.is_on());
        assert_eq!(state.level(), 0);
    }

    #[test]
    fn output_report_pads_to_the_device_length() {
        let report = output_report(&GET_LED_LIGHT, 64).unwrap();
        assert_eq!(report.len(), 64);
        assert_eq!(report[..4], GET_LED_LIGHT);
        assert!(report[4..].iter().all(|&b| b == 0));
        assert_eq!(output_report(&light_command(true, 50), 8), None);
        assert_eq!(output_report(&GET_LED_LIGHT, 0), None);
    }

    #[test]
    fn hid_matching_is_case_insensitive_and_rejects_other_product_ids() {
        let candidates = vec![candidate("", "camera_a")];
        assert!(select_hid_path(&candidates, &chain("CAMERA_A"), 0x0F51).is_some());
        assert_eq!(
            select_hid_path(&candidates, &chain("CAMERA_A"), 0x0F8D),
            None
        );
    }
}
