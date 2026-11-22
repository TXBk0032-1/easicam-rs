use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::{
    BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
    SHGetPathFromIDListW, StrCmpLogicalW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

fn filter() -> Vec<u16> {
    "图片文件\0*.jpg;*.jpeg;*.png;*.bmp\0所有文件\0*.*\0\0"
        .encode_utf16()
        .collect()
}

/// Lets the user pick one or more images, returned in the order Explorer
/// lists their names. Empty when the dialog is cancelled.
pub fn open_images(owner: HWND) -> Vec<PathBuf> {
    let flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_ALLOWMULTISELECT;
    let mut paths = choose(owner, None, flags)
        .map(|file| selected_paths(&file))
        .unwrap_or_default();
    sort_by_name(&mut paths);
    paths
}

pub fn save_image(owner: HWND, source: &Path) -> Option<PathBuf> {
    let flags = OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR;
    let name = source.file_name().and_then(|n| n.to_str());
    let file = choose(owner, name, flags)?;
    let path = selected_paths(&file).into_iter().next()?;
    if path.extension().is_none() {
        Some(path.with_extension("jpg"))
    } else {
        Some(path)
    }
}

/// The paths an Explorer-style file dialog wrote: one full path, or the
/// folder followed by each chosen name, every part ended by a NUL.
fn selected_paths(file: &[u16]) -> Vec<PathBuf> {
    let mut parts = file
        .split(|c| *c == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| PathBuf::from(String::from_utf16_lossy(part)));
    let Some(first) = parts.next() else {
        return vec![];
    };
    let names: Vec<_> = parts.map(|name| first.join(name)).collect();
    if names.is_empty() { vec![first] } else { names }
}

/// Orders paths by file name the way Explorer does: "2.jpg" before "10.jpg".
fn sort_by_name(paths: &mut [PathBuf]) {
    let name = |p: &PathBuf| HSTRING::from(p.file_name().unwrap_or(p.as_os_str()));
    paths.sort_by(|a, b| unsafe { StrCmpLogicalW(&name(a), &name(b)) }.cmp(&0));
}

pub fn choose_folder(owner: HWND, current: &Path) -> Option<PathBuf> {
    let mut display_name = vec![0u16; 260];
    let title: Vec<u16> = "选择照片保存文件夹".encode_utf16().chain(Some(0)).collect();
    let info = BROWSEINFOW {
        hwndOwner: owner,
        pszDisplayName: PWSTR(display_name.as_mut_ptr()),
        lpszTitle: PCWSTR(title.as_ptr()),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        ..Default::default()
    };
    let item = unsafe { SHBrowseForFolderW(&info) };
    if item.is_null() {
        return None;
    }
    let mut path = [0u16; 260];
    let accepted = unsafe { SHGetPathFromIDListW(item, &mut path).as_bool() };
    unsafe { CoTaskMemFree(Some(item.cast())) };
    if !accepted {
        return None;
    }
    let len = path.iter().position(|c| *c == 0).unwrap_or(path.len());
    let selected = PathBuf::from(String::from_utf16_lossy(&path[..len]));
    if selected.as_os_str().is_empty() {
        Some(current.to_path_buf())
    } else {
        Some(selected)
    }
}

/// Runs the open or save dialog and returns the buffer it filled.
fn choose(owner: HWND, default_name: Option<&str>, flags: OPEN_FILENAME_FLAGS) -> Option<Vec<u16>> {
    let mut file = vec![0u16; 32768];
    if let Some(name) = default_name {
        for (out, value) in file.iter_mut().zip(name.encode_utf16()) {
            *out = value;
        }
    }
    let filter = filter();
    let title: Vec<u16> = "选择照片".encode_utf16().chain(Some(0)).collect();
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: windows::core::PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: flags | OFN_EXPLORER,
        lpstrDefExt: PCWSTR(windows::core::w!("jpg").as_ptr()),
        ..Default::default()
    };
    let accepted = unsafe {
        if flags.contains(OFN_OVERWRITEPROMPT) {
            GetSaveFileNameW(&mut ofn).as_bool()
        } else {
            GetOpenFileNameW(&mut ofn).as_bool()
        }
    };
    accepted.then_some(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(parts: &[&str]) -> Vec<u16> {
        let mut file: Vec<u16> = parts
            .iter()
            .flat_map(|p| p.encode_utf16().chain(Some(0)))
            .collect();
        file.resize(file.len() + 8, 0);
        file
    }

    #[test]
    fn one_selection_is_a_full_path() {
        assert_eq!(
            selected_paths(&buffer(&[r"C:\图片\a.jpg"])),
            [PathBuf::from(r"C:\图片\a.jpg")]
        );
        assert!(selected_paths(&buffer(&[])).is_empty());
    }

    #[test]
    fn several_selections_are_names_in_the_folder() {
        assert_eq!(
            selected_paths(&buffer(&[r"C:\图片", "b.png", "a.jpg"])),
            [
                PathBuf::from(r"C:\图片\b.png"),
                PathBuf::from(r"C:\图片\a.jpg")
            ]
        );
    }

    #[test]
    fn names_sort_as_explorer_lists_them() {
        let mut paths: Vec<PathBuf> = ["IMG_10.jpg", "b.png", "IMG_2.jpg", "a.JPG"]
            .iter()
            .map(|n| Path::new(r"C:\图片").join(n))
            .collect();
        sort_by_name(&mut paths);
        let names: Vec<_> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["a.JPG", "b.png", "IMG_2.jpg", "IMG_10.jpg"]);
    }
}
