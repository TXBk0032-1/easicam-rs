//! Pure helpers for the presenter window: letterboxing and device-path matching.

/// Destination rectangle `(x, y, w, h)` that fits a `fw`×`fh` frame into a `cw`×`ch`
/// client area, centred, aspect ratio preserved. Empty if either size is zero.
pub fn letterbox(fw: u32, fh: u32, cw: u32, ch: u32) -> (i32, i32, i32, i32) {
    if fw == 0 || fh == 0 || cw == 0 || ch == 0 {
        return (0, 0, 0, 0);
    }
    // Compare cw/fw with ch/fh without floating point.
    let (w, h) = if cw as u64 * fh as u64 <= ch as u64 * fw as u64 {
        (cw as u64, cw as u64 * fh as u64 / fw as u64)
    } else {
        (ch as u64 * fw as u64 / fh as u64, ch as u64)
    };
    let x = (cw as u64 - w) / 2;
    let y = (ch as u64 - h) / 2;
    (x as i32, y as i32, w as i32, h as i32)
}

/// Normalised device-interface path: lower case, without the `\\?\` prefix and the
/// trailing reference string (`\global`), so paths from Media Foundation and from
/// `WM_DEVICECHANGE` compare equal.
fn normalize(path: &str) -> String {
    let mut p = path
        .trim_end_matches('\0')
        .to_ascii_lowercase()
        .replace('/', "\\");
    for prefix in [r"\\?\", r"\\.\", r"\??\"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            p = rest.to_string();
            break;
        }
    }
    // Keep everything up to and including the interface class GUID `{...}`.
    if let Some(end) = p.rfind('}') {
        p.truncate(end + 1);
    }
    p
}

/// Whether two device-interface paths name the same device.
pub fn same_device(a: &str, b: &str) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    !a.is_empty() && a == b
}

/// Instance part of a device-interface path (`usb#vid_..&pid_..&mi_00#7&..&0&0000`),
/// without the interface class GUID. Two interfaces of one camera share it.
pub fn device_instance(path: &str) -> String {
    let p = normalize(path);
    match p.rfind("#{") {
        Some(i) => p[..i].to_string(),
        None => p,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_wide_frame_in_tall_window() {
        assert_eq!(letterbox(1920, 1080, 800, 800), (0, 175, 800, 450));
    }

    #[test]
    fn letterbox_tall_frame_in_wide_window() {
        assert_eq!(letterbox(1080, 1920, 1000, 960), (230, 0, 540, 960));
    }

    #[test]
    fn letterbox_exact_fit_and_empty() {
        assert_eq!(letterbox(1920, 1080, 1280, 720), (0, 0, 1280, 720));
        assert_eq!(letterbox(1920, 1080, 0, 720), (0, 0, 0, 0));
        assert_eq!(letterbox(0, 0, 100, 100), (0, 0, 0, 0));
    }

    const MF: &str = r"\\?\usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";

    #[test]
    fn mf_link_matches_devicechange_name() {
        let dbt = "\\\\?\\USB#VID_1FF7&PID_0F51&MI_00#7&3242AF3C&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\\GLOBAL\0";
        assert!(same_device(MF, dbt));
        assert!(same_device(
            MF,
            r"\\?\USB#VID_1FF7&PID_0F51&MI_00#7&3242AF3C&0&0000#{E5323777-F976-4F5B-9B55-B94699C46E44}"
        ));
    }

    #[test]
    fn other_device_does_not_match() {
        let board = r"\\?\usb#vid_1ff7&pid_0520&mi_00#7&23dbaa83&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";
        assert!(!same_device(MF, board));
        assert!(!same_device("", ""));
    }

    #[test]
    fn instance_ignores_interface_class() {
        let other = r"\\?\usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000#{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        assert_eq!(device_instance(MF), device_instance(other));
        assert_eq!(
            device_instance(MF),
            "usb#vid_1ff7&pid_0f51&mi_00#7&3242af3c&0&0000"
        );
    }
}
