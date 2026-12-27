//! 目录枚举与预览均在后台执行。时间分组不修改原始文件树。
use crate::storage::{Pixels, Store, is_video_path};
use jiff::{Timestamp, tz::TimeZone};
use std::collections::HashMap;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, GetLogicalDrives,
};
use windows::Win32::UI::Shell::StrCmpLogicalW;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;
use windows::core::HSTRING;

#[path = "loader/jobs.rs"]
mod jobs;
pub(super) use jobs::Loader;

pub(super) const READY: u32 = WM_APP + 13;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Folder,
    Batch {
        images: usize,
        videos: usize,
        pdfs: usize,
    },
    Image,
    Video,
    Pdf,
}

impl Kind {
    pub fn is_folder(self) -> bool {
        matches!(self, Self::Folder | Self::Batch { .. })
    }

    pub fn can_enlarge(self) -> bool {
        matches!(self, Self::Image | Self::Pdf)
    }

    fn media(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if crate::dialogs::IMAGE_EXTENSIONS
            .iter()
            .any(|s| s.eq_ignore_ascii_case(ext))
        {
            Some(Self::Image)
        } else if crate::storage::is_pdf_path(path) && !cfg!(target_vendor = "win7") {
            Some(Self::Pdf)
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
    Pdf,
}

impl Filter {
    pub const CHOICES: [(Self, &'static str); 4] = [
        (Self::Images, "图片"),
        (Self::Videos, "视频"),
        (Self::All, "全部"),
        (Self::Pdf, "PDF"),
    ];

    pub fn allows(self, kind: Kind) -> bool {
        if let Kind::Batch {
            images,
            videos,
            pdfs,
        } = kind
        {
            return self.count(images, videos, pdfs) > 0;
        }
        kind == Kind::Folder
            || self == Self::All
            || matches!(
                (self, kind),
                (Self::Images, Kind::Image) | (Self::Videos, Kind::Video) | (Self::Pdf, Kind::Pdf)
            )
    }

    pub fn count(self, images: usize, videos: usize, pdfs: usize) -> usize {
        match self {
            Self::Images => images,
            Self::Videos => videos,
            Self::Pdf => pdfs,
            Self::All => images + videos + pdfs,
        }
    }
}

pub(super) struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub time: Timestamp,
    pub video_cover: Option<PathBuf>,
    pub pdf_cover: Option<PathBuf>,
}

impl Entry {
    /// 混合分组跟随类型筛选切换到对应的封面。
    pub fn preview(&self, filter: Filter) -> (PathBuf, Kind) {
        match self.kind {
            Kind::Batch { .. } => {
                let alternative = match filter {
                    Filter::Videos => self.video_cover.as_ref(),
                    Filter::Pdf => self.pdf_cover.as_ref(),
                    _ => None,
                };
                let path = alternative.unwrap_or(&self.path);
                (path.clone(), super::media_kind(path))
            }
            kind => (self.path.clone(), kind),
        }
    }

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

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(super) struct Location {
    pub path: PathBuf,
    // 虚拟文件夹以首张的拍摄时间标识，不把显示名拼进磁盘路径。
    pub batch: Option<Timestamp>,
}

impl From<PathBuf> for Location {
    fn from(path: PathBuf) -> Self {
        Self { path, batch: None }
    }
}

pub(super) fn time_label(time: Timestamp, zone: &TimeZone) -> String {
    let local = time.to_zoned_datetime(zone.clone());
    let period = if local.hour() < 12 {
        "上午"
    } else {
        "下午"
    };
    let hour = (local.hour() + 11) % 12 + 1;
    format!("{period} {hour}:{:02}", local.minute())
}

pub(super) struct Listing {
    pub location: Location,
    pub entries: Vec<Entry>,
    pub target: Option<usize>,
    /// 当天未作为普通文件列出的成员。恢复跨组勾选时据此剔除已移走的文件。
    pub batch_members: Vec<(PathBuf, Timestamp)>,
}

impl Listing {
    fn read(
        location: Location,
        by_source: bool,
        anchors: Vec<PathBuf>,
        album: &Path,
        store: &Store,
        stale: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let Location { mut path, batch } = location;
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
                        time: Timestamp::UNIX_EPOCH,
                        video_cover: None,
                        pdf_cover: None,
                    }
                })
                .collect();
            return Ok(Self {
                location: path.into(),
                entries,
                target: None,
                batch_members: Vec::new(),
            });
        }
        path = std::path::absolute(path)?;
        let file = if path.is_file() {
            if Kind::media(&path).is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "请选择支持的图片、视频或 PDF",
                ));
            }
            let file = path.clone();
            path.pop();
            Some(file)
        } else {
            None
        };
        let day = path
            .strip_prefix(album)
            .ok()
            .filter(|day| day.to_str().and_then(crate::storage::parse_day).is_some());
        let metadata = (day.is_some() || (by_source && path == album))
            .then(|| store.album_metadata(album, day));
        let group = day.is_some() && (!by_source || batch.is_some());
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
                    if by_source && !group {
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
                // 整理或恢复旧照片会更新目录的修改时间，日期目录仍按日历排序。
                let folder_day = if folder == album && kind == Kind::Folder {
                    name.to_str().and_then(crate::storage::parse_day)
                } else {
                    None
                };
                let record = metadata
                    .as_ref()
                    .and_then(|t| t.get(path.strip_prefix(album).ok()?));
                let time = record
                    .map(|(time, _)| *time)
                    .or_else(|| {
                        meta.modified()
                            .ok()
                            .and_then(|t| Timestamp::try_from(t).ok())
                    })
                    .unwrap_or(Timestamp::UNIX_EPOCH);
                items.push((
                    HSTRING::from(&name),
                    folder_day,
                    Entry {
                        path,
                        name: record
                            .and_then(|(_, title)| title.clone())
                            .unwrap_or_else(|| name.to_string_lossy().into_owned()),
                        kind,
                        time,
                        video_cover: None,
                        pdf_cover: None,
                    },
                ));
            }
        }
        // 文件夹在前，最新的排在顶部。同一时间的文件按资源管理器的自然顺序排列。
        items.sort_unstable_by(|(a, day_a, x), (b, day_b, y)| {
            (x.kind != Kind::Folder)
                .cmp(&(y.kind != Kind::Folder))
                .then_with(|| day_b.cmp(day_a))
                .then_with(|| {
                    if by_source && !group {
                        x.source().cmp(y.source())
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| y.time.cmp(&x.time))
                .then_with(|| unsafe { StrCmpLogicalW(a, b) }.cmp(&0))
                .then_with(|| x.path.cmp(&y.path))
        });
        let mut entries: Vec<_> = items.into_iter().map(|(_, _, item)| item).collect();
        let mut location = Location::from(path);
        let mut batch_members = Vec::new();
        if group {
            (location.batch, batch_members) =
                group_by_capture(&mut entries, batch, file.as_deref(), anchors);
            if by_source && location.batch.is_some() {
                entries.sort_by(|x, y| x.source().cmp(y.source()));
            }
        }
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
            location,
            entries,
            target,
            batch_members,
        })
    }
}

