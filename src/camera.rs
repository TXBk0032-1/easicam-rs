//! Presenter identification and capture-format choice (design doc §4.4).
//!
//! Pure functions over device strings and format lists, so they are tested without
//! hardware. The platform layer feeds them what Media Foundation reports.

/// Seewo USB vendor id (8183).
pub const SEEWO_VID: u16 = 0x1FF7;

/// 灯的控制通道与视频接口相互独立。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Lamp {
    None,
    Switch,
    ThreeLevel,
    VideoProperty,
}

/// 4419 悬挂式展台表。只匹配明确的 VID/PID，不按品牌、名称或单个 PID 猜测。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Presenter {
    pub video: (u16, u16),
    pub name: &'static str,
    /// 统一 HID 协议使用 1FF7，SC03 的视频和 HID 是两个不同的 USB 功能。
    pub hid_pid: Option<u16>,
    pub lamp: Lamp,
    pub text: Option<(i32, i32)>,
    pub scan: bool,
    pub rate_setting: bool,
    /// 原版硬件触发候选，仍需采集驱动提供独立抓拍流。
    pub still_trigger: bool,
    pub trapezoid: bool,
    pub lens_cover: bool,
}

impl Presenter {
    const fn video(vid: u16, pid: u16, name: &'static str) -> Self {
        Self {
            video: (vid, pid),
            name,
            hid_pid: None,
            lamp: Lamp::None,
            text: None,
            scan: false,
            rate_setting: false,
            still_trigger: false,
            trapezoid: false,
            lens_cover: false,
        }
    }
    const fn common(pid: u16, name: &'static str) -> Self {
        Self {
            hid_pid: Some(pid),
            ..Self::video(SEEWO_VID, pid, name)
        }
    }
    const fn book(pid: u16, name: &'static str) -> Self {
        Self {
            scan: true,
            rate_setting: true,
            lamp: Lamp::Switch,
            text: Some((20, 76)),
            ..Self::common(pid, name)
        }
    }
    const fn sc07(pid: u16, name: &'static str, trapezoid: bool) -> Self {
        Self {
            scan: true,
            still_trigger: true,
            trapezoid,
            lamp: if trapezoid { Lamp::None } else { Lamp::Switch },
            ..Self::common(pid, name)
        }
    }
    const fn sc13(pid: u16) -> Self {
        Self {
            scan: true,
            trapezoid: true,
            lens_cover: true,
            lamp: Lamp::ThreeLevel,
            ..Self::common(pid, "SC13")
        }
    }
}

pub const PRESENTERS: &[Presenter] = &[
    Presenter {
        text: Some((128, 130)),
        ..Presenter::video(0x1BCF, 0x1001, "SC01")
    },
    Presenter {
        text: Some((129, 160)),
        ..Presenter::video(0x1BCF, 0x8003, "SC02")
    },
    Presenter {
        text: Some((20, 76)),
        scan: true,
        lamp: Lamp::Switch,
        hid_pid: Some(0x0F16),
        ..Presenter::video(0x15AA, 0x1555, "SC03")
    },
    Presenter::book(0x0F05, "SC03C"),
    Presenter {
        text: Some((-8, 62)),
        scan: true,
        lamp: Lamp::VideoProperty,
        ..Presenter::video(0x1BCF, 0x2289, "SC05")
    },
    Presenter::book(0x0F51, "SC06"),
    Presenter {
        text: Some((90, 80)),
        lamp: Lamp::ThreeLevel,
        ..Presenter::book(0x0F8D, "SC06 (cost-reduced)")
    },
    Presenter::sc07(0x0F18, "SC07", false),
    Presenter::sc07(0x0F6E, "SC07", false),
    Presenter::sc07(0x0F56, "SC07E", true),
    Presenter::sc07(0x0F59, "SC07F", true),
    Presenter::sc07(0x0F63, "SC07F", true),
    Presenter {
        still_trigger: true,
        ..Presenter::common(0x0F4E, "SC08 USB")
    },
    Presenter {
        still_trigger: true,
        ..Presenter::common(0x0F64, "SC08 USB")
    },
    Presenter::sc13(0x0F6F),
    Presenter::sc13(0x0F81),
];

