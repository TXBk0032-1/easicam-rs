//! 目录枚举与缩略图只在工作线程中执行。切换目录或滚动后放弃旧视口的任务。
use crate::storage::{Pixels, Store, is_video_path};
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, GetLogicalDrives,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::Shell::StrCmpLogicalW;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::HSTRING;

pub(super) const READY: u32 = WM_APP + 13;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Folder,
    Image,
    Video,
}

impl Kind {
    fn media(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if crate::dialogs::IMAGE_EXTENSIONS
            .iter()
            .any(|s| s.eq_ignore_ascii_case(ext))
        {
            Some(Self::Image)
        } else if is_video_path(path) {
            Some(Self::Video)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(super) enum Filter {
    #[default]
    All,
    Images,
    Videos,
}

impl Filter {
    pub const CHOICES: [(Self, &'static str); 3] = [
        (Self::Images, "图片"),
        (Self::Videos, "视频"),
        (Self::All, "全部"),
    ];

    pub fn allows(self, kind: Kind) -> bool {
        kind == Kind::Folder
            || self == Self::All
            || matches!(
                (self, kind),
                (Self::Images, Kind::Image) | (Self::Videos, Kind::Video)
            )
    }
}

pub(super) struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub modified: u64,
}

impl Entry {
    // 原版无线展台照片在扩展名前附带 12 位设备标识。
    pub fn source(&self) -> &str {
        self.name
            .rsplit_once('.')
            .and_then(|(stem, _)| stem.rsplit_once('_'))
            .map(|(_, id)| id)
            .filter(|id| id.len() == 12 && id.bytes().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("其他")
    }
}

pub(super) struct Listing {
    pub path: PathBuf,
    pub entries: Vec<Entry>,
    pub target: Option<usize>,
}

impl Listing {
    fn read(mut path: PathBuf, by_source: bool, stale: impl Fn() -> bool) -> io::Result<Self> {
        if path.as_os_str().is_empty() {
            let drives = unsafe { GetLogicalDrives() };
            let entries = (0..26)
                .filter(|i| drives & (1 << i) != 0)
                .map(|i| {
                    let name = format!("{}:\\", (b'A' + i) as char);
                    Entry {
                        path: PathBuf::from(&name),
                        name,
                        kind: Kind::Folder,
                        modified: 0,
                    }
                })
                .collect();
            return Ok(Self {
                path,
                entries,
                target: None,
            });
        }
        path = std::path::absolute(path)?;
        let file = if path.is_file() {
            if Kind::media(&path).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "请选择支持的图片或视频",
                ));
            }
            let file = path.clone();
            path.pop();
            Some(file)
        } else {
            None
        };
        let mut items = Vec::new();
        // 按来源查看时合并相册下一层日期目录，保持目录枚举和排序在工作线程中。
        let mut folders = vec![path.clone()];
        while let Some(folder) = folders.pop() {
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(error) if folder == path => return Err(error),
                Err(_) => continue,
            };
            for entry in entries {
                if stale() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let Ok(entry) = entry else { continue };
                let Ok(meta) = entry.metadata() else { continue };
                let hidden = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
                if meta.file_attributes() & hidden != 0 {
                    continue;
                }
                let root = folder == path;
                let path = entry.path();
                let kind = if meta.is_dir() || (meta.is_symlink() && path.is_dir()) {
                    if by_source {
                        if root && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                            folders.push(path);
                        }
                        continue;
                    }
                    Kind::Folder
                } else if let Some(k) = Kind::media(&path) {
                    k
                } else {
                    continue;
                };
                let name = entry.file_name();
                items.push((
                    HSTRING::from(&name),
                    Entry {
                        path,
                        name: name.to_string_lossy().into_owned(),
                        kind,
                        modified: meta.last_write_time(),
                    },
                ));
            }
        }
        // 文件夹在前，最新的排在顶部。同一时间的文件按资源管理器的自然顺序排列。
        items.sort_unstable_by(|(a, x), (b, y)| {
            (x.kind != Kind::Folder)
                .cmp(&(y.kind != Kind::Folder))
                .then_with(|| {
                    if by_source {
                        x.source().cmp(y.source())
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| y.modified.cmp(&x.modified))
                .then_with(|| unsafe { StrCmpLogicalW(a, b) }.cmp(&0))
                .then_with(|| x.path.cmp(&y.path))
        });
        let entries: Vec<_> = items.into_iter().map(|(_, item)| item).collect();
        let target = if let Some(file) = file {
            Some(
                entries
                    .iter()
                    .position(|e| e.path == file)
                    .or_else(|| {
                        entries
                            .iter()
                            .position(|e| e.path.as_os_str().eq_ignore_ascii_case(file.as_os_str()))
                    })
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未找到该文件"))?,
            )
        } else {
            None
        };
        Ok(Self {
            path,
            entries,
            target,
        })
    }
}

pub(super) enum Task {
    Drives,
    Read { path: PathBuf, by_source: bool },
    Previews(Vec<(usize, PathBuf, Kind)>),
}

pub(super) enum Reply {
    Drives(Vec<super::places::Place>),
    Folder(io::Result<Listing>),
    Preview(usize, Option<Pixels>),
}

pub(super) struct Loader {
    tx: Sender<(usize, Task)>,
    rx: Receiver<(usize, Reply)>,
    generation: Arc<AtomicUsize>,
}

impl Loader {
    pub fn new(hwnd: HWND) -> io::Result<Self> {
        let (tx, jobs) = mpsc::channel::<(usize, Task)>();
        let (results, rx) = mpsc::sync_channel(8);
        let generation = Arc::new(AtomicUsize::new(0));
        let current = generation.clone();
        let address = hwnd.0 as isize;
        std::thread::Builder::new()
            .name("import-browser".into())
            .spawn(move || {
                let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                    .ok()
                    .ok()
                    .map(|_| super::super::ComApartment(std::marker::PhantomData));
                let mut media = None;
                while let Ok((id, task)) = jobs.recv() {
                    // 盘符变化与当前目录、视口无关。
                    let stale = || id != 0 && current.load(Ordering::Relaxed) != id;
                    if stale() {
                        continue;
                    }
                    let send = |reply| {
                        if stale() || results.send((id, reply)).is_err() {
                            return false;
                        }
                        // 消息仅唤醒界面，结果经私有通道传递，重开窗口也不会误用旧指针。
                        unsafe {
                            PostMessageW(Some(HWND(address as *mut _)), READY, WPARAM(0), LPARAM(0))
                                .is_ok()
                        }
                    };
                    match task {
                        Task::Drives => {
                            send(Reply::Drives(super::places::drives()));
                        }
                        Task::Read { path, by_source } => {
                            send(Reply::Folder(Listing::read(path, by_source, stale)));
                        }
                        Task::Previews(items) => {
                            for (index, path, kind) in items {
                                if stale() {
                                    break;
                                }
                                let pixels = match kind {
                                    Kind::Folder => com.as_ref().and_then(|_| folder_image(&path)),
                                    Kind::Image => Store::load_thumbnail(&path, 240, 160).ok(),
                                    Kind::Video => {
                                        let mf = media.get_or_insert_with(|| {
                                            crate::mf::MfThread::init().ok()
                                        });
                                        mf.as_ref().and_then(|_| {
                                            crate::video::probe_thumbnail(&path)
                                                .ok()
                                                .map(|(_, p)| p)
                                        })
                                    }
                                };
                                if !send(Reply::Preview(index, pixels)) {
                                    break;
                                }
                            }
                        }
                    }
                }
            })?;
        Ok(Self { tx, rx, generation })
    }

