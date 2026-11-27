//! Presenter identification and capture-format choice (design doc §4.4).
//!
//! Pure functions over device strings and format lists, so they are tested without
//! hardware. The platform layer feeds them what Media Foundation reports.

/// Seewo USB vendor id (8183).
pub const SEEWO_VID: u16 = 0x1FF7;

/// Product ids of supported presenters. Only these are ever opened: the board's own
/// camera (for example `Smart_Camera`, PID 0x0520) faces the students and must never be
/// used as a fallback.
pub const PRESENTER_PIDS: &[(u16, &str)] = &[(0x0F51, "SC06"), (0x0F8D, "SC06 (cost-reduced)")];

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
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

/// Model name if `link` belongs to a supported presenter.
pub fn presenter_model(link: &str) -> Option<&'static str> {
    let (vid, pid) = usb_ids(link)?;
    if vid != SEEWO_VID {
        return None;
    }
    PRESENTER_PIDS
        .iter()
        .find(|(p, _)| *p == pid)
        .map(|(_, name)| *name)
}

/// Whether the 高帧率 preference picks the rate for `link`. 4419 offers that setting
/// only on the SC06; any other camera is asked for 20 fps whatever it says.
pub fn high_frame_rate_for(link: &str, prefer_high_frame_rate: bool) -> bool {
    prefer_high_frame_rate || presenter_model(link).is_none()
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

/// Presenter resolutions in the order preferred by the original application.
pub const RESERVED_RESOLUTIONS: &[(u32, u32)] = &[
    (4208, 3120),
    (3840, 2160),
    (3264, 2448),
    (2592, 1944),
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

/// Choose a native camera format using persisted resolution and frame-rate preference.
/// 手动选择的尺寸优先。默认取不超过 1080p 像素数且至少 10 fps 的最大尺寸，
/// 设备没有合适的预览档时再沿用原版的保留分辨率。
/// At that size MJPEG comes before YUY2, then the rate whose interval is nearest the
/// one 4419 asks for ([`HIGH_FRAME_RATE`] or [`LOW_FRAME_RATE`]), the faster on a tie,
/// so the choice does not depend on the order the device lists its formats in.
pub fn choose_format_with_settings(
    formats: &[Format],
    resolution: Option<(u32, u32)>,
    prefer_high_frame_rate: bool,
) -> Option<usize> {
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
                .max_by_key(|f| (f.area(), f.width))
                .map(|f| (f.width, f.height))
        })
        .flatten();
    let target = remembered.or(preview).or_else(|| {
        RESERVED_RESOLUTIONS
            .iter()
            .copied()
            .find(|&size| at_size(size))
    });
    if let Some((w, h)) = target {
        let rate = if prefer_high_frame_rate {
            HIGH_FRAME_RATE
        } else {
            LOW_FRAME_RATE
        };
        let wanted = FRAME_INTERVAL_UNITS / rate as u64;
        return formats
            .iter()
            .enumerate()
            .filter(|(_, f)| {
                f.is_usable()
                    && (f.width, f.height) == (w, h)
                    && (preview.is_none() || live_rate(f))
            })
            .max_by_key(|(_, f)| {
                (
                    f.subtype == Subtype::Mjpeg,
                    std::cmp::Reverse(f.interval().abs_diff(wanted)),
                    f.millifps(),
                )
            })
            .map(|(i, _)| i);
    }
    if prefer_high_frame_rate {
        formats
            .iter()
            .enumerate()
            .filter(|(_, f)| f.is_usable())
            .max_by_key(|(_, f)| (f.millifps(), f.subtype == Subtype::Mjpeg, f.area()))
            .map(|(i, _)| i)
    } else {
        choose_format(formats)
    }
}

/// 动态模式优先选 720p，缺少时使用支持采集的最小分辨率。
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

    /// 4419 offers 高／低帧率 only on the SC06; any other camera is asked for 20 fps
    /// whatever the setting says (`frameRate ?? 20`), so a 低帧率 left over from the
    /// SC06 must not pull it to 10 fps.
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