pub fn presenter(link: &str) -> Option<&'static Presenter> {
    let ids = usb_ids(link)?;
    PRESENTERS.iter().find(|p| p.video == ids)
}

/// Parse `vid_XXXX` and the following `pid_YYYY` from a device symbolic link or
/// hardware id, case-insensitively.
pub fn usb_ids(s: &str) -> Option<(u16, u16)> {
    let l = s.to_ascii_lowercase();
    let v = l.find("vid_")?;
    let vid = hex4(&l, v + 4)?;
    let p = v + l[v..].find("pid_")?;
    let pid = hex4(&l, p + 4)?;
    Some((vid, pid))
}

/// The four hex digits at `at`. `from_str_radix` alone would also take a sign.
fn hex4(s: &str, at: usize) -> Option<u16> {
    let digits = s.get(at..at + 4)?;
    if s.as_bytes().get(at + 4).is_some_and(u8::is_ascii_hexdigit)
        || !digits.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

/// Model name if `link` belongs to a supported presenter.
pub fn presenter_model(link: &str) -> Option<&'static str> {
    presenter(link).map(|p| p.name)
}

/// 原版 BoardView.GetFrameRate 只在 SC03C 和 SC06 上请求低帧率。
pub fn high_frame_rate_for(link: &str, prefer_high_frame_rate: bool) -> bool {
    prefer_high_frame_rate || !presenter(link).is_some_and(|p| p.rate_setting)
}

/// Whether two device interface paths name the same interface. Media Foundation and
/// `WM_DEVICECHANGE` report the same path in different letter case.
pub fn same_link(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subtype {
    Mjpeg,
    Yuy2,
    Other,
}

/// One native format of the capture device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub subtype: Subtype,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

impl Format {
    pub(crate) fn is_usable(&self) -> bool {
        self.subtype != Subtype::Other
            && valid_frame_size(self.width, self.height)
            && (self.subtype != Subtype::Yuy2 || self.width.is_multiple_of(2))
    }

    fn area(&self) -> u64 {
        self.width as u64 * self.height as u64
    }

    /// Frame rate scaled by 1000, or 0 if the denominator is 0.
    fn millifps(&self) -> u64 {
        match self.fps_den {
            0 => 0,
            d => self.fps_num as u64 * 1000 / d as u64,
        }
    }

    /// Time per frame in 100 ns units, as UVC's `dwFrameInterval` and
    /// DirectShow's `AvgTimePerFrame` count it; `u64::MAX` without a rate.
    fn interval(&self) -> u64 {
        match (self.fps_num, self.fps_den) {
            (0, _) | (_, 0) => u64::MAX,
            (n, d) => FRAME_INTERVAL_UNITS * d as u64 / n as u64,
        }
    }
}

pub(crate) fn valid_frame_size(width: u32, height: u32) -> bool {
    // WIC 和显示接口使用 32 位缓冲区长度或步幅。
    width != 0 && height != 0 && (u64::from(width) * u64::from(height)) <= (i32::MAX as u64) / 4
}

/// 100 ns units in a second.
const FRAME_INTERVAL_UNITS: u64 = 10_000_000;

/// Frame rates 4419 asks the presenter for (`GetFrameRate`): 20 fps with
/// 高帧率 and 10 fps with 低帧率, set as `AvgTimePerFrame = 10^7 / fps`; the
/// driver then runs the rate nearest to it.
pub const HIGH_FRAME_RATE: u32 = 20;
pub const LOW_FRAME_RATE: u32 = 10;

/// Lowest frame rate that counts as live preview (×1000).
pub const MIN_PREVIEW_MILLIFPS: u64 = 24_000;

/// Largest preview frame. Bigger formats are for photos and cost decode time.
pub const MAX_PREVIEW_AREA: u64 = 1920 * 1080;

/// 原版预留尺寸和 SC07E、SC07F 的实际采集尺寸，仅在驱动枚举到时使用。
pub const RESERVED_RESOLUTIONS: &[(u32, u32)] = &[
    (4224, 3120),
    (4208, 3120),
    (3840, 2160),
    (3264, 2448),
    (2592, 1944),
    (2400, 2096),
    (1920, 1080),
];

/// Index of the format to stream for preview.
///
/// MJPEG before YUY2. Within a subtype, only formats of at least 24 fps and at most
/// 1080p qualify; the largest wins, then the faster. If nothing qualifies, the fastest
/// MJPEG/YUY2 format is used. `None` if the device offers neither subtype with a size.
pub fn choose_format(formats: &[Format]) -> Option<usize> {
    let rank = |f: &Format| (f.area(), f.millifps());
    for sub in [Subtype::Mjpeg, Subtype::Yuy2] {
        let best = formats
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.subtype == sub
                    && f.is_usable()
                    && f.millifps() >= MIN_PREVIEW_MILLIFPS
                    && f.area() <= MAX_PREVIEW_AREA
            })
            .max_by_key(|(_, f)| rank(f));
        if let Some((i, _)) = best {
            return Some(i);
        }
    }
    formats
        .iter()
        .enumerate()
        .filter(|(_, f)| f.is_usable())
        // Fastest; among equals prefer MJPEG, then the smaller frame.
        .max_by_key(|(_, f)| {
            (
                f.millifps(),
                f.subtype == Subtype::Mjpeg,
                std::cmp::Reverse(f.area()),
            )
        })
        .map(|(i, _)| i)
}

