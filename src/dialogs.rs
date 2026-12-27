use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
    FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileSaveDialog, IFileSaveDialog, SHBrowseForFolderW,
    SHGetPathFromIDListW, SIGDN_FILESYSPATH,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, PWSTR, w};

/// `*.a;*.b` for the extensions.
fn patterns(extensions: &[&str]) -> String {
    extensions
        .iter()
        .map(|e| format!("*.{e}"))
        .collect::<Vec<_>>()
        .join(";")
}

pub(crate) const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpeg", "jpg", "bmp"];

/// 为原格式副本选择位置，扩展名需与实际格式匹配。
pub fn save_copy(owner: HWND, source: &Path) -> io::Result<Option<PathBuf>> {
    let flags = OFN_PATHMUSTEXIST | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR;
    let extension = copy_extension(source)?;
    let extension = extension.as_str();
    if crate::storage::is_video_path(source) {
        return save_video_copy(owner, source, extension);
    }
    let extensions: &[&str] = match extension {
        "jpg" => &["jpg", "jpeg"],
        _ => std::slice::from_ref(&extension),
    };
    let filter = format!("图片文件\0{}\0\0", patterns(extensions));
    let default_name = source.with_extension(extension);
    let Some(path) = choose_save(owner, &filter, &default_name, extension, flags) else {
        return Ok(None);
    };
    validate_copy_path(&path, extensions)?;
    Ok(Some(path))
}

/// 保存对话框在确认覆盖前追加完整扩展名，包括四字符的 .rmvb。
fn save_video_copy(owner: HWND, source: &Path, extension: &str) -> io::Result<Option<PathBuf>> {
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)? };
    let pattern = HSTRING::from(format!("*.{extension}"));
    let extension_wide = HSTRING::from(extension);
    let name = HSTRING::from(source.file_name().unwrap_or(source.as_os_str()));
    let path = unsafe {
        dialog.SetTitle(w!("保存视频"))?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("视频"),
            pszSpec: PCWSTR(pattern.as_ptr()),
        }])?;
        dialog.SetDefaultExtension(&extension_wide)?;
        dialog.SetFileName(&name)?;
        let flags = dialog.GetOptions()?;
        dialog.SetOptions(
            flags | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_OVERWRITEPROMPT | FOS_PATHMUSTEXIST,
        )?;
        match dialog.Show(Some(owner)) {
            Ok(()) => {}
            Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(std::ffi::OsString::from_wide(raw.as_wide()));
        CoTaskMemFree(Some(raw.as_ptr().cast()));
        path
    };
    validate_copy_path(&path, &[extension])?;
    Ok(Some(path))
}

fn copy_extension(source: &Path) -> io::Result<String> {
    if crate::storage::is_video_path(source) {
        return Ok(path_extension(source).into());
    }
    let extension = path_extension(source).to_ascii_lowercase();
    if extension == "jpeg" {
        return Ok("jpg".into());
    }
    if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
        return Ok(extension);
    }
    // 旧版本导入的图片可能使用 .img 后缀。读取文件头确定副本的扩展名。
    let format = image::ImageReader::open(source)?
        .with_guessed_format()?
        .format();
    match format {
        Some(image::ImageFormat::Jpeg) => Ok("jpg".into()),
        Some(image::ImageFormat::Png) => Ok("png".into()),
        Some(image::ImageFormat::Bmp) => Ok("bmp".into()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "无法识别照片格式",
        )),
    }
}

fn path_extension(path: &Path) -> &str {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
}

fn validate_copy_path(path: &Path, extensions: &[&str]) -> io::Result<()> {
    let extension = path_extension(path);
    if extensions.iter().any(|e| e.eq_ignore_ascii_case(extension)) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("请使用 .{} 扩展名保存", extensions[0]),
    ))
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

fn choose_save(
    owner: HWND,
    filter: &str,
    default_name: &Path,
    extension: &str,
    flags: OPEN_FILENAME_FLAGS,
) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    let mut file = vec![0u16; 32768];
    if let Some(name) = default_name.file_name() {
        for (out, value) in file.iter_mut().zip(name.encode_wide()) {
            *out = value;
        }
    }
    let filter: Vec<u16> = filter.encode_utf16().collect();
    let default_extension = HSTRING::from(extension);
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrTitle: w!("选择照片"),
        Flags: flags | OFN_EXPLORER,
        lpstrDefExt: PCWSTR(default_extension.as_ptr()),
        ..Default::default()
    };
    if !unsafe { GetSaveFileNameW(&mut ofn) }.as_bool() {
        return None;
    }
    let end = file.iter().position(|v| *v == 0)?;
    (end > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&file[..end])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_use_the_source_format() {
        for (source, extension) in [
            ("1.PNG", "png"),
            ("2.bmp", "bmp"),
            ("3.mp4", "mp4"),
            ("4.jpeg", "jpg"),
            ("5.AVI", "AVI"),
            ("6.rmvb", "rmvb"),
        ] {
            assert_eq!(copy_extension(Path::new(source)).unwrap(), extension);
        }
        assert!(validate_copy_path(Path::new("作业.PNG"), &["png"]).is_ok());
        assert!(validate_copy_path(Path::new("作业.jpg"), &["png"]).is_err());
        assert!(validate_copy_path(Path::new("作业.jpeg"), &["jpg", "jpeg"]).is_ok());
        assert!(validate_copy_path(Path::new("演示.mKv"), &["MKV"]).is_ok());
        assert!(validate_copy_path(Path::new("演示.mp4"), &["MKV"]).is_err());
    }

    #[test]
    fn legacy_imports_use_the_format_in_the_file_header() {
        let path =
            std::env::temp_dir().join(format!("easicam-legacy-export-{}.img", std::process::id()));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
        let extension = copy_extension(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(extension.unwrap(), "png");
    }
}
