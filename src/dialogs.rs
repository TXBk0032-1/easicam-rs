use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::{
    BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW, SHGetPathFromIDListW,
};
use windows::core::{PCWSTR, PWSTR};

fn filter() -> Vec<u16> {
    "图片文件\0*.jpg;*.jpeg;*.png;*.bmp\0所有文件\0*.*\0\0"
        .encode_utf16()
        .collect()
}

pub fn open_image(owner: HWND) -> Option<PathBuf> {
    choose(
        owner,
        None,
        OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
    )
}

pub fn save_image(owner: HWND, source: &Path) -> Option<PathBuf> {
    let flags = OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR;
    let name = source.file_name().and_then(|n| n.to_str());
    choose(owner, name, flags)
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

fn choose(owner: HWND, default_name: Option<&str>, flags: OPEN_FILENAME_FLAGS) -> Option<PathBuf> {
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
    if !accepted {
        return None;
    }
    let len = file.iter().position(|c| *c == 0).unwrap_or(file.len());
    let path = PathBuf::from(String::from_utf16_lossy(&file[..len]));
    if flags.contains(OFN_OVERWRITEPROMPT) && path.extension().is_none() {
        Some(path.with_extension("jpg"))
    } else {
        Some(path)
    }
}