/// 手选尺寸优先。自动档限制在 1080p 像素量以内，高帧率先争取 20 fps，
/// 无法达到时优先较快的档位，再比较面积。低帧率沿用 4419 的 10 fps 目标。
pub fn choose_format_with_settings(
    formats: &[Format],
    resolution: Option<(u32, u32)>,
    prefer_high_frame_rate: bool,
) -> Option<usize> {
    let rate = if prefer_high_frame_rate {
        HIGH_FRAME_RATE
    } else {
        LOW_FRAME_RATE
    };
    // 低帧率也应尽量达到 10 fps，不能让同尺寸的 5 fps MJPEG 抢在实时流前。
    let speed = |f: &Format| f.millifps().min(u64::from(rate) * 1000);
    let at_size = |(w, h)| {
        formats
            .iter()
            .any(|f| f.is_usable() && (f.width, f.height) == (w, h))
    };
    let remembered = resolution.filter(|&size| at_size(size));
    let live_rate = |f: &Format| f.millifps() >= u64::from(LOW_FRAME_RATE) * 1000;
    let preview = remembered
        .is_none()
        .then(|| {
            formats
                .iter()
                .filter(|f| f.is_usable())
                .filter(|f| f.area() <= MAX_PREVIEW_AREA && live_rate(f))
                .max_by_key(|f| (speed(f), f.area(), f.width))
                .map(|f| (f.width, f.height))
        })
        .flatten();
    let target = remembered.or(preview).or_else(|| {
        // 只有高清流时也要先保证流畅，不能让 5 fps 的抓拍尺寸压过 20 fps 的直播。
        formats
            .iter()
            .filter(|f| f.is_usable())
            .max_by_key(|f| {
                let size = (f.width, f.height);
                let priority = RESERVED_RESOLUTIONS.iter().rev().position(|&s| s == size);
                (speed(f), priority, f.area(), f.width)
            })
            .map(|f| (f.width, f.height))
    })?;
    let (w, h) = target;
    let wanted = FRAME_INTERVAL_UNITS / rate as u64;
    formats
        .iter()
        .enumerate()
        .filter(|(_, f)| {
            f.is_usable() && (f.width, f.height) == (w, h) && (preview.is_none() || live_rate(f))
        })
        .max_by_key(|(_, f)| {
            (
                speed(f),
                f.subtype == Subtype::Mjpeg,
                std::cmp::Reverse(f.interval().abs_diff(wanted)),
                f.millifps(),
            )
        })
        .map(|(i, _)| i)
}

