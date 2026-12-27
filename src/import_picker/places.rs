//! 原版导入窗口的快捷位置和可点击路径。展台相册跟随用户设置的照片目录。
use super::{Layout, Location, PathBuf, Rect};
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Desktop, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
use windows::core::HSTRING;

pub(super) struct Place {
    pub path: PathBuf,
    pub name: String,
    pub removable: bool,
}

impl Place {
    fn new(path: PathBuf, name: &str) -> Self {
        Self {
            path,
            name: name.into(),
            removable: false,
        }
    }
}

pub(super) fn roots(album: PathBuf) -> Vec<Place> {
    let desktop = unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DONT_VERIFY, None) {
            let path = PathBuf::from(std::ffi::OsString::from_wide(p.as_wide()));
            CoTaskMemFree(Some(p.as_ptr().cast()));
            path
        } else {
            PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Desktop")
        }
    };
    vec![Place::new(album, "展台相册"), Place::new(desktop, "桌面")]
}

pub(super) fn drives() -> Vec<Place> {
    let mask = unsafe { GetLogicalDrives() };
    let mut results = Vec::new();
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let path = PathBuf::from(format!("{letter}:\\"));
        let wide = HSTRING::from(path.as_os_str());
        let ty = unsafe { GetDriveTypeW(&wide) };
        let mut volume = [0u16; 261];
        // 不唤醒光驱，也不在网络盘或可移动盘上探测卷标。
        let label = if ty == 3
            && unsafe { GetVolumeInformationW(&wide, Some(&mut volume), None, None, None, None) }
                .is_ok()
            && volume[0] != 0
        {
            let end = volume.iter().position(|v| *v == 0).unwrap_or(volume.len());
            String::from_utf16_lossy(&volume[..end])
        } else {
            match ty {
                2 => "可移动磁盘",
                4 => "网络驱动器",
                5 => "光驱",
                _ => "本地磁盘",
            }
            .into()
        };
        results.push(Place {
            path,
            name: format!("{label} ({letter}:)"),
            removable: ty == 2,
        });
    }
    results.sort_by_key(|p| !p.removable);
    results
}

pub(super) struct Crumb {
    pub path: PathBuf,
    pub name: String,
    pub rect: Rect,
}

pub(super) fn crumbs(places: &[Place], location: &Location, l: &Layout) -> Vec<Crumb> {
    let path = &location.path;
    if path.as_os_str().is_empty() {
        return vec![Crumb {
            path: PathBuf::new(),
            name: "此电脑".into(),
            rect: l.address,
        }];
    }
    let mut parts = vec![];
    if let Some(start) = location.batch {
        parts.push((
            path.clone(),
            super::loader::time_label(start, &jiff::tz::TimeZone::system()),
        ));
    }
    for parent in path.ancestors() {
        if let Some(root) = places.iter().find(|p| p.path == parent) {
            parts.push((parent.to_owned(), root.name.clone()));
            break;
        }
        let name = parent
            .file_name()
            .unwrap_or(parent.as_os_str())
            .to_string_lossy();
        if !name.is_empty() {
            parts.push((parent.to_owned(), name.into_owned()));
        }
    }
    let mut result = Vec::new();
    let mut left = l.address.x;
    let mut room = l.address.w;
    let sep = l.px(22) as f32;
    for (path, name) in parts {
        let units: i32 = name
            .chars()
            .map(|c| if c.is_ascii() { 9 } else { 16 })
            .sum();
        let width = l.px(units + 4) as f32;
        if !result.is_empty() && width > room {
            if room >= sep {
                result.push(Crumb {
                    path,
                    name: "…".into(),
                    rect: Rect::new(0., l.address.y, sep, l.address.h),
                });
            }
            break;
        }
        result.push(Crumb {
            path,
            name,
            rect: Rect::new(0., l.address.y, width.min(room), l.address.h),
        });
        room -= width + sep;
        if room <= 0. {
            break;
        }
    }
    result.reverse();
    for c in &mut result {
        c.rect.x = left;
        left += c.rect.w + sep;
    }
    result
}