// 已按时间倒序排列。以相邻两次拍摄的间隔划分，允许一次连续拍摄跨越整点。
fn group_by_capture(
    entries: &mut Vec<Entry>,
    requested: Option<Timestamp>,
    target: Option<&Path>,
    anchors: Vec<PathBuf>,
) -> (Option<Timestamp>, Vec<(PathBuf, Timestamp)>) {
    const BREAK_NS: i128 = 10 * 60 * 1_000_000_000;
    let folders = entries.partition_point(|e| e.kind == Kind::Folder);
    let items = &entries[folders..];
    // 刷新时首张可能已删除。优先选择仍在的焦点/勾选文件，再尝试其余成员。
    let anchor = if anchors.is_empty() {
        None
    } else {
        let ranks: HashMap<_, _> = anchors
            .into_iter()
            .enumerate()
            .rev()
            .map(|(i, p)| (p, i))
            .collect();
        items
            .iter()
            .filter_map(|e| ranks.get(&e.path).map(|&rank| (rank, e.time)))
            .min_by_key(|&(rank, _)| rank)
            .map(|(_, time)| time)
    };
    let requested = anchor.or(requested);
    let adjacent =
        |a: &Entry, b: &Entry| a.time.as_nanosecond() - b.time.as_nanosecond() < BREAK_NS;
    if requested.is_some() || target.is_some() {
        let mut offset = folders;
        for files in items.chunk_by(adjacent) {
            let start = files.last().unwrap().time;
            if requested.is_some_and(|t| (start..=files[0].time).contains(&t))
                || target.is_some_and(|path| {
                    files
                        .iter()
                        .any(|e| e.path.as_os_str().eq_ignore_ascii_case(path.as_os_str()))
                })
            {
                let current = entries.drain(offset..offset + files.len()).collect();
                let mut others = Vec::with_capacity(entries.len() - folders);
                for group in entries[folders..].chunk_by_mut(adjacent) {
                    let time = group.last().unwrap().time;
                    others.extend(
                        group
                            .iter_mut()
                            .map(|e| (std::mem::take(&mut e.path), time)),
                    );
                }
                *entries = current;
                return (Some(start), others);
            }
            offset += files.len();
        }
    }
    let mut batches = Vec::new();
    let zone = TimeZone::system();
    for files in items.chunk_by(adjacent) {
        let first = files.last().unwrap();
        let start = first.time;
        let images = files.iter().filter(|e| e.kind == Kind::Image).count();
        let videos = files.iter().filter(|e| e.kind == Kind::Video).count();
        let find = |kind| files.iter().find(|e| e.kind == kind);
        let cover = find(Kind::Image)
            .or_else(|| find(Kind::Video))
            .unwrap_or(first);
        let alternative = |kind| {
            find(kind)
                .filter(|_| kind != cover.kind)
                .map(|e| e.path.clone())
        };
        batches.push(Entry {
            path: cover.path.clone(),
            name: time_label(start, &zone),
            time: start,
            kind: Kind::Batch {
                images,
                videos,
                pdfs: files.len() - images - videos,
            },
            video_cover: alternative(Kind::Video),
            pdf_cover: alternative(Kind::Pdf),
        });
    }
    let mut members = Vec::with_capacity(items.len());
    let mut media = entries.drain(folders..);
    for batch in &batches {
        if let Kind::Batch {
            images,
            videos,
            pdfs,
        } = batch.kind
        {
            members.extend(
                media
                    .by_ref()
                    .take(images + videos + pdfs)
                    .map(|e| (e.path, batch.time)),
            );
        }
    }
    drop(media);
    entries.extend(batches);
    (None, members)
}