/// 设备公布的媒体类型未必都能启用。优先试未发生首帧超时的档位，
/// 每个原生媒体类型最多尝试一次。保留原下标，供驱动选择对应的媒体类型。
#[cfg(any(test, windows))]
pub(crate) fn negotiate<T, E>(
    formats: &[Format],
    avoid: &[Format],
    choose: impl Fn(&[Format]) -> Option<usize>,
    mut activate: impl FnMut(usize) -> Result<T, E>,
) -> Result<Option<(usize, T)>, E> {
    let mut pool = formats.to_vec();
    for f in &mut pool {
        if avoid.contains(f) {
            f.subtype = Subtype::Other;
        }
    }
    let mut failure = None;
    for second_pass in [false, true] {
        if second_pass {
            if avoid.is_empty() {
                break;
            }
            for (f, original) in pool.iter_mut().zip(formats) {
                if avoid.contains(original) {
                    *f = *original;
                }
            }
        }
        while let Some(i) = choose(&pool) {
            match activate(i) {
                Ok(output) => return Ok(Some((i, output))),
                Err(error) => failure = Some(error),
            }
            pool[i].subtype = Subtype::Other;
        }
    }
    failure.map_or(Ok(None), Err)
}

/// 动态模式优先选 720p，缺少时使用支持采集的最小分辨率。
#[cfg(any(windows, test))]
pub(crate) fn choose_dynamic_format(formats: &[Format]) -> Option<usize> {
    let size = formats
        .iter()
        .filter(|f| f.is_usable())
        .min_by_key(|f| ((f.width, f.height) != (1280, 720), f.area(), f.width))
        .map(|f| (f.width, f.height))?;
    choose_format_with_settings(formats, Some(size), true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Subtype::*;

    fn fmt(subtype: Subtype, width: u32, height: u32, fps: u32) -> Format {
        Format {
            subtype,
            width,
            height,
            fps_num: fps,
            fps_den: 1,
        }
    }

    #[test]
    fn fast_preview_prioritizes_motion_but_respects_manual_resolution() {
        let formats = [
            fmt(Mjpeg, 1920, 1080, 10),
            fmt(Mjpeg, 1280, 720, 30),
            fmt(Yuy2, 1920, 1080, 20),
        ];
        assert_eq!(
            choose_format_with_settings(&formats[..2], None, true),
            Some(1)
        );
        assert_eq!(
            choose_format_with_settings(&formats[..2], None, false),
            Some(0)
        );
        assert_eq!(
            choose_format_with_settings(&formats[..2], Some((1920, 1080)), true),
            Some(0)
        );
        assert_eq!(choose_format_with_settings(&formats, None, true), Some(2));
    }

    #[test]
    fn high_resolution_only_uses_a_live_stream_before_a_slow_capture_size() {
        for (w, h) in [(2400, 2096), (3264, 2448), (2560, 1440)] {
            let modes = [fmt(Mjpeg, 4224, 3120, 5), fmt(Mjpeg, w, h, 20)];
            for high in [true, false] {
                assert_eq!(choose_format_with_settings(&modes, None, high), Some(1));
                assert_eq!(
                    choose_format_with_settings(&modes, Some((4224, 3120)), high),
                    Some(0)
                );
            }
        }
    }

    #[test]
    fn low_rate_still_avoids_stuttering_mjpeg_at_the_selected_size() {
        let modes = [fmt(Mjpeg, 3264, 2448, 5), fmt(Yuy2, 3264, 2448, 10)];
        for size in [None, Some((3264, 2448))] {
            assert_eq!(choose_format_with_settings(&modes, size, false), Some(1));
        }
    }

    #[test]
    fn negotiation_skips_stalled_formats_and_never_repeats_a_refusal() {
        let f = [
            fmt(Mjpeg, 1920, 1080, 20),
            fmt(Mjpeg, 1280, 720, 30),
            fmt(Yuy2, 1280, 720, 20),
        ];
        let pick = |fs: &[Format]| choose_format_with_settings(fs, None, true);
        let mut attempts = Vec::new();
        let selected = negotiate(&f, &f[..1], pick, |i| {
            attempts.push(i);
            if i == 2 { Ok(42) } else { Err(i) }
        });
        assert_eq!(selected, Ok(Some((2, 42))));
        assert_eq!(attempts, [1, 2]);
        attempts.clear();
        let result = negotiate(&f, &f[..1], pick, |i| {
            attempts.push(i);
            Err::<(), _>(i)
        });
        assert_eq!(result, Err(0));
        assert_eq!(attempts, [1, 2, 0]);
        assert_eq!(negotiate(&[], &[], pick, |_| Ok::<_, ()>(1)), Ok(None));
    }

    #[test]
    fn dynamic_mode_requests_720p_at_the_high_frame_rate() {
        let formats = [
            fmt(Other, 320, 240, 30),
            fmt(Yuy2, 640, 480, 20),
            fmt(Mjpeg, 1920, 1080, 10),
            fmt(Mjpeg, 1280, 720, 10),
            fmt(Mjpeg, 1280, 720, 20),
        ];
        assert_eq!(choose_dynamic_format(&formats), Some(4));
        assert_eq!(choose_dynamic_format(&formats[..3]), Some(1));
        assert_eq!(choose_format_with_settings(&formats, None, false), Some(2));
    }

    #[test]
    fn parses_symbolic_link() {
        let link = r"\\?\usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        assert_eq!(usb_ids(link), Some((0x1FF7, 0x0F51)));
        assert_eq!(presenter_model(link), Some("SC06"));
    }

    #[test]
    fn parses_hardware_id() {
        assert_eq!(
            usb_ids(r"USB\VID_1FF7&PID_0F8D&MI_00\7&1"),
            Some((0x1FF7, 0x0F8D))
        );
    }

    #[test]
    fn board_camera_is_never_a_presenter() {
        // Seen on a real board next to an SC06: same vendor, different product.
        assert_eq!(
            presenter_model(r"\\?\usb#vid_1ff7&pid_0520&mi_00#7&23dbaa83&0&0000#{x}"),
            None
        );
    }

    #[test]
    fn other_vendor_with_known_pid_is_rejected() {
        assert_eq!(presenter_model(r"\\?\usb#vid_046d&pid_0f51#x"), None);
    }

    #[test]
    fn malformed_ids_are_rejected() {
        assert_eq!(usb_ids("no ids here"), None);
        assert_eq!(usb_ids("vid_1ff"), None);
        assert_eq!(usb_ids("vid_zzzz&pid_0f51"), None);
        assert_eq!(usb_ids("vid_1ff7"), None);
    }

    /// `u16::from_str_radix` takes a leading sign: `vid_+1f7` was read as
    /// 0x01F7. An id is exactly four hex digits.
    #[test]
    fn ids_are_four_hex_digits() {
        for s in [
            "vid_+1f7&pid_0f51",
            "vid_1ff7&pid_+f51",
            "vid_-1f7&pid_0f51",
            "vid_1f 7&pid_0f51",
            "vid_1ff7&pid_0f5é",
        ] {
            assert_eq!(usb_ids(s), None, "{s}");
        }
    }

    #[test]
    fn links_compare_ignoring_case() {
        let mf = r"\\?\usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        let dbt = r"\\?\USB#VID_1FF7&PID_0F51&MI_00#7&3242AF3C&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\GLOBAL";
        assert!(same_link(mf, dbt));
        assert!(!same_link(mf, &dbt.replace("0F51", "0520")));
        assert!(!same_link("", ""));
    }

    #[test]
    fn prefers_mjpeg_1080p30() {
        let f = [
            fmt(Yuy2, 1920, 1080, 30),
            fmt(Mjpeg, 1280, 720, 30),
            fmt(Mjpeg, 1920, 1080, 30),
            fmt(Mjpeg, 3264, 2448, 15),
        ];
        assert_eq!(choose_format(&f), Some(2));
    }

    #[test]
    fn same_size_prefers_higher_fps() {
        let f = [fmt(Mjpeg, 1920, 1080, 25), fmt(Mjpeg, 1920, 1080, 30)];
        assert_eq!(choose_format(&f), Some(1));
    }

    #[test]
    fn falls_back_to_yuy2() {
        let f = [
            fmt(Other, 1920, 1080, 30),
            fmt(Yuy2, 640, 480, 30),
            fmt(Yuy2, 1920, 1080, 5),
        ];
        assert_eq!(choose_format(&f), Some(1));
    }

    #[test]
    fn nothing_preview_grade_takes_fastest() {
        let f = [
            fmt(Yuy2, 1920, 1080, 5),
            fmt(Mjpeg, 3264, 2448, 15),
            fmt(Yuy2, 640, 480, 15),
        ];
        assert_eq!(choose_format(&f), Some(1));
    }

    #[test]
    fn fractional_rate_counts() {
        let ntsc = Format {
            subtype: Mjpeg,
            width: 1280,
            height: 720,
            fps_num: 30000,
            fps_den: 1001,
        };
        assert_eq!(choose_format(&[ntsc]), Some(0));
        let broken = Format { fps_den: 0, ..ntsc };
        assert_eq!(choose_format(&[broken]), Some(0));
    }

    #[test]
    fn no_usable_subtype() {
        assert_eq!(choose_format(&[fmt(Other, 1920, 1080, 30)]), None);
        assert_eq!(choose_format(&[]), None);
    }

    #[test]
    fn unusable_dimensions_cannot_override_a_valid_resolution() {
        let f = [
            fmt(Yuy2, 1919, 1080, 60),
            fmt(Mjpeg, u32::MAX, 720, 60),
            fmt(Mjpeg, 1280, 720, 30),
        ];
        assert_eq!(choose_format(&f), Some(2));
        assert_eq!(
            choose_format_with_settings(&f, Some((1919, 1080)), true),
            Some(2)
        );
        assert_eq!(choose_dynamic_format(&f), Some(2));
    }

    #[test]
    fn settings_prefer_remembered_size_and_mjpeg() {
        let f = [
            fmt(Yuy2, 1920, 1080, 60),
            fmt(Mjpeg, 1920, 1080, 30),
            fmt(Mjpeg, 3840, 2160, 30),
        ];
        assert_eq!(
            choose_format_with_settings(&f, Some((1920, 1080)), true),
            Some(1)
        );
        assert_eq!(choose_format_with_settings(&f, None, true), Some(1));
        assert_eq!(
            choose_format_with_settings(&f, Some((3840, 2160)), true),
            Some(2)
        );
    }

    #[test]
    fn default_preview_skips_slow_smaller_formats() {
        let f = [
            fmt(Mjpeg, 1920, 1080, 5),
            fmt(Yuy2, 1280, 720, 20),
            fmt(Mjpeg, 3264, 2448, 20),
            fmt(Mjpeg, 1280, 720, 5),
        ];
        assert_eq!(choose_format_with_settings(&f, None, true), Some(1));
    }

    /// 4419 asks the driver for 20 fps with 高帧率 and 10 fps with 低帧率
    /// (`GetFrameRate`, then `AvgTimePerFrame = 10^7 / fps`), and the driver
    /// runs the rate nearest to it, whatever order the rates are listed in.
    #[test]
    fn frame_rate_preference_takes_the_rate_nearest_the_originals_request() {
        let at = |rates: &[u32]| -> Vec<Format> {
            rates.iter().map(|&r| fmt(Mjpeg, 2592, 1944, r)).collect()
        };
        let chosen = |formats: &[Format], high: bool| {
            choose_format_with_settings(formats, Some((2592, 1944)), high)
                .map(|i| formats[i].fps_num)
        };
        for rates in [
            [30, 20, 15, 10, 5],
            [5, 10, 15, 20, 30],
            [15, 30, 5, 20, 10],
        ] {
            let f = at(&rates);
            assert_eq!(chosen(&f, true), Some(20), "{rates:?}");
            assert_eq!(chosen(&f, false), Some(10), "{rates:?}");
        }
        for rates in [[30, 15, 5], [5, 15, 30]] {
            assert_eq!(chosen(&at(&rates), false), Some(15), "{rates:?}");
        }
        for rates in [[30, 5], [5, 30]] {
            assert_eq!(chosen(&at(&rates), true), Some(30), "{rates:?}");
            assert_eq!(chosen(&at(&rates), false), Some(30), "{rates:?}");
        }
        // NTSC rates count by their exact interval.
        let ntsc = |num| Format {
            fps_num: num,
            fps_den: 1001,
            ..fmt(Mjpeg, 2592, 1944, 0)
        };
        let f = [ntsc(30000), ntsc(10010), ntsc(20020)];
        assert_eq!(choose_format_with_settings(&f, None, true), Some(2));
        assert_eq!(choose_format_with_settings(&f, None, false), Some(1));
        // MJPEG still comes before YUY2 at a nearer rate.
        let f = [fmt(Yuy2, 2592, 1944, 10), fmt(Mjpeg, 2592, 1944, 30)];
        assert_eq!(choose_format_with_settings(&f, None, false), Some(1));
    }

    #[test]
    fn original_hanging_camera_table_is_exact() {
        use std::collections::HashSet;
        let mut seen = HashSet::new();
        for model in PRESENTERS {
            let (v, p) = model.video;
            assert!(seen.insert((v, p)));
            let link = format!("USB#VID_{v:04X}&PID_{p:04x}&mi_00");
            assert_eq!(presenter(&link), Some(model));
            assert_eq!(high_frame_rate_for(&link, false), !model.rate_setting);
        }
        assert_eq!(seen.len(), 16);
        assert_eq!(PRESENTERS.iter().filter(|p| p.trapezoid).count(), 5);
        assert_eq!(presenter("vid_15aa&pid_1555").unwrap().hid_pid, Some(0xf16));
        assert_eq!(
            presenter("vid_1bcf&pid_2289").unwrap().lamp,
            Lamp::VideoProperty
        );
        for id in [
            "1ff7&pid_0f16",
            "1ff7&pid_0520",
            "1bcf&pid_0002",
            "1ff7&pid_0509",
            "1ff7&pid_0500",
            "1ff7&pid_0f65",
            "1ff7&pid_0f510",
            "1ff7&pid_0508",
            "1bcf&pid_2650",
            "1ff7&pid_051a",
        ] {
            assert!(presenter(&format!("vid_{id}")).is_none());
        }
    }

    #[test]
    fn only_the_presenter_takes_the_frame_rate_setting() {
        let sc06 = r"\\?\usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000#{x}\global";
        let other = r"\\?\usb#vid_046d&pid_0825&mi_00#7&1&0&0000#{x}\global";
        let f: Vec<Format> = [30, 20, 15, 10, 5]
            .iter()
            .map(|&r| fmt(Mjpeg, 2592, 1944, r))
            .collect();
        let fps = |high: bool| {
            choose_format_with_settings(&f, Some((2592, 1944)), high).map(|i| f[i].fps_num)
        };
        assert_eq!(fps(high_frame_rate_for(sc06, false)), Some(10));
        assert_eq!(fps(high_frame_rate_for(sc06, true)), Some(20));
        assert_eq!(fps(high_frame_rate_for(other, false)), Some(20));
        assert_eq!(fps(high_frame_rate_for(other, true)), Some(20));
    }

    #[test]
    fn settings_fall_back_from_missing_resolution() {
        let f = [fmt(Mjpeg, 1920, 1080, 30), fmt(Yuy2, 1280, 720, 60)];
        assert_eq!(
            choose_format_with_settings(&f, Some((640, 480)), true),
            Some(0)
        );
    }
}

#[cfg(test)]
#[path = "fuzz/camera.rs"]
mod fuzz;
