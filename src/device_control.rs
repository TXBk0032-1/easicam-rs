//! 展台的视频属性和补光灯控制。

use std::mem::size_of;
use std::sync::atomic::{AtomicU16, Ordering};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS,
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::HidD_GetHidGuid;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS};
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
use windows::core::{Error, HRESULT, Interface, PCWSTR, Result};

#[derive(Clone, Copy)]
pub enum PictureMode {
    Image,
    Text,
    Dynamic,
}

pub fn brightness(source: &impl Interface, step: i32) -> Result<()> {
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
        if max < min {
            return Err(failure("驱动返回的亮度范围无效"));
        }
        amp.Get(VideoProcAmp_Brightness.0, &mut value, &mut flags)?;
        let value = (value.saturating_add(step.saturating_mul(delta.max(1)))).clamp(min, max);
        amp.Set(
            VideoProcAmp_Brightness.0,
            value,
            VideoProcAmp_Flags_Manual.0,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusCommand {
    Read,
    Auto,
    Lock,
    Manual(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusRange {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub auto: bool,
    pub manual: bool,
}

// 不同固件的亮度、对比度及焦距范围和步长可能不同。调用方先验证上下限。
fn align_control(value: i32, min: i32, max: i32, step: i32) -> i32 {
    let offset = i64::from(value.clamp(min, max)) - i64::from(min);
    let min = i64::from(min);
    let step = i64::from(step.max(1));
    let index = ((offset + step / 2) / step).min((i64::from(max) - min) / step);
    (min + index * step) as i32
}

impl FocusRange {
    pub fn align(self, value: i32) -> i32 {
        align_control(value, self.min, self.max, self.step)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusState {
    pub mode: Option<FocusMode>,
    pub value: i32,
    pub range: Option<FocusRange>,
}

impl FocusState {
    pub(crate) fn matches_manual(self, value: i32) -> bool {
        self.mode == Some(FocusMode::Manual)
            && self.value == value
            && self
                .range
                .is_some_and(|range| range.manual && range.align(value) == value)
    }
}

fn focus_range(control: &IAMCameraControl) -> Result<FocusRange> {
    let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
    unsafe {
        control.GetRange(
            CameraControl_Focus.0,
            &mut min,
            &mut max,
            &mut step,
            &mut default,
            &mut caps,
        )?;
    }
    if max < min {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    Ok(FocusRange {
        min,
        max,
        step: step.max(1),
        auto: caps & CameraControl_Flags_Auto.0 != 0,
        manual: caps & CameraControl_Flags_Manual.0 != 0,
    })
}

pub fn read_focus(source: &impl Interface) -> Result<FocusState> {
    let control: IAMCameraControl = source.cast()?;
    let (mut value, mut flags) = (0, 0);
    unsafe {
        control.Get(CameraControl_Focus.0, &mut value, &mut flags)?;
    }
    let mode = if flags & CameraControl_Flags_Auto.0 != 0 {
        Some(FocusMode::Auto)
    } else if flags & CameraControl_Flags_Manual.0 != 0 {
        Some(FocusMode::Manual)
    } else {
        None
    };
    Ok(FocusState {
        mode,
        value,
        range: focus_range(&control).ok(),
    })
}

pub fn focus(source: &impl Interface, command: FocusCommand) -> Result<()> {
    let control: IAMCameraControl = source.cast()?;
    let (value, flags) = match command {
        FocusCommand::Read => return Ok(()),
        FocusCommand::Auto | FocusCommand::Lock => {
            let (mut value, mut flags) = (0, 0);
            unsafe { control.Get(CameraControl_Focus.0, &mut value, &mut flags)? };
            let flags = if command == FocusCommand::Auto {
                CameraControl_Flags_Auto
            } else {
                CameraControl_Flags_Manual
            };
            (value, flags)
        }
        FocusCommand::Manual(value) => {
            let range = focus_range(&control)?;
            (range.align(value), CameraControl_Flags_Manual)
        }
    };
    unsafe { control.Set(CameraControl_Focus.0, value, flags.0) }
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

pub fn auto_brightness(source: &impl Interface) -> Result<()> {
    unsafe { procamp_default(&source.cast()?, VideoProcAmp_Brightness) }
}

/// What 4419 sets before every preview starts (CameraController.SetAuto, then the
/// power line frequency): auto exposure and focus, picture settings at their
/// defaults, 50 Hz anti-flicker. Each setting is tried on its own; the names of
/// the ones the device refused come back.
pub fn start_preview(source: &impl Interface, saved_focus: Option<i32>) -> Vec<&'static str> {
    let mut failed = Vec::new();
    unsafe {
        match source.cast::<IAMCameraControl>() {
            Ok(control) => {
                if control
                    .Set(CameraControl_Exposure.0, 0, CameraControl_Flags_Auto.0)
                    .is_err()
                {
                    failed.push("exposure");
                }
                let restored = saved_focus.is_some_and(|value| {
                    if focus(source, FocusCommand::Manual(value)).is_ok()
                        && read_focus(source).is_ok_and(|state| state.matches_manual(value))
                    {
                        true
                    } else {
                        failed.push("saved focus");
                        false
                    }
                });
                if !restored
                    && control
                        .Set(CameraControl_Focus.0, 0, CameraControl_Flags_Auto.0)
                        .is_err()
                {
                    failed.push("focus");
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
unsafe fn powerline_50hz(source: &impl Interface) -> Result<()> {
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

/// 4419 Sc05CameraController 使用视频属性 8 控灯，仅由 SC05 的视频实例调用。
pub(crate) fn sc05_lamp(source: &impl Interface, ensure_on: bool) -> Result<bool> {
    use windows::Win32::Media::DirectShow::VideoProcAmp_BacklightCompensation;
    let amp: IAMVideoProcAmp = source.cast()?;
    let (mut value, mut flags) = (0, 0);
    let id = VideoProcAmp_BacklightCompensation.0;
    unsafe {
        amp.Get(id, &mut value, &mut flags)?;
        let on = ensure_on || value == 0;
        amp.Set(id, i32::from(on), VideoProcAmp_Flags_Manual.0)?;
        Ok(on)
    }
}

fn text_value(amp: &IAMVideoProcAmp, property: VideoProcAmpProperty, value: i32) -> Result<i32> {
    let (mut min, mut max, mut step, mut default, mut caps) = (0, 0, 0, 0, 0);
    // 部分旧设备只支持直接设置，无法读取范围时仍然尝试原版预设。
    if unsafe {
        amp.GetRange(
            property.0,
            &mut min,
            &mut max,
            &mut step,
            &mut default,
            &mut caps,
        )
    }
    .is_err()
    {
        return Ok(value);
    }
    if min > max {
        return Err(failure("驱动返回的图像参数范围无效"));
    }
    Ok(align_control(value, min, max, step))
}

pub fn picture_mode(source: &impl Interface, preset: (i32, i32), mode: PictureMode) -> Result<()> {
    unsafe {
        let amp: IAMVideoProcAmp = source.cast()?;
        match mode {
            PictureMode::Text => {
                let brightness = text_value(&amp, VideoProcAmp_Brightness, preset.0)?;
                let contrast = text_value(&amp, VideoProcAmp_Contrast, preset.1)?;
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
        if crate::camera::PRESENTERS
            .iter()
            .any(|p| p.hid_pid == Some(pid) && p.lamp == crate::camera::Lamp::ThreeLevel)
        {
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

pub(crate) fn matching_hid_path(video_link: &str, pid: u16) -> Result<String> {
    if crate::camera::presenter(video_link).and_then(|p| p.hid_pid) != Some(pid) {
        return Err(failure(
            "Camera PID does not match its Media Foundation path",
        ));
    }
    let video_chain = interface_chain(&KSCATEGORY_VIDEO_CAMERA, video_link)?
        .ok_or_else(|| failure("Could not resolve camera device instance"))?;
    let hid_guid = unsafe { HidD_GetHidGuid() };
    let candidates = interface_chains(&hid_guid)?;
    let path = if pid == 0x0f16 {
        let videos = interface_chains(&KSCATEGORY_VIDEO_CAMERA)?;
        sc03_hid_path(&videos, &candidates, &video_chain)
    } else {
        select_hid_path(&candidates, &video_chain, pid)
    };
    let Some(path) = path else {
        crate::diagnostic!(
            "presenter HID not found: video={video_link}, video_chain={video_chain:?}, HID interfaces={candidates:?}"
        );
        return Err(failure(
            "No matching presenter HID collection belongs to this camera",
        ));
    };

    crate::diagnostic!("presenter HID selected: video={video_link}, HID={path}");
    Ok(path.to_owned())
}

/// SC03 视频和按键各占一个 USB 设备。只接受同一个非根集线器下唯一的一对，
/// 不能仅按 VID/PID 选第一台，更不能把根集线器当作展台自身。
fn sc03_hid_path<'a>(
    videos: &[(String, Vec<String>)],
    hids: &'a [(String, Vec<String>)],
    video: &[String],
) -> Option<&'a str> {
    fn physical(chain: &[String], ids: (u16, u16)) -> Option<(&str, &str)> {
        let index = chain
            .iter()
            .rposition(|node| crate::camera::usb_ids(node) == Some(ids))?;
        let hub = chain.get(index + 1)?;
        if !hub.to_ascii_uppercase().starts_with(r"USB\VID_") {
            return None;
        }
        Some((&chain[index], hub))
    }
    let video_ids = (0x15aa, 0x1555);
    let hid_ids = (crate::camera::SEEWO_VID, 0x0f16);
    let (camera, hub) = physical(video, video_ids)?;
    if videos.iter().any(|(_, chain)| {
        physical(chain, video_ids).is_some_and(|(id, parent)| {
            parent.eq_ignore_ascii_case(hub) && !id.eq_ignore_ascii_case(camera)
        })
    }) {
        return None;
    }
    let mut matched = None;
    let mut best = None;
    for (path, chain) in hids {
        if crate::camera::usb_ids(path) != Some(hid_ids) {
            continue;
        }
        let Some((device, parent)) = physical(chain, hid_ids) else {
            continue;
        };
        if !parent.eq_ignore_ascii_case(hub) {
            continue;
        }
        if matched.is_some_and(|id: &str| !id.eq_ignore_ascii_case(device)) {
            return None;
        }
        matched = Some(device);
        if best.is_none() || path.to_ascii_lowercase().contains("&col01") {
            best = Some(path.as_str());
        }
    }
    best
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

fn interface_chain(class: &windows::core::GUID, path: &str) -> Result<Option<Vec<String>>> {
    Ok(interface_chains(class)?
        .into_iter()
        .find(|(candidate, _)| candidate.eq_ignore_ascii_case(path))
        .map(|(_, chain)| chain))
}

const DETAIL_PATH_OFFSET: usize =
    std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
const _: () = assert!(align_of::<u32>() >= align_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>());
const _: () = assert!(std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, cbSize) == 0);

fn parse_interface_path(bytes: &[u8]) -> Option<String> {
    let tail = bytes.get(DETAIL_PATH_OFFSET..)?;
    let (pairs, remainder) = tail.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    crate::device_path::decode(pairs.iter().copied().map(u16::from_ne_bytes))
}

fn interface_available(result: Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.code() == HRESULT::from_win32(ERROR_NO_MORE_ITEMS.0) => Ok(false),
        Err(e) => Err(e),
    }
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
        let root = device_tree_root()?;
        let mut result = Vec::new();
        for index in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            // SC03 依赖枚举结果判断是否只有一对设备。中途发生错误时不能返回部分列表。
            if !interface_available(SetupDiEnumDeviceInterfaces(
                set,
                None,
                class,
                index,
                &mut interface,
            ))? {
                break;
            }
            let mut needed = 0u32;
            match SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                None,
                0,
                Some(&mut needed),
                None,
            ) {
                Err(e) if e.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0) => {}
                Err(e) => return Err(e),
                Ok(()) => return Err(failure("空缓冲区查询设备接口长度时意外成功")),
            }
            if !(DETAIL_PATH_OFFSET + size_of::<u16>()..=crate::device_path::MAX_BYTES)
                .contains(&(needed as usize))
            {
                return Err(failure("设备接口缓冲区长度无效"));
            }
            // 首个 DWORD 是 cbSize。按 SDK 布局写入，不借用可能未对齐的字段。
            let mut words = vec![u32::MAX; (needed as usize).div_ceil(size_of::<u32>())];
            words[0] = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            let detail = words
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            let mut info = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            let mut actual = 0;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                Some(detail),
                needed,
                Some(&mut actual),
                Some(&mut info),
            )?;
            if actual > needed {
                return Err(failure("设备接口长度超出缓冲区"));
            }
            // words 全部已初始化，actual 不超过分配时指定的字节容量。
            let bytes = std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), actual as usize);
            let path = parse_interface_path(bytes).ok_or_else(|| failure("设备接口路径无效"))?;
            let chain = instance_chain(info.DevInst, root)?;
            result.push((path, chain));
        }
        Ok(result)
    }
}

fn device_tree_root() -> Result<u32> {
    let mut root = 0;
    // 空设备标识按配置管理器约定取得本机设备树的根节点。
    if unsafe { CM_Locate_DevNodeW(&mut root, PCWSTR::null(), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return Err(failure("无法定位设备树根节点"));
    }
    Ok(root)
}

fn instance_chain(mut devinst: u32, root: u32) -> Result<Vec<String>> {
    let mut chain = Vec::new();
    for _ in 0..32 {
        // 两个输出缓冲区均在同步调用期间独占，接口返回成功后才使用结果。
        let mut id = [u16::MAX; 512];
        if unsafe { CM_Get_Device_IDW(devinst, &mut id, 0) } != CR_SUCCESS {
            return Err(failure("无法读取设备实例标识"));
        }
        chain.push(crate::device_path::decode(id).ok_or_else(|| failure("设备实例标识无效"))?);
        // 只有到达已知根节点才能结束。若热拔插导致某条链提前中断，
        // SC03 的同一集线器检查可能漏算另一台展台。
        if devinst == root {
            return Ok(chain);
        }
        let mut parent = 0u32;
        if unsafe { CM_Get_Parent(&mut parent, devinst, 0) } != CR_SUCCESS || parent == devinst {
            return Err(failure("设备父节点查询失败或指向自身"));
        }
        devinst = parent;
    }
    Err(failure("设备父节点链过长或存在循环"))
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

    #[test]
    fn only_the_known_root_can_end_an_instance_chain() {
        let root = device_tree_root().unwrap();
        assert_eq!(instance_chain(root, root).unwrap().len(), 1);
        // 真实根节点没有父节点。若期望的根不同，查询失败不可当作枚举结束。
        assert!(instance_chain(root, root.wrapping_add(1)).is_err());
    }

    #[test]
    fn only_no_more_items_ends_interface_enumeration() {
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        assert!(interface_available(Ok(())).unwrap());
        let end = HRESULT::from_win32(ERROR_NO_MORE_ITEMS.0);
        assert!(!interface_available(Err(end.into())).unwrap());
        let denied = HRESULT::from_win32(ERROR_ACCESS_DENIED.0);
        assert_eq!(
            interface_available(Err(denied.into())).unwrap_err().code(),
            denied
        );
    }

    #[test]
    fn interface_path_requires_complete_terminated_utf16() {
        let make = |units: &[u16]| {
            let mut bytes = vec![0; DETAIL_PATH_OFFSET];
            bytes.extend(units.iter().copied().flat_map(u16::to_ne_bytes));
            bytes
        };
        assert_eq!(
            parse_interface_path(&make(&[65, 0x4e2d, 0, 42])).as_deref(),
            Some("A中")
        );
        assert_eq!(parse_interface_path(&make(&[65])), None);
        assert_eq!(parse_interface_path(&make(&[0])), None);
        assert_eq!(parse_interface_path(&make(&[0xd800, 0])), None);
        assert_eq!(
            parse_interface_path(&make(&[0xd83d, 0xdcf7, 0])).as_deref(),
            Some("📷")
        );
        let mut odd = make(&[65, 0]);
        odd.push(1);
        assert_eq!(parse_interface_path(&odd), None);
        assert_eq!(
            parse_interface_path(&make(&[])[..DETAIL_PATH_OFFSET - 1]),
            None
        );
    }

    #[test]
    fn manual_focus_aligns_to_the_driver_steps_without_exceeding_the_maximum() {
        let range = FocusRange {
            min: -8,
            max: 15,
            step: 5,
            auto: true,
            manual: true,
        };
        assert_eq!(range.align(i32::MIN), -8);
        assert_eq!(range.align(-1), -3);
        assert_eq!(range.align(0), 2);
        assert_eq!(range.align(i32::MAX), 12);
    }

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
    fn sc03_needs_one_pair_on_the_same_non_root_hub() {
        let video: Vec<String> = vec![
            r"USB\VID_15AA&PID_1555\A".into(),
            r"USB\VID_0001&PID_1234\hub".into(),
        ];
        let candidate = |id: &str| {
            (
                format!(r"HID\VID_1FF7&PID_0F16\{id}"),
                vec![format!(r"USB\VID_1FF7&PID_0F16\{id}"), video[1].clone()],
            )
        };
        let mut hids = vec![candidate("1")];
        assert_eq!(sc03_hid_path(&[], &hids, &video), Some(hids[0].0.as_str()));
        hids.push(candidate("2"));
        assert_eq!(sc03_hid_path(&[], &hids, &video), None);
        let mut other = video.clone();
        other[0].push('B');
        assert_eq!(
            sc03_hid_path(&[(String::new(), other)], &hids[..1], &video),
            None
        );
        hids[0].1[1].push('C');
        assert_eq!(sc03_hid_path(&[], &hids[..1], &video), None);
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