    pub fn refresh_drives(&self) {
        let _ = self.tx.send((0, Task::Drives));
    }

    pub fn request(&self, task: Task) -> bool {
        let id = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.tx.send((id, task)).is_ok()
    }

    pub fn take(&self) -> Option<Reply> {
        while let Ok((id, reply)) = self.rx.try_recv() {
            if id == 0 || self.generation.load(Ordering::Relaxed) == id {
                return Some(reply);
            }
        }
        None
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

// 使用系统提供的文件夹缩略图，和资源管理器一样显示文件夹中的内容。
// Windows 没有提供图像时，界面改画普通文件夹。
fn folder_image(path: &Path) -> Option<Pixels> {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::Shell::{
        IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT,
    };
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let bitmap = item
            .GetImage(SIZE { cx: 96, cy: 96 }, SIIGBF_RESIZETOFIT)
            .ok()?;
        let read = || {
            let mut meta = BITMAP::default();
            if GetObjectW(
                bitmap.into(),
                size_of::<BITMAP>() as i32,
                Some((&raw mut meta).cast()),
            ) == 0
            {
                return None;
            }
            let (w, h) = (meta.bmWidth, meta.bmHeight);
            if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
                return None;
            }
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut data = vec![0u8; (w * h * 4) as usize];
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let lines = GetDIBits(
                dc,
                bitmap,
                0,
                h as u32,
                Some(data.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            if lines != h {
                return None;
            }
            // Shell 缩略图使用预乘透明度；提前合成到白色底图，避免 GDI 黑边。
            for [b, g, r, a] in data.as_chunks_mut::<4>().0 {
                let white = 255 - *a;
                for c in [b, g, r] {
                    *c = c.saturating_add(white);
                }
                *a = 255;
            }
            Some(Pixels {
                width: w as u32,
                height: h as u32,
                data,
            })
        };
        let result = read();
        let _ = DeleteObject(bitmap.into());
        result
    }
}
