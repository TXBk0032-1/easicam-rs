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
    SHGetPathFromIDListW, SIGDN_FILESYSPATH, StrCmpLogicalW,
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

/// ImportExplorer's 类型 list: 图片, 视频, 全部, NUL-separated as the file
/// dialog takes it. 全部 is 4419's MediaFilter, sound files included,
/// although an import skips them.
fn import_filter() -> String {
    let images = patterns(&IMAGE_EXTENSIONS);
    let videos = patterns(&crate::video::EXTENSIONS);
    let audio = patterns(&crate::video::AUDIO_EXTENSIONS);
    format!("图片\0{images}\0视频\0{videos}\0全部\0{audio};{videos};{images}\0\0")
}

/// Pictures the import takes (4419's FileUtil.ImageType).
const IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpeg", "jpg", "bmp"];
/// ImportExplorer opens on 全部.
const IMPORT_FILTER_INDEX: u32 = 3;

/// One file dialog: its title, NUL-separated filter list, the filter it
/// opens on and the extension a typed name without one gets.
struct Spec<'a> {
    title: &'a str,
    filter: String,
    index: u32,
    default_extension: &'a str,
}

/// Lets the user pick pictures and videos to import (4419's ImportExplorer,
/// 选择文件导入), returned in the order Explorer lists their names. Empty
/// when the dialog is cancelled.
pub fn open_imports(owner: HWND) -> Vec<PathBuf> {
    let flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_ALLOWMULTISELECT;
    let spec = Spec {
        title: "选择文件导入",
        filter: import_filter(),
        index: IMPORT_FILTER_INDEX,
        default_extension: "jpg",
    };
    let mut paths = choose(owner, &spec, None, flags)
        .map(|file| selected_paths(&file))
        .unwrap_or_default();
    sort_by_name(&mut paths);
    paths
}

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
    let spec = Spec {
        title: "选择照片",
        filter: format!("图片文件\0{}\0\0", patterns(extensions)),
        index: 1,
        default_extension: extension,
    };
    let default_name = source.with_extension(extension);
    let name = default_name.file_name().and_then(|n| n.to_str());
    let Some(path) =
        choose(owner, &spec, name, flags).and_then(|file| selected_paths(&file).into_iter().next())
    else {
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
fn choose(
    owner: HWND,
    spec: &Spec,
    default_name: Option<&str>,
    flags: OPEN_FILENAME_FLAGS,
) -> Option<Vec<u16>> {
    let mut file = vec![0u16; 32768];
    if let Some(name) = default_name {
        for (out, value) in file.iter_mut().zip(name.encode_utf16()) {
            *out = value;
        }
    }
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
    // Already NUL-terminated twice.
    let filter: Vec<u16> = spec.filter.encode_utf16().collect();
    let title = wide(spec.title);
    let default_extension = wide(spec.default_extension);
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: spec.index,
        lpstrFile: windows::core::PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: flags | OFN_EXPLORER,
        lpstrDefExt: PCWSTR(default_extension.as_ptr()),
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

    fn buffer(parts: &[&str]) -> Vec<u16> {
        let mut file: Vec<u16> = parts
            .iter()
            .flat_map(|p| p.encode_utf16().chain(Some(0)))
            .collect();
        file.resize(file.len() + 8, 0);
        file
    }

    #[test]
    fn import_offers_pictures_videos_and_everything_opening_on_everything() {
        let filter = import_filter();
        let parts: Vec<&str> = filter.split('\0').collect();
        assert_eq!(
            parts[..6],
            [
                "图片",
                "*.png;*.jpeg;*.jpg;*.bmp",
                "视频",
                "*.rm;*.rmvb;*.wmv;*.avi;*.mp4;*.3gp;*.mkv;*.flv",
                "全部",
                "*.mp3;*.wav;*.wma;*.ogg;*.aac;*.rm;*.rmvb;*.wmv;*.avi;*.mp4;*.3gp;*.mkv;*.flv;*.png;*.jpeg;*.jpg;*.bmp",
            ]
        );
        assert!(filter.ends_with("\0\0"));
        assert_eq!(parts[(IMPORT_FILTER_INDEX as usize - 1) * 2], "全部");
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