pub(super) enum Task {
    Drives,
    Read {
        location: Location,
        by_source: bool,
        anchors: Vec<PathBuf>,
    },
    Previews(Vec<(usize, PathBuf, Kind)>),
    Enlarge {
        path: PathBuf,
        width: u32,
        height: u32,
    },
}

pub(super) enum Reply {
    Drives(Vec<super::places::Place>),
    Folder(io::Result<Listing>),
    Preview(usize, Option<Pixels>),
    Enlarged(Option<Pixels>),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: Kind, seconds: i64) -> Entry {
        Entry {
            path: name.into(),
            name: name.into(),
            kind,
            time: Timestamp::from_second(seconds).unwrap(),
            video_cover: None,
            pdf_cover: None,
        }
    }

    #[test]
    fn batch_members_and_filter_specific_covers_match_their_physical_files() {
        let mut entries = vec![
            entry("资料", Kind::Folder, 0),
            entry("录像.mp4", Kind::Video, 1600),
            entry("课堂.jpg", Kind::Image, 1500),
            entry("旧图.png", Kind::Image, 900),
        ];
        let (_, members) = group_by_capture(&mut entries, None, None, vec![]);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[1].preview(Filter::All),
            ("课堂.jpg".into(), Kind::Image)
        );
        assert_eq!(
            entries[1].preview(Filter::Videos),
            ("录像.mp4".into(), Kind::Video)
        );
        assert_eq!(
            members,
            vec![
                ("录像.mp4".into(), entries[1].time),
                ("课堂.jpg".into(), entries[1].time),
                ("旧图.png".into(), entries[2].time),
            ]
        );
    }

    #[cfg(not(target_vendor = "win7"))]
    #[test]
    fn pdf_album_uses_original_names_in_time_and_source_views() {
        let root = std::env::temp_dir().join(format!("easicam-album-pdf-{}", std::process::id()));
        let album = root.join("相册");
        let store = Store::at(
            root.join("config"),
            crate::storage::Settings {
                photo_dir: album.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        let source = root.join("光的反射.pdf");
        let jpg = root.join("课堂.jpg");
        crate::pdf::fixture(&source);
        image::RgbImage::new(16, 8).save(&jpg).unwrap();
        store.import_photo(&jpg).unwrap();
        let pdf = store
            .commit_imports(vec![store.prepare_import_pdf(&source).unwrap()])
            .unwrap()
            .remove(0);
        let read = |location, by_source| {
            Listing::read(location, by_source, vec![], &album, &store, || false).unwrap()
        };
        let day = pdf.path.parent().unwrap().to_owned();
        let batches = read(Location::from(day.clone()), false);
        assert_eq!(batches.batch_members.len(), 2);
        let [batch] = batches.entries.as_slice() else {
            panic!("同批导入文件应在一起")
        };
        assert_eq!(batch.preview(Filter::Pdf), (pdf.path.clone(), Kind::Pdf));
        assert!(Filter::Pdf.allows(batch.kind));
        assert!(!Filter::Videos.allows(batch.kind));
        for files in [
            read(
                Location {
                    path: day,
                    batch: Some(batch.time),
                },
                false,
            ),
            read(Location::from(album.clone()), true),
        ] {
            let entry = files
                .entries
                .iter()
                .find(|file| file.kind == Kind::Pdf)
                .unwrap();
            assert_eq!(entry.name, "光的反射.pdf");
            assert_eq!(entry.path, pdf.path);
        }
        let copy = store
            .commit_imports(vec![store.prepare_import_pdf(&pdf.path).unwrap()])
            .unwrap()
            .remove(0);
        assert_eq!(copy.pdf, pdf.pdf);
        assert!(!pdf.contains_id(copy.id));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refresh_follows_a_surviving_member_when_first_photo_is_gone() {
        let mut entries = vec![
            entry("另组.jpg", Kind::Image, 3600),
            entry("保留.jpg", Kind::Image, 300),
        ];
        let (batch, members) = group_by_capture(
            &mut entries,
            Some(Timestamp::UNIX_EPOCH),
            None,
            vec!["已移走.jpg".into(), "保留.jpg".into()],
        );
        assert_eq!(
            members,
            [("另组.jpg".into(), Timestamp::from_second(3600).unwrap())]
        );
        assert_eq!(batch, Some(Timestamp::from_second(300).unwrap()));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "保留.jpg");
    }
}
