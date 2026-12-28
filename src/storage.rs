//! Persistent settings, managed photos, and crash recovery data.
//!
//! The store is path based and contains no UI or worker threads. Callers can
//! move its synchronous file operations to their own background executor.

use image::{DynamicImage, GrayImage, ImageFormat, RgbImage, RgbaImage};
use jiff::{Timestamp, ZonedDateTime, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The largest settings, photo registry or session marker read.
const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;
/// The largest recovery file written or read: a long day of ink, with the
/// boards its undo steps keep, can pass the state files' limit by far.
const MAX_RECOVERY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 100_000_000;
const STALE_TEMP_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CONFIG_AUTHORITY: &str = "active-config.json";
const CONFIG_FILES: [&str; 5] = [
    "settings.json",
    "managed-photos.json",
    "session.json",
    "recovery.json",
    "gpu-upload.json",
];

/// 分辨率和帧率按物理设备实例保存。空分辨率表示自动协商。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoPreference {
    pub resolution: Option<(u32, u32)>,
    pub high: bool,
}

impl Default for VideoPreference {
    fn default() -> Self {
        Self {
            resolution: None,
            high: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub photo_dir: PathBuf,
    pub retention_days: Option<u32>,
    pub resolution: Option<(u32, u32)>,
    pub prefer_high_frame_rate: bool,
    pub device_link: Option<String>,
    pub video_profiles: BTreeMap<String, VideoPreference>,
    pub desk_calibration: BTreeMap<String, crate::doc_scan::desk::Corners>,
    pub appearance: crate::theme::Appearance,
    pub software_focus: SoftwareFocusSettings,
    pub ink_pressure: u8,
    pub steady_ink: bool,
    pub prediction: crate::ink_predict::PredictionSettings,
    pub detailed_logging: bool,
    pub jpeg_quality: u8,
    pub auto_denoise: bool,
    pub enhancement: crate::enhance::Options,
}

mod focus;
#[cfg(any(windows, test))]
pub(crate) use focus::{FocusChange, FocusCurve};
pub use focus::{FocusPoint, SoftwareFocusSettings};

impl Settings {
    pub fn photo_quality(&self) -> u8 {
        match self.jpeg_quality {
            q @ (75 | 90 | 95 | 100) => q,
            _ => 95,
        }
    }

    pub fn video_for(&self, path: &str) -> VideoPreference {
        let key = crate::layout::device_instance(path);
        self.video_profiles.get(&key).copied().unwrap_or_else(|| {
            if self.video_profiles.is_empty()
                && self.device_link.as_ref().map_or_else(
                    || crate::camera::presenter(path).is_some(),
                    |old| crate::layout::device_instance(old) == key,
                )
            {
                VideoPreference {
                    resolution: self.resolution,
                    high: self.prefer_high_frame_rate,
                }
            } else {
                VideoPreference::default()
            }
        })
    }

    /// 旧版只有一份分辨率和帧率。首次切换前仅迁移给上次选中的展台。
    pub fn migrate_video(&mut self) {
        if self.video_profiles.is_empty()
            && let Some(path) = &self.device_link
        {
            self.video_profiles
                .insert(crate::layout::device_instance(path), self.video_for(path));
        }
    }

    pub fn set_video(&mut self, path: &str, pref: VideoPreference) {
        self.migrate_video();
        self.video_profiles
            .insert(crate::layout::device_instance(path), pref);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            photo_dir: default_photo_dir(),
            retention_days: Some(180),
            resolution: None,
            prefer_high_frame_rate: true,
            device_link: None,
            video_profiles: Default::default(),
            desk_calibration: Default::default(),
            appearance: crate::theme::Appearance::default(),
            software_focus: SoftwareFocusSettings::default(),
            ink_pressure: 100,
            steady_ink: false,
            prediction: Default::default(),
            detailed_logging: false,
            jpeg_quality: 95,
            auto_denoise: true,
            enhancement: Default::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    /// Packed BGRA pixels, four bytes per pixel.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PdfInfo {
    pub name: String,
    pub pages: u32,
    #[serde(default)]
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedPhoto {
    pub id: u64,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    #[serde(with = "local_datetime")]
    pub created: ZonedDateTime,
    /// A video's length in milliseconds, for the sidebar; none for a picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 文档只有一份磁盘副本，所有页沿用它的登记信息。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf: Option<PdfInfo>,
}

/// 4419's `FileFilterExtension.VideoFilter` / `FileUtil.VideoType`: what
/// counts as a video, by extension.
pub const VIDEO_EXTENSIONS: [&str; 8] = ["rm", "rmvb", "wmv", "avi", "mp4", "3gp", "mkv", "flv"];

/// 视频海报与播放画面共用的画布尺寸。
pub const VIDEO_PAGE: (u32, u32) = (1280, 720);

/// Whether `path` names a video by its extension, as 4419 tells them apart.
pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

pub fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

impl SavedPhoto {
    pub fn page_count(&self) -> u32 {
        self.pdf.as_ref().map_or(1, |pdf| pdf.pages.max(1))
    }

    pub fn contains_id(&self, id: u64) -> bool {
        id.checked_sub(self.id)
            .is_some_and(|i| i < u64::from(self.page_count()))
    }

    /// An imported video rather than a picture: its copy kept the video's
    /// extension.
    pub fn is_video(&self) -> bool {
        is_video_path(&self.path)
    }
}

/// 仅持有本次新建的副本，绝不把用户选择的源文件放入回滚列表。
pub(crate) struct PendingImport {
    photo_root: PathBuf,
    photo: SavedPhoto,
    rollback: ImportRollback,
}

struct ImportRollback(Option<PathBuf>);

const IMPORT_CHUNK: usize = 1024 * 1024;

type CopyObserver = Box<dyn FnMut(u64) -> bool>;
thread_local! {
    static COPY_PROGRESS: std::cell::RefCell<Option<CopyObserver>> = const { std::cell::RefCell::new(None) };
}

/// 只观察当前工作线程的复制，避免相机保存、其他导入或下一项任务串用进度。
#[cfg(any(windows, test))]
pub(crate) fn with_copy_progress<T>(
    callback: impl FnMut(u64) -> bool + 'static,
    work: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<CopyObserver>);
    impl Drop for Restore {
        fn drop(&mut self) {
            COPY_PROGRESS.set(self.0.take());
        }
    }
    let _restore = Restore(COPY_PROGRESS.replace(Some(Box::new(callback))));
    work()
}

fn report_copy(copied: u64) -> io::Result<()> {
    if COPY_PROGRESS.with_borrow_mut(|observer| observer.as_mut().is_none_or(|f| f(copied))) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::Interrupted, "已取消导入"))
    }
}

fn copy_import(input: &mut File, output: &mut File, pdf: Option<&mut PdfInfo>) -> io::Result<()> {
    use std::hash::{DefaultHasher, Hasher};
    report_copy(0)?;
    let length = input.metadata()?.len();
    let mut buffer = vec![0; length.min(IMPORT_CHUNK as u64) as usize];
    let mut copied = 0;
    let mut document = pdf;
    while copied < length {
        let chunk = (length - copied).min(IMPORT_CHUNK as u64) as usize;
        input.read_exact(&mut buffer[..chunk])?;
        if let Some(info) = document.take() {
            // 只用于找回阅读位置。复制时采样文件头，避免为识别文档再读一次文件。
            let mut hash = DefaultHasher::new();
            hash.write(&length.to_le_bytes());
            hash.write(&buffer[..chunk.min(64 * 1024)]);
            info.fingerprint = hash.finish();
        }
        output.write_all(&buffer[..chunk])?;
        copied += chunk as u64;
        report_copy(copied)?;
    }
    if input.read(&mut [0])? != 0 {
        return Err(io::Error::other("导入期间源文件大小发生变化"));
    }
    output.flush()
}

impl Drop for ImportRollback {
    fn drop(&mut self) {
        if let Some(path) = &self.0
            && let Err(error) = remove_if_present(path)
        {
            crate::diagnostic!("清理未完成的导入副本 {} 失败：{error}", path.display());
        }
    }
}

#[derive(Clone)]
pub struct Store {
    root: Arc<PathBuf>,
    state: Arc<Mutex<StoreState>>,
    writers: Arc<StoreWriters>,
}

#[derive(Default)]
struct StoreWriters {
    settings: Mutex<()>,
    registry: Mutex<()>,
    recovery: Mutex<()>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ManagedPhoto {
    id: u64,
    photo_root: PathBuf,
    relative_path: PathBuf,
    #[serde(with = "local_datetime")]
    created: ZonedDateTime,
    width: u32,
    height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pdf: Option<PdfInfo>,
    // 扫描只按目录和文件名推断归属，自动清理须跳过这类条目。
    #[serde(default)]
    inferred: bool,
    // 兼容旧登记表中已校正的保留期起算日。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retention_start: Option<String>,
}

impl ManagedPhoto {
    fn from_saved(photo_root: &Path, photo: &SavedPhoto) -> io::Result<Self> {
        let relative_path = photo.path.strip_prefix(photo_root).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "photo escaped storage directory",
            )
        })?;
        Ok(Self {
            id: photo.id,
            photo_root: photo_root.to_owned(),
            relative_path: relative_path.to_owned(),
            created: photo.created.clone(),
            width: photo.width,
            height: photo.height,
            duration_ms: photo.duration_ms,
            pdf: photo.pdf.clone(),
            inferred: false,
            retention_start: None,
        })
    }

    fn retention_start(&self) -> Date {
        self.retention_start
            .as_deref()
            .and_then(parse_day)
            .unwrap_or_else(|| self.created.date())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Registry<P = Vec<ManagedPhoto>> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    portable_home: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    detached: Vec<u64>,
    photos: P,
    last_cleanup_day: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rebuild_pending: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_observed_day: Option<String>,
}

impl Registry {
    /// 旧版把默认照片根目录写成绝对路径。迁移前先改为当前副本，不能先访问、清理旧盘。
    fn relocate(&mut self, root: &Path) -> bool {
        if self.portable_home.as_deref() == Some(root) {
            return false;
        }
        let old = self.portable_home.replace(root.to_owned());
        let local = root.join("photos");
        let legacy = |p: &Path| {
            old.as_ref().map_or_else(
                || p.ends_with("Data/photos"),
                |base| p == base.join("photos"),
            )
        };
        for photo in &mut self.photos {
            if legacy(&photo.photo_root) {
                photo.photo_root = local.clone();
            } else if photo.photo_root != local {
                // 无法证明迁移后外部目录仍属于当前副本，只允许浏览和解除登记。
                photo.inferred = true;
                self.detached.push(photo.id);
            }
        }
        self.detached.sort_unstable();
        self.detached.dedup();
        self.rebuild_pending.retain_mut(|path| {
            if legacy(path) {
                *path = local.clone();
            }
            *path == local
        });
        true
    }
}

/// 只保存登记表下标。按日期打开时仅遍历当日记录，按来源查看时只取 PDF。
#[derive(Default)]
struct AlbumIndex {
    folders: BTreeMap<PathBuf, Vec<usize>>,
    pdfs: BTreeMap<PathBuf, Vec<usize>>,
    paths: std::collections::HashMap<PathBuf, Vec<usize>>,
}

impl AlbumIndex {
    fn build(entries: &[ManagedPhoto]) -> Self {
        let mut index = Self::default();
        index.extend(0, entries);
        index
    }

    fn extend(&mut self, start: usize, entries: &[ManagedPhoto]) {
        for (row, photo) in (start..).zip(entries) {
            let path = photo.photo_root.join(&photo.relative_path);
            if !photo.inferred {
                if let Some(folder) = path.parent() {
                    self.folders.entry(folder.to_owned()).or_default().push(row);
                }
                if photo.pdf.is_some() {
                    self.pdfs
                        .entry(photo.photo_root.clone())
                        .or_default()
                        .push(row);
                }
            }
            self.paths.entry(path).or_default().push(row);
        }
    }
}

struct StoreState {
    settings: Settings,
    registry: Arc<Registry>,
    index: AlbumIndex,
    registry_needs_save: bool,
    recovery_available: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Recovery<T> {
    #[serde(with = "local_datetime")]
    pub activity: ZonedDateTime,
    pub payload: T,
}

#[derive(Serialize, Deserialize)]
struct SessionMarker {
    unclean: bool,
}

#[derive(Serialize, Deserialize)]
struct ConfigAuthority {
    generation: u64,
    migrated: bool,
}

impl ConfigAuthority {
    fn data_dir(&self, root: &Path) -> PathBuf {
        if self.migrated {
            root.join(format!("config-{}", self.generation))
        } else {
            root.to_owned()
        }
    }
}

impl Store {
    /// Reads startup preferences without changing the prior session marker.
    pub fn read_settings() -> io::Result<Settings> {
        let root = config_dir()?;
        startup_settings(&root)
    }

    /// 打开当前用户的存储，恢复标记随快照写入和会话结束更新。
    pub fn open() -> io::Result<Self> {
        let root = config_dir()?;
        let settings = startup_settings(&root)?;
        Self::at(root, settings)
    }

    /// Creates a store at a caller-selected config directory, useful for tests
    /// and portable deployments.
    pub fn at(root: impl Into<PathBuf>, settings: Settings) -> io::Result<Self> {
        let root = root.into();
        validate_settings(&settings)?;
        fs::create_dir_all(&root)?;
        clean_stale_temps(&root, config_temp);
        let registry_path = root.join("managed-photos.json");
        let (mut registry, damaged) = match read_json::<Registry>(&registry_path) {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                // 先留存损坏文件，再原子发布带待重建目录的新登记表。
                let backup = damaged_path(&registry_path);
                if let Err(e) = fs::hard_link(&registry_path, &backup)
                    .or_else(|_| fs::copy(&registry_path, &backup).map(|_| ()))
                    && !cfg!(test)
                {
                    crate::diagnostic!("照片登记表副本留存失败：{e}");
                }
                (
                    Registry {
                        rebuild_pending: vec![settings.photo_dir.clone()],
                        ..Registry::default()
                    },
                    true,
                )
            }
            registry => (registry?.unwrap_or_default(), false),
        };
        let relocated =
            portable_root().as_deref() == Some(root.as_path()) && registry.relocate(&root);
        let registry_needs_save = if rebuild_pending(&mut registry) || damaged || relocated {
            persist_registry(&root, &registry).is_err_and(|e| {
                if !cfg!(test) {
                    crate::diagnostic!("照片登记表恢复结果未保存：{e}");
                }
                true
            })
        } else {
            false
        };
        // A marker cut short by a power cut was being written while the
        // program ran: the session it belongs to did not end cleanly.
        let recovery_available = match read_json::<SessionMarker>(&root.join("session.json")) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                set_aside(&root.join("session.json"), &e);
                true
            }
            marker => marker?.map(|marker| marker.unclean).unwrap_or(false),
        };
        let store = Self {
            root: Arc::new(root),
            writers: Arc::new(StoreWriters::default()),
            state: Arc::new(Mutex::new(StoreState {
                settings,
                index: AlbumIndex::build(&registry.photos),
                registry: Arc::new(registry),
                registry_needs_save,
                recovery_available,
            })),
        };
        // 有恢复记录的会话需要保留标记。新快照写完前保留干净标记，
        // 避免上次收尾未能删除的旧快照在再次启动后冒充新记录。
        if recovery_available {
            store.write_marker(true)?;
        }
        Ok(store)
    }

    /// 设置、照片登记表和恢复记录所在的实际目录。
    pub fn data_dir(&self) -> &Path {
        self.root.as_ref()
    }

    pub fn settings(&self) -> Settings {
        self.state
            .lock()
            .expect("store lock poisoned")
            .settings
            .clone()
    }

    #[cfg(windows)]
    pub(crate) fn cached_upload(&self) -> Option<crate::live_texture::CachedUpload> {
        read_json(&self.root.join("gpu-upload.json")).ok().flatten()
    }

    #[cfg(windows)]
    pub(crate) fn save_cached_upload(&self, cache: &crate::live_texture::CachedUpload) {
        if let Err(e) = write_json_atomic(&self.root.join("gpu-upload.json"), cache) {
            crate::diagnostic!("无法保存 GPU 上传方式：{e}");
        }
    }

    /// 验证并保存设置。照片目录在实际拍照或导入时创建。
    pub fn save_settings(&self, settings: Settings) -> io::Result<()> {
        validate_settings(&settings)?;
        let _writer = self.writers.settings.lock().map_err(lock_error)?;
        let mut stored = settings.clone();
        if portable_root().as_deref() == Some(self.root.as_path())
            && settings.photo_dir == self.root.join("photos")
        {
            stored.photo_dir = "photos".into();
        }
        write_json_atomic(&self.root.join("settings.json"), &stored)?;
        self.state.lock().map_err(lock_error)?.settings = settings;
        Ok(())
    }

    /// Encodes a complete BGRA frame as JPEG after applying the live-view
    /// orientation. `quarter_turns` is clockwise modulo four.
    pub fn save_photo(
        &self,
        pixels: Pixels,
        quarter_turns: u8,
        mirror: bool,
    ) -> io::Result<SavedPhoto> {
        self.save_photo_inner(pixels, quarter_turns, mirror, false, |_| Ok(()))
            .map(|(photo, _)| photo)
    }

    /// 写入接收端可读取的 JPEG，收到确认后才登记到相册。
    #[cfg(any(windows, test))]
    pub(crate) fn save_photo_after_confirmation(
        &self,
        pixels: Pixels,
        quarter_turns: u8,
        mirror: bool,
        confirm: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<SavedPhoto> {
        self.save_photo_inner(pixels, quarter_turns, mirror, false, confirm)
            .map(|(photo, _)| photo)
    }

    /// Save a captured frame and return its display-ready pixels without
    /// decoding the JPEG that was just written.
    pub fn save_photo_with_preview(
        &self,
        pixels: Pixels,
        quarter_turns: u8,
        mirror: bool,
    ) -> io::Result<(SavedPhoto, Pixels)> {
        let (photo, preview) =
            self.save_photo_inner(pixels, quarter_turns, mirror, true, |_| Ok(()))?;
        Ok((photo, preview.expect("preview requested")))
    }

    fn save_photo_inner(
        &self,
        pixels: Pixels,
        quarter_turns: u8,
        mirror: bool,
        retain_preview: bool,
        confirm: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<(SavedPhoto, Option<Pixels>)> {
        let (image, preview) = prepare_photo(pixels, quarter_turns, mirror, retain_preview)?;
        let (width, height) = image.dimensions();
        let dyn_image = DynamicImage::ImageRgb8(image);
        let (id, photo_root, path, created) = self.new_photo_path("jpg", 1)?;
        let temp = temp_path(&path);
        let result = (|| {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            let mut writer = BufWriter::new(file);
            let quality = self
                .state
                .lock()
                .expect("store lock poisoned")
                .settings
                .photo_quality();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, quality)
                .encode_image(&dyn_image)
                .map_err(image_error)?;
            writer.flush()?;
            drop(writer);
            drop(dyn_image);
            rename_new(&temp, &path)?;
            if let Err(error) = confirm(&path) {
                if let Err(cleanup) = fs::remove_file(&path)
                    && cleanup.kind() != io::ErrorKind::NotFound
                {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error}，同时无法清理本次拍摄的文件：{cleanup}"),
                    ));
                }
                return Err(error);
            }
            let photo = SavedPhoto {
                id,
                path: path.clone(),
                width,
                height,
                created,
                duration_ms: None,
                pdf: None,
            };
            self.register(&photo_root, &photo)?;
            Ok(photo)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.map(|photo| (photo, preview))
    }

    /// Copies a supported image into the managed photo tree after validating
    /// that it can be decoded. The user's source file is never registered.
    pub fn import_photo(&self, source: &Path) -> io::Result<SavedPhoto> {
        let item = self.prepare_import_photo(source)?;
        Ok(self.commit_imports(vec![item])?.remove(0))
    }

    pub(crate) fn prepare_import_photo(&self, source: &Path) -> io::Result<PendingImport> {
        let (decoded, format) = decode_image_as(source)?;
        let dimensions = (decoded.width(), decoded.height());
        drop(decoded);
        // Named for what it holds: a JPEG saved as .jfif, .jpe or with no
        // extension stays a picture to Explorer and EasiNote.
        let extension = match format {
            ImageFormat::Png => "png",
            ImageFormat::Bmp => "bmp",
            _ => "jpg",
        };
        self.stage_import(source, extension, dimensions, None, None)
    }

    #[cfg(windows)]
    pub(crate) fn prepare_import_pdf(&self, source: &Path) -> io::Result<PendingImport> {
        let (pages, width, height) = crate::pdf::inspect(source)?;
        // 通过展台相册再次导入时沿用原始文档名。
        let name = {
            let state = self.state.lock().map_err(lock_error)?;
            state
                .index
                .paths
                .get(source)
                .into_iter()
                .flatten()
                .find_map(|&row| {
                    state.registry.photos[row]
                        .pdf
                        .as_ref()
                        .map(|pdf| pdf.name.clone())
                })
        }
        .unwrap_or_else(|| {
            source
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        self.stage_import(
            source,
            "pdf",
            (width, height),
            None,
            Some(PdfInfo {
                name,
                pages,
                fingerprint: 0,
            }),
        )
    }

    /// Copies a video into the managed photo tree: the same dated folders,
    /// registry, retention and deletion as photos. The caller has checked that
    /// it plays and gives its frame size and length, which the registry keeps
    /// for the sidebar. The copy keeps the source's extension, lowercased,
    /// which is what tells a video from a photo.
    pub fn import_video(
        &self,
        source: &Path,
        width: u32,
        height: u32,
        duration: std::time::Duration,
    ) -> io::Result<SavedPhoto> {
        let item = self.prepare_import_video(source, width, height, duration)?;
        Ok(self.commit_imports(vec![item])?.remove(0))
    }

    pub(crate) fn prepare_import_video(
        &self,
        source: &Path,
        width: u32,
        height: u32,
        duration: Duration,
    ) -> io::Result<PendingImport> {
        let extension = source
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "video has no usable extension")
            })?;
        let duration_ms = duration.as_millis().min(u64::MAX as u128) as u64;
        self.stage_import(
            source,
            &extension,
            (width, height),
            (duration_ms > 0).then_some(duration_ms),
            None,
        )
    }

    /// 复制与解码均在登记表锁外进行，提交前目录浏览和重建都看不到半成品。
    fn stage_import(
        &self,
        source: &Path,
        extension: &str,
        (width, height): (u32, u32),
        duration_ms: Option<u64>,
        mut pdf: Option<PdfInfo>,
    ) -> io::Result<PendingImport> {
        let pages = pdf.as_ref().map_or(1, |pdf| pdf.pages);
        let (id, photo_root, path, created) = self.new_photo_path(extension, pages)?;
        let temp = temp_path(&path);
        let mut input = File::open(source)?;
        let output = File::create_new(&temp)?;
        let rollback = ImportRollback(Some(temp));
        let mut output = output;
        copy_import(&mut input, &mut output, pdf.as_mut())?;
        Ok(PendingImport {
            photo_root,
            rollback,
            photo: SavedPhoto {
                id,
                path,
                width,
                height,
                created,
                duration_ms,
                pdf,
            },
        })
    }

    /// 一批只持久化一次登记表。中途失败则自动回收本批已改名和仍在暂存的副本。
    pub(crate) fn commit_imports(
        &self,
        mut items: Vec<PendingImport>,
    ) -> io::Result<Vec<SavedPhoto>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let _writer = self.writers.registry.lock().map_err(lock_error)?;
        let mut entries = Vec::with_capacity(items.len());
        for item in &mut items {
            let entry = ManagedPhoto::from_saved(&item.photo_root, &item.photo)?;
            let temp = item.rollback.0.as_mut().expect("uncommitted import");
            rename_new(temp, &item.photo.path)?;
            temp.clone_from(&item.photo.path);
            entries.push(entry);
        }
        self.append_registry(entries, &_writer)?;
        Ok(items
            .into_iter()
            .map(|mut item| {
                item.rollback.0 = None;
                item.photo
            })
            .collect())
    }

    /// Imports the sources one after another, in order. One that cannot be
    /// imported yields its error and the rest still follow.
    pub fn import_photos<'a>(
        &'a self,
        sources: &'a [PathBuf],
    ) -> impl Iterator<Item = (&'a Path, io::Result<SavedPhoto>)> + 'a {
        sources
            .iter()
            .map(|source| (source.as_path(), self.import_photo(source)))
    }

    /// 日期内读取登记时间和 PDF 原名。跨日期按来源浏览只取 PDF，避免遍历磁盘。
    #[cfg(windows)]
    pub(crate) fn album_metadata(
        &self,
        root: &Path,
        day: Option<&Path>,
    ) -> BTreeMap<PathBuf, (Timestamp, Option<String>)> {
        let state = self.state.lock().expect("store lock poisoned");
        let rows = match day {
            Some(day) => state.index.folders.get(&root.join(day)),
            None => state.index.pdfs.get(root),
        };
        rows.into_iter()
            .flatten()
            .filter_map(|&row| {
                let photo = &state.registry.photos[row];
                if photo.inferred
                    || photo.photo_root != root
                    || match day {
                        Some(day) => photo.relative_path.parent() != Some(day),
                        None => photo.pdf.is_none(),
                    }
                {
                    return None;
                }
                Some((
                    photo.relative_path.clone(),
                    (
                        photo.created.timestamp(),
                        photo.pdf.as_ref().map(|pdf| pdf.name.clone()),
                    ),
                ))
            })
            .collect()
    }

    pub fn list_photos(&self) -> Vec<SavedPhoto> {
        let registry = self
            .state
            .lock()
            .expect("store lock poisoned")
            .registry
            .clone();
        let mut photos: Vec<_> = registry
            .photos
            .iter()
            .filter_map(|entry| {
                let path = entry.photo_root.join(&entry.relative_path);
                fs::metadata(&path)
                    .ok()
                    .filter(|m| m.is_file())
                    .map(|_| SavedPhoto {
                        id: entry.id,
                        path,
                        width: entry.width,
                        height: entry.height,
                        created: entry.created.clone(),
                        duration_ms: entry.duration_ms,
                        pdf: entry.pdf.clone(),
                    })
            })
            .collect();
        photos.sort_by_key(|p| p.created.timestamp());
        photos
    }

    /// Shell 可能只完成了部分删除。目录仍可访问时，才把消失的文件计入结果。
    #[cfg(any(windows, test))]
    pub(crate) fn confirmed_removals(files: Vec<PathBuf>) -> HashSet<PathBuf> {
        let mut folders = BTreeMap::new();
        files
            .into_iter()
            .filter(|path| {
                let Some(parent) = path.parent() else {
                    return false;
                };
                matches!(path.try_exists(), Ok(false))
                    && *folders
                        .entry(parent.to_owned())
                        .or_insert_with(|| parent.is_dir())
            })
            .collect()
    }

    /// 只查询内存中的登记。异步处理之前固定旧编号，避免同名新文件继承原来的保留期。
    #[cfg(any(windows, test))]
    pub(crate) fn removed_photo_ids(&self, removed: &HashSet<PathBuf>) -> HashSet<u64> {
        let state = self.state.lock().expect("store lock poisoned");
        removed
            .iter()
            .filter_map(|path| state.index.paths.get(path))
            .flatten()
            .map(|&row| state.registry.photos[row].id)
            .collect()
    }

    /// 已确认删除的文件只清登记。即使同名文件再次出现，也绝不操作磁盘上的副本。
    #[cfg(any(windows, test))]
    pub(crate) fn forget_removed_photos(&self, removed: &HashSet<u64>) -> io::Result<usize> {
        if removed.is_empty() {
            return Ok(0);
        }
        let _writer = self.writers.registry.lock().map_err(lock_error)?;
        let mut registry = self
            .state
            .lock()
            .map_err(lock_error)?
            .registry
            .as_ref()
            .clone();
        let before = registry.photos.len();
        registry.photos.retain(|entry| !removed.contains(&entry.id));
        let forgotten = before - registry.photos.len();
        if forgotten != 0 {
            registry.detached.retain(|id| !removed.contains(id));
            self.publish_registry(registry, true)?;
        }
        Ok(forgotten)
    }

    /// 删除登记中的指定照片，拒绝删除指向照片目录之外的文件。
    pub fn delete_photo(&self, id: u64) -> io::Result<bool> {
        let _writer = self.writers.registry.lock().map_err(lock_error)?;
        let mut registry = self
            .state
            .lock()
            .map_err(lock_error)?
            .registry
            .as_ref()
            .clone();
        let Some(index) = registry.photos.iter().position(|entry| entry.id == id) else {
            return Ok(false);
        };
        if let Ok(at) = registry.detached.binary_search(&id) {
            registry.detached.remove(at);
            registry.photos.remove(index);
            self.publish_registry(registry, false)?;
            return Ok(true);
        }
        let entry = &registry.photos[index];
        match validated_managed_path(&entry.photo_root, &entry.relative_path)? {
            Managed::File(path) => fs::remove_file(path)?,
            Managed::Gone => {}
            Managed::Outside => return Err(outside_error()),
            Managed::Unavailable => return Err(unavailable_error()),
        }
        registry.photos.remove(index);
        if let Err(error) = self.publish_registry(registry, true) {
            crate::diagnostic!("照片已删除，登记表将在下次维护时重写：{error}");
        }
        Ok(true)
    }

    pub fn load_pixels(path: &Path) -> io::Result<Pixels> {
        let image = decode_image(path)?;
        Ok(image_to_pixels(image))
    }

    /// Decodes a bounded image and scales it to fit the requested thumbnail.
    pub fn load_thumbnail(path: &Path, max_width: u32, max_height: u32) -> io::Result<Pixels> {
        if max_width == 0 || max_height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty thumbnail bounds",
            ));
        }
        let format = image::ImageReader::open(path)
            .map_err(image_error)?
            .with_guessed_format()
            .map_err(image_error)?
            .format();
        let thumbnail = match format {
            Some(ImageFormat::Jpeg) => decode_jpeg_thumbnail(path, max_width, max_height)?,
            Some(ImageFormat::Png) => decode_png_thumbnail(path, max_width, max_height)?,
            Some(ImageFormat::Bmp) => decode_bmp_thumbnail(path, max_width, max_height)?,
            _ => None,
        };
        if let Some(thumbnail) = thumbnail {
            return Ok(thumbnail);
        }
        let image = decode_image(path)?.thumbnail(max_width, max_height);
        Ok(image_to_pixels(image))
    }

    /// `pixels` scaled to fit the requested thumbnail, like
    /// [`Self::load_thumbnail`] for a picture that is not a file: a video's
    /// poster frame.
    pub fn thumbnail_of(pixels: &Pixels, max_width: u32, max_height: u32) -> io::Result<Pixels> {
        if max_width == 0 || max_height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty thumbnail bounds",
            ));
        }
        let image =
            DynamicImage::ImageRgba8(bgra_to_rgba(pixels)?).thumbnail(max_width, max_height);
        Ok(image_to_pixels(image))
    }

    pub fn save_recovery<T: Serialize>(&self, payload: &T) -> io::Result<()> {
        let _writer = self.writers.recovery.lock().map_err(lock_error)?;
        let record = Recovery {
            activity: ZonedDateTime::now(),
            payload,
        };
        // 超出读取上限时保留上一次可恢复的快照。
        write_json_limited(
            &self.root.join("recovery.json"),
            &record,
            MAX_RECOVERY_BYTES,
        )?;
        self.write_marker(true)?;
        self.state.lock().map_err(lock_error)?.recovery_available = true;
        Ok(())
    }

    /// Recovery is offered only after an unclean prior process and on the same
    /// local calendar day as its latest activity.
    pub fn load_recovery<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        Ok(self.load_recovery_record()?.map(|record| record.payload))
    }

    /// Loads recovery contents and the local time of their latest activity.
    pub fn load_recovery_record<T: DeserializeOwned>(&self) -> io::Result<Option<Recovery<T>>> {
        let _writer = self.writers.recovery.lock().map_err(lock_error)?;
        if !self.state.lock().map_err(lock_error)?.recovery_available {
            return Ok(None);
        }
        let Some(record) =
            read_json_limited::<Recovery<T>>(&self.root.join("recovery.json"), MAX_RECOVERY_BYTES)?
        else {
            return Ok(None);
        };
        if record.activity.date() != ZonedDateTime::now().date() {
            let _ = fs::remove_file(self.root.join("recovery.json"));
            return Ok(None);
        }
        Ok(Some(record))
    }

    /// 清除恢复快照，并独立处理到期照片。
    pub fn finish_session(&self) -> io::Result<()> {
        let recovery = self.finish_recovery();
        let cleanup = self.maintain_registry();
        recovery.and(cleanup)
    }

    pub(crate) fn finish_recovery(&self) -> io::Result<()> {
        let _writer = self.writers.recovery.lock().map_err(lock_error)?;
        self.state.lock().map_err(lock_error)?.recovery_available = false;
        let marker = self.write_marker(false);
        let remove = remove_if_present(&self.root.join("recovery.json"));
        marker.and(remove)
    }

    pub(crate) fn maintain_registry(&self) -> io::Result<()> {
        let _writer = self.writers.registry.lock().map_err(lock_error)?;
        let today = ZonedDateTime::now().date();
        let today_key = today.to_string();
        let (mut registry, settings, needs_save) = {
            let state = self.state.lock().map_err(lock_error)?;
            // 当天已经成功维护，且没有待恢复目录或重试写入，直接复用当前登记。
            if !state.registry_needs_save
                && state.registry.rebuild_pending.is_empty()
                && state.registry.last_cleanup_day.as_deref() == Some(today_key.as_str())
                && state.registry.last_observed_day.as_deref() == Some(today_key.as_str())
            {
                return Ok(());
            }
            (
                state.registry.as_ref().clone(),
                state.settings.clone(),
                state.registry_needs_save,
            )
        };
        let retention_days = settings.retention_days;
        let rebuilt = rebuild_pending(&mut registry);
        if !observe_cleanup_date(&mut registry, today) {
            return self.publish_registry(registry, false);
        }
        if registry.last_cleanup_day.as_deref() == Some(today_key.as_str()) {
            if rebuilt || needs_save {
                self.publish_registry(registry, false)?;
            }
            return Ok(());
        }
        let previous_day = registry.last_cleanup_day.clone();
        let photo_roots: HashSet<_> = registry
            .photos
            .iter()
            .filter(|photo| registry.detached.binary_search(&photo.id).is_err())
            .map(|photo| photo.photo_root.as_path())
            .chain(registry.rebuild_pending.iter().map(PathBuf::as_path))
            .chain([settings.photo_dir.as_path()])
            .collect();
        for root in photo_roots {
            clean_photo_temps(root);
        }
        let cleanup = cleanup_expired(&mut registry, retention_days, today);
        if cleanup.is_ok() {
            registry.last_cleanup_day = Some(today_key);
        }
        let persisted = persist_registry(&self.root, &registry);
        if persisted.is_err() {
            registry.last_cleanup_day = previous_day;
        }
        // 删除已经发生，即使登记表暂时写不进磁盘，列表也应反映结果。
        let index = AlbumIndex::build(&registry.photos);
        let mut state = self.state.lock().map_err(lock_error)?;
        state.index = index;
        state.registry = Arc::new(registry);
        state.registry_needs_save = persisted.is_err();
        cleanup.and(persisted)
    }

    fn write_marker(&self, unclean: bool) -> io::Result<()> {
        write_json_atomic(&self.root.join("session.json"), &SessionMarker { unclean })
    }

    fn new_photo_path(
        &self,
        extension: &str,
        pages: u32,
    ) -> io::Result<(u64, PathBuf, PathBuf, ZonedDateTime)> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_ID: AtomicU64 = AtomicU64::new(0);
        let settings = self.settings();
        let created = ZonedDateTime::now();
        let dir = settings.photo_dir.join(created.date().to_string());
        fs::create_dir_all(&dir)?;
        for _ in 0..16 {
            // 同一批尚未改名的文件无法通过 exists 相互识别。低精度时钟下也要分配不同 ID。
            let candidate = unique_id();
            let next = |last: u64| candidate.max(last + 1);
            // 一次保留连续的页面编号，批注、对比和缓存都以页为单位。
            let id = next(
                LAST_ID.update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                    next(last) + u64::from(pages.saturating_sub(1))
                }),
            );
            let path = dir.join(format!("{id}.{extension}"));
            if !path.exists() {
                return Ok((id, settings.photo_dir, path, created));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique photo name",
        ))
    }

    fn register(&self, photo_root: &Path, photo: &SavedPhoto) -> io::Result<()> {
        let entry = ManagedPhoto::from_saved(photo_root, photo)?;
        let _writer = self.writers.registry.lock().map_err(lock_error)?;
        if let Err(err) = self.append_registry(vec![entry], &_writer) {
            let _ = fs::remove_file(&photo.path);
            return Err(err);
        }
        Ok(())
    }

    /// 写锁保证快照和新增项之间没有其他写者。序列化、刷盘期间 UI 仍可读取旧表。
    fn append_registry(
        &self,
        entries: Vec<ManagedPhoto>,
        _writer: &std::sync::MutexGuard<'_, ()>,
    ) -> io::Result<()> {
        struct Combined<'a>(&'a [ManagedPhoto], &'a [ManagedPhoto]);
        impl Serialize for Combined<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_seq(self.0.iter().chain(self.1))
            }
        }
        {
            let old = self.state.lock().map_err(lock_error)?.registry.clone();
            let combined = Registry {
                photos: Combined(&old.photos, &entries),
                portable_home: old.portable_home.clone(),
                detached: old.detached.clone(),
                last_cleanup_day: old.last_cleanup_day.clone(),
                rebuild_pending: old.rebuild_pending.clone(),
                last_observed_day: old.last_observed_day.clone(),
            };
            write_json_atomic(&self.root.join("managed-photos.json"), &combined)?;
        }
        // 大多数时候只剩 Store 本身持有引用，可以直接追加，不复制历史记录。
        let mut state = self.state.lock().map_err(lock_error)?;
        let start = state.registry.photos.len();
        state.index.extend(start, &entries);
        Arc::make_mut(&mut state.registry).photos.extend(entries);
        state.registry_needs_save = false;
        Ok(())
    }

    fn publish_registry(&self, registry: Registry, files_already_changed: bool) -> io::Result<()> {
        let persisted = persist_registry(&self.root, &registry);
        if persisted.is_ok() || files_already_changed {
            let index = AlbumIndex::build(&registry.photos);
            let mut state = self.state.lock().map_err(lock_error)?;
            state.index = index;
            state.registry = Arc::new(registry);
            state.registry_needs_save = persisted.is_err();
        }
        persisted
    }
}

fn default_photo_dir() -> PathBuf {
    let d_root = PathBuf::from(r"D:\");
    if d_root.is_dir() && fixed_d_drive_available() {
        return d_root.join("展台照片");
    }
    user_pictures_dir().join("展台照片")
}

fn validate_settings(settings: &Settings) -> io::Result<()> {
    if !settings.photo_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "photo directory must be an absolute path",
        ));
    }
    if settings
        .resolution
        .into_iter()
        .chain(
            settings
                .video_profiles
                .values()
                .filter_map(|p| p.resolution),
        )
        .any(|(width, height)| width == 0 || height == 0 || width > 16_384 || height > 16_384)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "resolution is outside the supported bounds",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn fixed_d_drive_available() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let drive: Vec<u16> = Path::new(r"D:\")
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    unsafe { GetDriveTypeW(drive.as_ptr()) == 3 }
}

#[cfg(not(windows))]
fn fixed_d_drive_available() -> bool {
    false
}

fn user_pictures_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Pictures")
}

/// 以可执行文件的位置为准，避免从快捷方式、白板或命令行启动时误用工作目录。
#[cfg(any(windows, test))]
fn installed_at(exe: &Path, location: &Path) -> bool {
    let Some(parent) = exe.parent() else {
        return false;
    };
    if location.as_os_str().is_empty() || !location.is_absolute() {
        return false;
    }
    parent == location
        || matches!((parent.canonicalize(),location.canonicalize()),(Ok(a),Ok(b)) if a==b)
}

#[cfg(windows)]
fn installed(exe: &Path) -> bool {
    use windows_sys::Win32::System::Registry::*;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let key = wide(
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{4E63AD2D-6F1C-48C0-A0A7-3E5BE70723E0}_is1",
    );
    let name = wide("InstallLocation");
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut data = vec![0u16; 32768];
        let mut size = (data.len() * 2) as u32;
        // 安全性：键和值以零结尾，容量按字节传递，只读 Inno Setup 写入的安装目录。
        let result = unsafe {
            RegGetValueW(
                hive,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if result == 0
            && let Some(end) = data.iter().position(|v| *v == 0)
            && let Ok(path) = String::from_utf16(&data[..end])
            && installed_at(exe, Path::new(&path))
        {
            return true;
        }
    }
    false
}

pub(crate) fn portable_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        static ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        ROOT.get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            if cfg!(test) || installed(&exe) {
                return None;
            }
            Some(exe.parent()?.join("Data"))
        })
        .clone()
    }
    #[cfg(not(windows))]
    None
}

fn config_dir() -> io::Result<PathBuf> {
    if let Some(root) = portable_root() {
        writable_config(&root)?;
        return Ok(root);
    }
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(path).join("easicam"));
    } else if let Some(profile) = std::env::var_os("USERPROFILE") {
        candidates.push(PathBuf::from(profile).join("AppData/Roaming/easicam"));
    }
    if let Some(path) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(path).join("easicam"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.join("easicam-data"));
    }
    select_config_dir(&candidates)
}

/// 首次回退后继续使用当前权威目录，直到它也无法写入。
fn select_config_dir(candidates: &[PathBuf]) -> io::Result<PathBuf> {
    let authority = candidates
        .iter()
        .filter_map(
            |root| match read_json::<ConfigAuthority>(&root.join(CONFIG_AUTHORITY)) {
                Ok(Some(authority)) => Some((root, authority)),
                Ok(None) => None,
                Err(error) => {
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
                    ) {
                        crate::diagnostic!("无法读取配置目录标记 {}：{error}", root.display());
                    }
                    None
                }
            },
        )
        .max_by_key(|(_, authority)| authority.generation);
    let mut failures = Vec::new();
    let sources = if let Some((root, authority)) = authority.as_ref() {
        let data = authority.data_dir(root);
        // 权威数据目录应已存在，缺失时不探测创建空目录。
        if data.is_dir() {
            match writable_config(&data) {
                Ok(()) => return Ok(data),
                Err(error) => failures.push(format!("{}：{error}", data.display())),
            }
        }
        vec![data]
    } else {
        legacy_config_dirs(candidates)?
    };

    let generation = authority.as_ref().map_or_else(unique_id, |(_, old)| {
        unique_id().max(old.generation.saturating_add(1))
    });
    for root in candidates {
        if let Err(error) = writable_directory(root) {
            failures.push(format!("{}：{error}", root.display()));
            continue;
        }
        let migrated = match sources.as_slice() {
            [] => false,
            [source] => source != root,
            _ => true,
        };
        if !migrated && let Err(error) = writable_config_files(root) {
            failures.push(format!("{}：{error}", root.display()));
            continue;
        }
        let active = ConfigAuthority {
            generation,
            migrated,
        };
        let data = active.data_dir(root);
        let result = if migrated {
            migrate_config(&sources, &data, root, &active)
        } else {
            write_json_atomic(&root.join(CONFIG_AUTHORITY), &active)
        };
        match result {
            Ok(()) => return Ok(data),
            Err(error) => failures.push(format!("{}：{error}", root.display())),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("无法启用配置目录（{}）", failures.join("；")),
    ))
}

fn writable_directory(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let probe = root.join(format!(".write-check-{}.tmp", unique_id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    fs::remove_file(probe)
}

fn writable_config(root: &Path) -> io::Result<()> {
    writable_directory(root)?;
    writable_config_files(root)
}

fn writable_config_files(root: &Path) -> io::Result<()> {
    for name in CONFIG_FILES {
        let path = root.join(name);
        match OpenOptions::new().write(true).open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("检查 {} 的写权限：{error}", path.display()),
                ));
            }
        }
    }
    Ok(())
}

fn legacy_config_dirs(candidates: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut sources = Vec::new();
    for root in candidates {
        for name in CONFIG_FILES {
            if config_modified(&root.join(name))?.is_some() {
                sources.push(root.clone());
                break;
            }
        }
    }
    Ok(sources)
}

fn config_modified(path: &Path) -> io::Result<Option<SystemTime>> {
    match fs::metadata(path) {
        Ok(meta) => meta.modified().map(Some),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn newest_config_root<'a>(sources: &'a [PathBuf], names: &[&str]) -> io::Result<Option<&'a Path>> {
    let mut newest = None;
    for root in sources {
        for name in names {
            if let Some(modified) = config_modified(&root.join(name))?
                && newest.is_none_or(|(time, _)| modified > time)
            {
                newest = Some((modified, root.as_path()));
            }
        }
    }
    Ok(newest.map(|(_, root)| root))
}

fn migrate_config(
    sources: &[PathBuf],
    data: &Path,
    root: &Path,
    active: &ConfigAuthority,
) -> io::Result<()> {
    if let [source] = sources
        && !source.is_dir()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("当前配置目录不可读取：{}", source.display()),
        ));
    }
    // 先在独立子目录准备完整数据，最后原子发布标记。中断或写入失败时继续识别旧目录。
    fs::create_dir(data)?;
    let result = (|| {
        // 旧版若已分裂，设置和登记分别取最新副本。恢复快照须与同目录的会话标记一起取用。
        for names in [
            &["settings.json"][..],
            &["managed-photos.json"],
            &["session.json", "recovery.json"],
            &["gpu-upload.json"],
        ] {
            if let Some(source) = newest_config_root(sources, names)? {
                for name in names {
                    let input = source.join(name);
                    let mut input = match File::open(&input) {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    };
                    let mut output = File::create(data.join(name))?;
                    io::copy(&mut input, &mut output)?;
                    output.sync_all()?;
                }
            }
        }
        if sources.len() > 1
            && let Some(primary) = newest_config_root(sources, &["managed-photos.json"])?
            && let Ok(Some(mut registry)) = read_json::<Registry>(&data.join("managed-photos.json"))
        {
            merge_legacy_photos(sources, primary, &mut registry)?;
            persist_registry(data, &registry)?;
        }
        write_json_atomic(&root.join(CONFIG_AUTHORITY), active)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(data);
    }
    result
}

fn merge_legacy_photos(
    sources: &[PathBuf],
    primary: &Path,
    registry: &mut Registry,
) -> io::Result<()> {
    let mut ids: HashSet<_> = registry.photos.iter().map(|photo| photo.id).collect();
    let mut paths: HashSet<_> = registry
        .photos
        .iter()
        .map(|photo| photo.photo_root.join(&photo.relative_path))
        .collect();
    for source in sources.iter().filter(|source| source.as_path() != primary) {
        let old = match read_json::<Registry>(&source.join("managed-photos.json")) {
            Ok(Some(old)) => old,
            Ok(None) => continue,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(error),
        };
        // 只补回仍能确认在盘的照片。旧登记中的已删除项和离线项不从副本恢复。
        for photo in old.photos {
            if !ids.contains(&photo.id)
                && matches!(
                    validated_managed_path(&photo.photo_root, &photo.relative_path),
                    Ok(Managed::File(_))
                )
                && paths.insert(photo.photo_root.join(&photo.relative_path))
            {
                ids.insert(photo.id);
                registry.photos.push(photo);
            }
        }
    }
    Ok(())
}

fn startup_settings(root: &Path) -> io::Result<Settings> {
    startup_at(root, portable_root().as_deref() == Some(root))
}

fn startup_at(root: &Path, portable: bool) -> io::Result<Settings> {
    if let Some(mut settings) = read_state_json::<Settings>(&root.join("settings.json"))? {
        if portable && settings.photo_dir == Path::new("photos") {
            settings.photo_dir = root.join("photos");
        }
        return Ok(settings);
    }
    let mut settings = Settings::default();
    // A fixed D: drive is not necessarily writable by a normal user.
    // Only choose a default photo location after checking actual write access.
    let candidates = if cfg!(test) || (portable && root.join("photos").is_dir()) {
        // Tests start from damaged settings too; they must not create
        // folders in the real photo locations.
        vec![root.join("photos")]
    } else {
        vec![
            settings.photo_dir.clone(),
            user_pictures_dir().join("展台照片"),
            root.join("photos"),
        ]
    };
    for path in candidates {
        if writable_directory(&path).is_ok() {
            settings.photo_dir = path;
            break;
        }
    }
    Ok(settings)
}

fn valid_pixel_count(pixels: &Pixels) -> io::Result<usize> {
    let count = (pixels.width as usize)
        .checked_mul(pixels.height as usize)
        .filter(|&count| {
            pixels.width != 0
                && pixels.height != 0
                && count as u64 <= MAX_IMAGE_PIXELS
                && count.checked_mul(4) == Some(pixels.data.len())
        })
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid BGRA frame dimensions")
        })?;
    Ok(count)
}

fn bgra_to_rgba(pixels: &Pixels) -> io::Result<RgbaImage> {
    let count = valid_pixel_count(pixels)?;
    let mut rgba = Vec::with_capacity(count * 4);
    for pixel in pixels.data.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    RgbaImage::from_raw(pixels.width, pixels.height, rgba)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid RGBA frame"))
}

/// 拍照时只做一次方向变换。普通方向沿用原帧作为预览，单独编码 JPEG 时只分配 RGB。
fn prepare_photo(
    mut pixels: Pixels,
    quarter_turns: u8,
    mirror: bool,
    retain_preview: bool,
) -> io::Result<(image::RgbImage, Option<Pixels>)> {
    let count = valid_pixel_count(&pixels)?;
    let turns = quarter_turns % 4;
    let transpose = !turns.is_multiple_of(2);
    let (width, height) = if transpose {
        (pixels.height, pixels.width)
    } else {
        (pixels.width, pixels.height)
    };
    let to_rgb = |[b, g, r, _]: [u8; 4]| [r, g, b];
    if !transpose {
        // 旋转 180° 等价于将全部像素倒序，水平镜像只反转每行。两种操作均可原地完成。
        let source = pixels.data.as_chunks_mut::<4>().0;
        if turns == 2 {
            source.reverse();
        }
        if mirror {
            for row in source.chunks_exact_mut(width as usize) {
                row.reverse();
            }
        }
    } else if retain_preview {
        let mut data = vec![0; count * 4];
        quarter_turn(&pixels, turns, mirror, data.as_chunks_mut::<4>().0, |x| x);
        pixels = Pixels {
            data,
            width,
            height,
        };
    }
    let mut rgb = vec![0; count * 3];
    let target = rgb.as_chunks_mut::<3>().0;
    // 保留预览时直接读取已定向的像素。
    if !transpose || retain_preview {
        for (out, &pixel) in target.iter_mut().zip(pixels.data.as_chunks::<4>().0) {
            *out = to_rgb(pixel);
        }
    } else {
        quarter_turn(&pixels, turns, mirror, target, to_rgb);
    }
    let image = image::RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid RGB frame"))?;
    Ok((image, retain_preview.then_some(pixels)))
}

/// 旋转 90° 或 270°。分批读取相邻行，让每次写入的目标像素连续。
fn quarter_turn<T>(
    pixels: &Pixels,
    turns: u8,
    mirror: bool,
    target: &mut [T],
    convert: impl Fn([u8; 4]) -> T,
) {
    let w = pixels.width as usize;
    let h = pixels.height as usize;
    let source = pixels.data.as_chunks::<4>().0;
    debug_assert!(matches!(turns, 1 | 3));
    // 镜像发生在旋转之前，因此改变的是输出行顺序。
    let reverse_rows = (turns == 3) != mirror;
    const BLOCK: usize = 16;
    for y0 in (0..h).step_by(BLOCK) {
        let y1 = (y0 + BLOCK).min(h);
        for x in 0..w {
            let out_y = if reverse_rows { w - 1 - x } else { x };
            for y in y0..y1 {
                let pos = out_y * h + if turns == 1 { h - 1 - y } else { y };
                target[pos] = convert(source[y * w + x]);
            }
        }
    }
}

fn image_to_pixels(image: DynamicImage) -> Pixels {
    let rgba = image.into_rgba8();
    let (width, height) = rgba.dimensions();
    let mut data = rgba.into_raw();
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Pixels {
        data,
        width,
        height,
    }
}
fn decode_image(path: &Path) -> io::Result<DynamicImage> {
    decode_image_as(path).map(|(image, _)| image)
}

/// Decode by what the file holds, not by its name, and say what that was.
fn decode_image_as(path: &Path) -> io::Result<(DynamicImage, ImageFormat)> {
    let open = || {
        image::ImageReader::open(path)
            .map_err(image_error)?
            .with_guessed_format()
            .map_err(image_error)
    };
    let reader = open()?;
    let format = reader
        .format()
        .ok_or_else(|| image_error("unsupported image format"))?;
    let (width, height) = reader.into_dimensions().map_err(image_error)?;
    validate_image_dimensions(width, height)?;
    let image = open()?.decode().map_err(image_error)?;
    Ok((image, format))
}

fn decode_jpeg_thumbnail(
    path: &Path,
    max_width: u32,
    max_height: u32,
) -> io::Result<Option<Pixels>> {
    let mut decoder = jpeg_decoder::Decoder::new(BufReader::new(File::open(path)?));
    if decoder.read_info().is_err() {
        return Ok(None);
    }
    let Some(info) = decoder.info() else {
        return Ok(None);
    };
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    validate_image_dimensions(width, height)?;
    let (thumbnail_width, thumbnail_height) =
        thumbnail_dimensions(width, height, max_width, max_height);
    if thumbnail_width > width || thumbnail_height > height {
        return Ok(None);
    }

    let scaled_size = decoder.scale(
        max_width.min(width).min(u16::MAX as u32) as u16,
        max_height.min(height).min(u16::MAX as u32) as u16,
    );
    let Ok((scaled_width, scaled_height)) = scaled_size else {
        return Ok(None);
    };
    let Some(info) = decoder.info() else {
        return Ok(None);
    };
    if matches!(
        info.pixel_format,
        jpeg_decoder::PixelFormat::L16 | jpeg_decoder::PixelFormat::CMYK32
    ) {
        return Ok(None);
    }
    let Ok(decoded) = decoder.decode() else {
        return Ok(None);
    };
    let scaled_width = u32::from(scaled_width);
    let scaled_height = u32::from(scaled_height);
    let image = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            let Some(image) = RgbImage::from_raw(scaled_width, scaled_height, decoded) else {
                return Ok(None);
            };
            DynamicImage::ImageRgb8(image)
        }
        jpeg_decoder::PixelFormat::L8 => {
            let Some(image) = GrayImage::from_raw(scaled_width, scaled_height, decoded) else {
                return Ok(None);
            };
            DynamicImage::ImageLuma8(image)
        }
        jpeg_decoder::PixelFormat::L16 | jpeg_decoder::PixelFormat::CMYK32 => return Ok(None),
    };
    Ok(Some(image_to_pixels(
        image.thumbnail(max_width, max_height),
    )))
}

fn decode_png_thumbnail(
    path: &Path,
    max_width: u32,
    max_height: u32,
) -> io::Result<Option<Pixels>> {
    let file = File::open(path)?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND);
    decoder.set_ignore_text_chunk(true);
    let Ok(mut reader) = decoder.read_info() else {
        return Ok(None);
    };
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    validate_image_dimensions(width, height)?;
    if info.interlaced {
        return Ok(None);
    }
    let (thumbnail_width, thumbnail_height) =
        thumbnail_dimensions(width, height, max_width, max_height);
    if thumbnail_width > width || thumbnail_height > height {
        return Ok(None);
    }
    let (color_type, bit_depth) = reader.output_color_type();
    let channels = match (color_type, bit_depth) {
        (png::ColorType::Grayscale, png::BitDepth::Eight) => 1,
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => 2,
        (png::ColorType::Rgb, png::BitDepth::Eight) => 3,
        (png::ColorType::Rgba, png::BitDepth::Eight) => 4,
        _ => return Ok(None),
    };

    let x_ranges = thumbnail_ranges(width, thumbnail_width);
    let y_ranges = thumbnail_ranges(height, thumbnail_height);
    let mut data = Vec::with_capacity(thumbnail_width as usize * thumbnail_height as usize * 4);
    let mut sums = vec![[0_u64; 4]; thumbnail_width as usize];
    for (start, end) in y_ranges {
        for _ in start..end {
            let Ok(Some(row)) = reader.next_row() else {
                return Ok(None);
            };
            let row = row.data();
            if row.len() != width as usize * channels {
                return Ok(None);
            }
            for (x, &(left, right)) in x_ranges.iter().enumerate() {
                for pixel in
                    row[left as usize * channels..right as usize * channels].chunks_exact(channels)
                {
                    let rgba = match channels {
                        1 => [pixel[0], pixel[0], pixel[0], 255],
                        2 => [pixel[0], pixel[0], pixel[0], pixel[1]],
                        3 => [pixel[0], pixel[1], pixel[2], 255],
                        4 => [pixel[0], pixel[1], pixel[2], pixel[3]],
                        _ => unreachable!(),
                    };
                    for (sum, channel) in sums[x].iter_mut().zip(rgba) {
                        *sum += u64::from(channel);
                    }
                }
            }
        }
        let rows = end - start;
        for (sum, &(left, right)) in sums.iter().zip(&x_ranges) {
            let count = u64::from(right - left) * u64::from(rows);
            let average = (*sum).map(|value| ((value + count / 2) / count) as u8);
            data.extend_from_slice(&[average[2], average[1], average[0], average[3]]);
        }
        sums.fill([0; 4]);
    }
    Ok(Some(Pixels {
        data,
        width: thumbnail_width,
        height: thumbnail_height,
    }))
}

fn decode_bmp_thumbnail(
    path: &Path,
    max_width: u32,
    max_height: u32,
) -> io::Result<Option<Pixels>> {
    const FILE_HEADER_SIZE: u64 = 14;
    const INFO_HEADER_SIZE: usize = 40;
    const READ_PIXELS: usize = 64 * 1024 / 3;

    let mut file = File::open(path)?;
    let file_length = file.metadata()?.len();
    let mut file_header = [0; FILE_HEADER_SIZE as usize];
    if file.read_exact(&mut file_header).is_err() || &file_header[..2] != b"BM" {
        return Ok(None);
    }
    let pixel_offset = u64::from(u32::from_le_bytes(file_header[10..14].try_into().unwrap()));
    let mut dib_header = [0; INFO_HEADER_SIZE];
    if file.read_exact(&mut dib_header).is_err() {
        return Ok(None);
    }
    let dib_size = u64::from(u32::from_le_bytes(dib_header[0..4].try_into().unwrap()));
    if dib_size < INFO_HEADER_SIZE as u64
        || pixel_offset < FILE_HEADER_SIZE.saturating_add(dib_size)
    {
        return Ok(None);
    }

    let signed_width = i32::from_le_bytes(dib_header[4..8].try_into().unwrap());
    let signed_height = i32::from_le_bytes(dib_header[8..12].try_into().unwrap());
    let planes = u16::from_le_bytes(dib_header[12..14].try_into().unwrap());
    let bits_per_pixel = u16::from_le_bytes(dib_header[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib_header[16..20].try_into().unwrap());
    if signed_width <= 0
        || signed_height == 0
        || planes != 1
        || bits_per_pixel != 24
        || compression != 0
    {
        return Ok(None);
    }
    let Some(height) = signed_height.checked_abs().map(|height| height as u32) else {
        return Ok(None);
    };
    let width = signed_width as u32;
    validate_image_dimensions(width, height)?;
    let (thumbnail_width, thumbnail_height) =
        thumbnail_dimensions(width, height, max_width, max_height);
    if thumbnail_width > width || thumbnail_height > height {
        return Ok(None);
    }

    let row_bytes = u64::from(width) * 3;
    let row_stride = row_bytes.checked_add(3).map(|bytes| bytes & !3).unwrap();
    let Some(pixel_end) = row_stride
        .checked_mul(u64::from(height))
        .and_then(|bytes| pixel_offset.checked_add(bytes))
    else {
        return Ok(None);
    };
    if pixel_end > file_length {
        return Ok(None);
    }

    let x_ranges = thumbnail_ranges(width, thumbnail_width);
    let y_ranges = thumbnail_ranges(height, thumbnail_height);
    let pixel_count = (thumbnail_width as usize)
        .checked_mul(thumbnail_height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "thumbnail is too large"))?;
    let mut data = Vec::with_capacity(pixel_count);
    let mut read_buffer = vec![0; READ_PIXELS * 3];
    let mut sums = vec![[0_u64; 4]; thumbnail_width as usize];

    for (start, end) in y_ranges {
        for logical_y in start..end {
            let file_y = if signed_height < 0 {
                logical_y
            } else {
                height - logical_y - 1
            };
            let row_offset = pixel_offset + row_stride * u64::from(file_y);
            file.seek(SeekFrom::Start(row_offset))?;
            let mut source_x = 0_u32;
            let mut thumbnail_x = 0_usize;
            while source_x < width {
                let pixels = (width - source_x).min(READ_PIXELS as u32) as usize;
                let bytes = pixels * 3;
                file.read_exact(&mut read_buffer[..bytes])?;
                for pixel in read_buffer[..bytes].as_chunks::<3>().0 {
                    while source_x >= x_ranges[thumbnail_x].1 {
                        thumbnail_x += 1;
                    }
                    sums[thumbnail_x][0] += u64::from(pixel[0]);
                    sums[thumbnail_x][1] += u64::from(pixel[1]);
                    sums[thumbnail_x][2] += u64::from(pixel[2]);
                    sums[thumbnail_x][3] += 255;
                    source_x += 1;
                }
            }
        }
        let rows = u64::from(end - start);
        for (sum, &(left, right)) in sums.iter().zip(&x_ranges) {
            let count = u64::from(right - left) * rows;
            let average = (*sum).map(|value| ((value + count / 2) / count) as u8);
            data.extend_from_slice(&[average[0], average[1], average[2], average[3]]);
        }
        sums.fill([0; 4]);
    }

    Ok(Some(Pixels {
        data,
        width: thumbnail_width,
        height: thumbnail_height,
    }))
}

fn validate_image_dimensions(width: u32, height: u32) -> io::Result<()> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "image dimensions exceed storage limit",
        ));
    }
    Ok(())
}

fn thumbnail_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let ratio = f64::min(
        f64::from(max_width) / f64::from(width),
        f64::from(max_height) / f64::from(height),
    );
    (
        (f64::from(width) * ratio).round().max(1.0) as u32,
        (f64::from(height) * ratio).round().max(1.0) as u32,
    )
}

fn thumbnail_ranges(source_size: u32, thumbnail_size: u32) -> Vec<(u32, u32)> {
    let ratio = source_size as f32 / thumbnail_size as f32;
    (0..thumbnail_size)
        .map(|index| {
            let start = ((index as f32 * ratio).ceil() as u32).min(source_size - 1);
            let end = (((index + 1) as f32 * ratio).ceil() as u32).clamp(start, source_size);
            (start, end)
        })
        .collect()
}

/// 重建丢失的登记表时，找出符合日期和编号命名规则的候选文件。
fn scan_photos(photo_root: &Path) -> io::Result<Vec<ManagedPhoto>> {
    let mut photos: Vec<ManagedPhoto> = vec![];
    for day in fs::read_dir(photo_root)? {
        let day = day?;
        if !is_plain_dir(&day)? {
            continue;
        }
        let day_name = day.file_name();
        let Some(date) = day_name.to_str().and_then(parse_day) else {
            continue;
        };
        for file in fs::read_dir(day.path())? {
            let file = file?;
            let path = file.path();
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            let ours = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                // `.img` is what imports were saved as before F-09.
                ["jpg", "png", "bmp", "img"]
                    .iter()
                    .any(|x| e.eq_ignore_ascii_case(x))
            });
            let video = is_video_path(&path);
            if !(ours || video || is_pdf_path(&path)) || !file.file_type()?.is_file() {
                continue;
            }
            #[cfg(windows)]
            let document = if is_pdf_path(&path) {
                crate::pdf::inspect(&path).ok()
            } else {
                None
            };
            #[cfg(not(windows))]
            let document: Option<(u32, u32, u32)> = None;
            let dimensions = if let Some((_, w, h)) = document {
                Some((w, h))
            } else if video {
                // Not decoded here: the page size, which is what it shows.
                Some(VIDEO_PAGE)
            } else {
                image::ImageReader::open(&path)
                    .and_then(|r| r.with_guessed_format())
                    .ok()
                    .and_then(|r| r.into_dimensions().ok())
            };
            let Some((width, height)) = dimensions else {
                continue;
            };
            // The file's time if it is of that day (it was written then),
            // else the day itself: a copied file has the time of the copy.
            let Some(created) = file
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| Timestamp::try_from(t).ok())
                .map(|t| t.to_zoned_datetime(TimeZone::system()))
                .filter(|t| t.date() == date)
                .or_else(|| {
                    date.at(12, 0, 0, 0)
                        .to_zoned_datetime(TimeZone::system())
                        .ok()
                        .filter(|t| t.date() == date)
                })
            else {
                continue;
            };
            photos.push(ManagedPhoto {
                id,
                photo_root: photo_root.to_owned(),
                relative_path: Path::new(&day_name).join(file.file_name()),
                created,
                width,
                height,
                // The duration of a video is not recorded in the directory scan.
                duration_ms: None,
                pdf: document.map(|(pages, _, _)| PdfInfo {
                    name: file.file_name().to_string_lossy().into_owned(),
                    pages,
                    fingerprint: 0,
                }),
                inferred: true,
                retention_start: None,
            });
        }
    }
    // 时间戳相同时用编号稳定排序，避免依赖文件系统的遍历顺序。
    photos.sort_by_key(|p| (p.created.timestamp(), p.id));
    Ok(photos)
}

fn rebuild_pending(registry: &mut Registry) -> bool {
    let mut rebuilt = false;
    let mut ids: HashSet<_> = registry.photos.iter().map(|entry| entry.id).collect();
    let mut paths: HashSet<_> = registry
        .photos
        .iter()
        .map(|entry| (entry.photo_root.clone(), entry.relative_path.clone()))
        .collect();
    registry.rebuild_pending.retain(|root| {
        let Ok(entries) = scan_photos(root) else {
            return true;
        };
        for mut entry in entries {
            if !paths.insert((entry.photo_root.clone(), entry.relative_path.clone())) {
                continue;
            }
            while !ids.insert(entry.id) {
                entry.id = unique_id();
            }
            registry.photos.push(entry);
        }
        rebuilt = true;
        false
    });
    rebuilt
}

fn is_plain_dir(entry: &fs::DirEntry) -> io::Result<bool> {
    if !entry.file_type()?.is_dir() {
        return Ok(false);
    }
    Ok(!is_reparse_point(&entry.metadata()?))
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
    }
}

/// 断电会留下写入临时文件。只处理名称匹配且至少一天未改动的普通文件。
fn clean_stale_temps(dir: &Path, matches: impl Fn(&str) -> bool) {
    let now = SystemTime::now();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !entry.file_name().to_str().is_some_and(&matches) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_file()
            && !is_reparse_point(&metadata)
            && metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= STALE_TEMP_AGE)
        {
            let _ = remove_if_present(&path);
        }
    }
}

fn clean_photo_temps(root: &Path) {
    // 用户选中的照片目录可以是链接，日期子目录须留在该目录中。
    for day in fs::read_dir(root).into_iter().flatten().flatten() {
        if day.file_name().to_str().and_then(parse_day).is_some()
            && is_plain_dir(&day).unwrap_or(false)
        {
            clean_stale_temps(&day.path(), photo_temp);
        }
    }
}

fn temp_target(name: &str) -> Option<&str> {
    let (target, nonce) = name
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .rsplit_once('.')?;
    nonce
        .parse::<u64>()
        .ok()
        .filter(|id| id.to_string() == nonce)?;
    Some(target)
}

fn config_temp(name: &str) -> bool {
    temp_target(name).is_some_and(|target| CONFIG_FILES.contains(&target))
        || name
            .strip_prefix(".write-check-")
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(|id| id.parse::<u64>().is_ok_and(|n| n.to_string() == id))
}

fn photo_temp(name: &str) -> bool {
    let Some((id, extension)) = temp_target(name).and_then(|target| target.split_once('.')) else {
        return false;
    };
    id.parse::<u64>().is_ok_and(|n| n.to_string() == id)
        && (["jpg", "png", "bmp", "img", "pdf"].contains(&extension)
            || VIDEO_EXTENSIONS.contains(&extension))
}

/// 日期回拨时暂停清理，保留原来的起算日和最近观测日期。
fn observe_cleanup_date(registry: &mut Registry, today: Date) -> bool {
    let previous_day = registry
        .last_observed_day
        .as_deref()
        .and_then(parse_day)
        .or_else(|| {
            // 旧版登记表没有时钟观测字段。清理日期和真实登记的照片可作为初始观测。
            let cleanup = registry.last_cleanup_day.as_deref().and_then(parse_day);
            cleanup
                .into_iter()
                .chain(
                    registry
                        .photos
                        .iter()
                        .filter(|photo| !photo.inferred)
                        .map(ManagedPhoto::retention_start),
                )
                .max()
        });
    if previous_day.is_some_and(|previous| today < previous) {
        return false;
    }
    registry.last_observed_day = Some(today.to_string());
    true
}

pub(crate) fn parse_day(day: &str) -> Option<Date> {
    Date::strptime("%Y-%m-%d", day).ok()
}

fn cleanup_expired(registry: &mut Registry, retention: Option<u32>, today: Date) -> io::Result<()> {
    let Some(days) = retention else {
        return Ok(());
    };
    // 手动设置的保留期可能超出日历的表示范围。
    let Ok(cutoff) = jiff::Span::new()
        .try_days(days)
        .and_then(|keep| today.checked_sub(keep))
    else {
        return Ok(());
    };
    let mut failures = 0;
    let mut first_error = None;
    registry.photos.retain(|entry| {
        if entry.inferred || entry.retention_start() >= cutoff {
            return true;
        }
        let removed = match validated_managed_path(&entry.photo_root, &entry.relative_path) {
            Ok(Managed::File(path)) => remove_if_present(&path).map(|()| true),
            Ok(Managed::Gone) => Ok(true),
            Ok(Managed::Outside | Managed::Unavailable) => Ok(false),
            Err(error) => Err(error),
        };
        match removed {
            Ok(removed) => !removed,
            Err(error) => {
                failures += 1;
                first_error.get_or_insert_with(|| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "{}：{error}",
                            entry.photo_root.join(&entry.relative_path).display()
                        ),
                    )
                });
                true
            }
        }
    });
    if let Some(error) = first_error {
        return Err(io::Error::new(
            error.kind(),
            format!("清理有 {failures} 个文件失败。{error}"),
        ));
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

// 登记表和恢复记录沿用带偏移的 RFC 3339，避免写入旧版无法识别的时区名称。
mod local_datetime {
    use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(value: &ZonedDateTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(&value.strftime("%Y-%m-%dT%H:%M:%S%.f%:z"))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ZonedDateTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value
            .parse::<Timestamp>()
            .map(|t| t.to_zoned_datetime(TimeZone::system()))
            .map_err(serde::de::Error::custom)
    }
}

/// Where a registered photo's file is, as far as deleting it goes.
#[derive(Debug, PartialEq)]
enum Managed {
    /// The file, inside its photo folder.
    File(PathBuf),
    /// Nothing to delete: the file is gone, or the entry names no file the
    /// store could have written.
    Gone,
    /// The path leads out of the photo folder through a link or junction
    /// below it; it is never deleted.
    Outside,
    /// The photo folder itself is not there, as on a removable drive that
    /// is not plugged in: whether the file still exists cannot be told.
    Unavailable,
}

/// Find the file of a registered photo. A photo folder that is itself
/// reached through a link or junction (or synced by OneDrive, whose files
/// are reparse points) is the user's choice and fine; only a path that
/// resolves outside it is refused.
fn validated_managed_path(root: &Path, relative: &Path) -> io::Result<Managed> {
    let mut parts = relative.components();
    let Some(std::path::Component::Normal(day)) = parts.next() else {
        return Ok(Managed::Gone);
    };
    let Some(std::path::Component::Normal(file)) = parts.next() else {
        return Ok(Managed::Gone);
    };
    if parts.next().is_some() || parse_day(&day.to_string_lossy()).is_none() {
        return Ok(Managed::Gone);
    }
    let path = root.join(day).join(file);
    let found = |result: io::Result<PathBuf>| match result {
        Ok(p) => Ok(Some(p)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let Some(real_root) = found(fs::canonicalize(root))? else {
        return Ok(Managed::Unavailable);
    };
    let Some(real) = found(fs::canonicalize(&path))? else {
        return Ok(Managed::Gone);
    };
    if real.strip_prefix(&real_root).ok() != Some(Path::new(day).join(file).as_path())
        || !fs::metadata(&real)?.is_file()
    {
        return Ok(Managed::Outside);
    }
    Ok(Managed::File(path))
}

fn outside_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "照片经链接指向照片目录之外，未删除",
    )
}

fn unavailable_error() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "照片目录不在，未删除")
}

fn persist_registry(root: &Path, registry: &Registry) -> io::Result<()> {
    write_json_atomic(&root.join("managed-photos.json"), registry)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    read_json_limited(path, MAX_STATE_BYTES)
}

fn read_json_limited<T: DeserializeOwned>(path: &Path, limit: u64) -> io::Result<Option<T>> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("读取 {}：{e}", path.display()),
            ));
        }
    };
    if file.metadata()?.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage JSON exceeds size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// [`read_json`] for a state file the store can start without: one that
/// does not parse (left empty or full of zeros by a power cut, cut short, or
/// given a BOM by an editor) is moved aside, kept for a look, and treated as
/// missing, so the program still starts.
fn read_state_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match read_json(path) {
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            set_aside(path, &e);
            Ok(None)
        }
        other => other,
    }
}

/// Rename a damaged state file to `<name>.damaged-<id>` next to it.
fn set_aside(path: &Path, error: &io::Error) {
    let aside = damaged_path(path);
    let moved = fs::rename(path, &aside);
    if !cfg!(test) {
        crate::diagnostic!(
            "{} unreadable ({error}); {}",
            path.display(),
            match moved {
                Ok(()) => format!("set aside as {}", aside.display()),
                Err(e) => format!("could not set it aside: {e}"),
            }
        );
    }
}

fn damaged_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{name}.damaged-{}", unique_id()))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_json_limited(path, value, MAX_STATE_BYTES)
}

/// Write `value` to a temporary file and replace `path` with it, unless it
/// comes to more than `limit` bytes, which [`read_json_limited`] refuses.
fn write_json_limited<T: Serialize>(path: &Path, value: &T, limit: u64) -> io::Result<()> {
    let temp = temp_path(path);
    let result = (|| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        writer.flush()?;
        if writer.get_ref().metadata()?.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "storage JSON exceeds size limit",
            ));
        }
        // The rename reaches the disk before the data otherwise: a power cut
        // then leaves the state file empty or full of zeros.
        writer.get_ref().sync_all()?;
        drop(writer);
        atomic_replace(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.map_err(|error: io::Error| {
        io::Error::new(error.kind(), format!("写入 {}：{error}", path.display()))
    })
}

fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.{}.tmp", unique_id()))
}

fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    if to.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "photo already exists",
        ));
    }
    fs::rename(from, to)
}

#[cfg(windows)]
fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

fn unique_id() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    now ^ (std::process::id() as u64).rotate_left(21)
}

fn image_error(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("storage state lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn video_preferences_follow_instances_and_migrate_only_once() {
        let a = "usb#vid_1ff7&pid_0f51#A#{a}";
        let b = "usb#vid_1ff7&pid_0f51#B#{b}";
        let mut settings = Settings {
            device_link: Some(a.into()),
            resolution: Some((1280, 720)),
            prefer_high_frame_rate: false,
            ..Settings::default()
        };
        let old = settings.video_for(a);
        assert!(!old.high);
        assert_eq!(settings.video_for(b), VideoPreference::default());
        let pref = VideoPreference {
            resolution: Some((1920, 1080)),
            high: true,
        };
        settings.set_video(b, pref);
        settings.device_link = Some(b.into());
        let stored = serde_json::to_vec(&settings).unwrap();
        let mut restored: Settings = serde_json::from_slice(&stored).unwrap();
        assert_eq!(restored.video_for(&a.to_uppercase()), old);
        assert_eq!(restored.video_for(b), pref);
        restored.set_video(b, VideoPreference::default());
        assert_eq!(restored.video_for(a), old);
        assert_eq!(restored.video_for(b).resolution, None);
    }

    #[test]
    fn focus_calibration_is_opt_in_and_uses_the_device_instance() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.software_focus.enabled);
        let camera = r"\\?\usb#vid_1234&pid_5678#unit1#{old-interface}";
        settings.software_focus.enabled = true;
        settings
            .software_focus
            .positions
            .insert(crate::layout::device_instance(camera), 65);
        let json = serde_json::to_string(&settings).unwrap();
        let reread: Settings = serde_json::from_str(&json).unwrap();
        assert!(reread.software_focus.enabled);
        assert_eq!(
            reread
                .software_focus
                .saved_position(r"\\?\USB#VID_1234&PID_5678#UNIT1#{new-interface}"),
            Some(65)
        );
        assert_eq!(
            reread
                .software_focus
                .saved_position(r"\\?\usb#vid_1234&pid_5678#unit2#{new-interface}"),
            None
        );
    }

    fn temp_store() -> (Store, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("easicam-storage-{unique}"));
        let settings = Settings {
            photo_dir: root.join("photos"),
            ..Settings::default()
        };
        let store = Store::at(root.join("config"), settings)
            .unwrap_or_else(|e| panic!("create test store at {}: {e}", root.display()));
        (store, root)
    }

    #[test]
    fn photo_quality_reaches_jpeg_quantization_tables() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.photo_quality(), 95);
        assert!(old.auto_denoise);
        let (store, root) = temp_store();
        let pixels = Pixels {
            width: 8,
            height: 8,
            data: vec![128; 256],
        };
        let mut last = 255;
        for quality in [75, 90, 95, 100] {
            let mut s = store.settings();
            s.jpeg_quality = quality;
            store.save_settings(s).unwrap();
            let path = store.save_photo(pixels.clone(), 0, false).unwrap().path;
            let bytes = fs::read(path).unwrap();
            let dqt = bytes.windows(2).position(|x| x == [0xff, 0xdb]).unwrap();
            let sum = bytes[dqt + 5..dqt + 69]
                .iter()
                .map(|v| u32::from(*v))
                .sum::<u32>();
            assert!(sum < last * 64);
            last = sum / 64;
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejected_whiteboard_capture_leaves_the_album_and_existing_photos_intact() {
        let (store, root) = temp_store();
        let pixels = Pixels {
            width: 3,
            height: 2,
            data: vec![255; 3 * 2 * 4],
        };
        let existing = store.save_photo(pixels.clone(), 0, false).unwrap();
        let mut rejected = PathBuf::new();
        let result = store.save_photo_after_confirmation(pixels.clone(), 1, false, |path| {
            rejected = path.to_owned();
            let image = Store::load_pixels(path)?;
            assert_eq!((image.width, image.height), (2, 3));
            assert_eq!(store.list_photos().len(), 1);
            Err(io::Error::other("白板拒收"))
        });
        assert_eq!(result.unwrap_err().to_string(), "白板拒收");
        assert!(!rejected.exists());
        assert_eq!(store.list_photos()[0].id, existing.id);
        assert!(existing.path.is_file());

        let sent = store
            .save_photo_after_confirmation(pixels, 1, false, |path| {
                assert!(path.is_file());
                Ok(())
            })
            .unwrap();
        let photos = store.list_photos();
        assert_eq!(photos.len(), 2);
        assert!(photos.iter().any(|photo| photo.id == sent.id));
        assert!(sent.path.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_copy_rebases_legacy_photos_without_deleting_the_original() {
        let (_, base) = temp_store();
        let old = base.join("old/Data");
        let new = base.join("new/Data");
        assert!(installed_at(&old.join("easicam.exe"), &old));
        assert!(!installed_at(&new.join("easicam.exe"), &old));
        let settings = |root: &Path| Settings {
            photo_dir: root.join("photos"),
            ..Settings::default()
        };
        let store = Store::at(&old, settings(&old)).unwrap();
        let photo = || Pixels {
            width: 3,
            height: 3,
            data: vec![50; 36],
        };
        let a = store.save_photo(photo(), 0, false).unwrap();
        let mut custom = settings(&old);
        custom.photo_dir = base.join("shared");
        store.save_settings(custom).unwrap();
        let b = store.save_photo(photo(), 0, false).unwrap();
        let copy = new.join(a.path.strip_prefix(&old).unwrap());
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::copy(&a.path, &copy).unwrap();
        let mut registry = store.state.lock().unwrap().registry.as_ref().clone();
        assert!(registry.relocate(&new));
        assert!(!registry.relocate(&new));
        persist_registry(&new, &registry).unwrap();
        let copied = Store::at(&new, settings(&new)).unwrap();
        assert_eq!(
            copied
                .list_photos()
                .iter()
                .find(|x| x.id == a.id)
                .unwrap()
                .path,
            copy
        );
        copied.delete_photo(a.id).unwrap();
        copied.delete_photo(b.id).unwrap();
        assert!(a.path.exists() && b.path.exists() && !copy.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn portable_default_follows_executable_but_custom_path_is_preserved() {
        let (_, root) = temp_store();
        let folder = root.join("Data");
        let mut s = startup_at(&folder, true).unwrap();
        assert_eq!(s.photo_dir, folder.join("photos"));
        s.photo_dir = "photos".into();
        write_json_atomic(&folder.join("settings.json"), &s).unwrap();
        let new = root.join("Moved");
        fs::rename(&folder, &new).unwrap();
        assert_eq!(
            startup_at(&new, true).unwrap().photo_dir,
            new.join("photos")
        );
        s.photo_dir = root.join("other");
        write_json_atomic(&new.join("settings.json"), &s).unwrap();
        assert_eq!(startup_at(&new, true).unwrap().photo_dir, s.photo_dir);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_uses_writable_fallback_when_primary_is_unusable() {
        let (_, root) = temp_store();
        let blocked = root.join("blocked-config");
        fs::write(&blocked, b"not a directory").unwrap();
        let fallback = root.join("local-config");
        assert_eq!(
            select_config_dir(&[blocked, fallback.clone()]).unwrap(),
            fallback
        );
        let store = Store::at(
            &fallback,
            Settings {
                photo_dir: root.join("photos"),
                ..Settings::default()
            },
        )
        .unwrap();
        store.finish_session().unwrap();
        assert_eq!(
            fs::read_dir(&fallback)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".write-check"))
                .count(),
            0
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn config_fallback_stays_active_after_the_primary_recovers() {
        let (old, root) = temp_store();
        let source = root.join("original.png");
        RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]))
            .save(&source)
            .unwrap();
        let photo = old.import_photo(&source).unwrap();
        old.save_settings(old.settings()).unwrap();
        old.save_recovery(&1).unwrap();
        let primary = old.data_dir().to_owned();
        let fallback = root.join("fallback-config");
        let candidates = [primary.clone(), fallback.clone()];
        assert_eq!(select_config_dir(&candidates).unwrap(), primary);

        let original_settings = primary.join("settings.json");
        let permissions = fs::metadata(&original_settings).unwrap().permissions();
        let mut read_only = permissions.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&original_settings, read_only).unwrap();
        let active = select_config_dir(&candidates).unwrap();
        assert!(active.starts_with(&fallback));
        let reopened = Store::at(&active, startup_settings(&active).unwrap()).unwrap();
        assert_eq!(reopened.list_photos(), vec![photo]);
        assert_eq!(reopened.load_recovery::<u8>().unwrap(), Some(1));
        let mut settings = reopened.settings();
        settings.retention_days = None;
        reopened.save_settings(settings).unwrap();
        reopened.finish_session().unwrap();

        fs::set_permissions(&original_settings, permissions).unwrap();
        assert_eq!(select_config_dir(&candidates).unwrap(), active);
        let settings = startup_settings(&active).unwrap();
        assert_eq!(settings.retention_days, None);
        let back = Store::at(&active, settings).unwrap();
        assert_eq!(back.load_recovery::<u8>().unwrap(), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_config_migration_does_not_publish_empty_state() {
        let (store, root) = temp_store();
        store.save_settings(store.settings()).unwrap();
        let primary = store.data_dir().to_owned();
        let fallback = root.join("fallback-config");
        let candidates = [primary.clone(), fallback.clone()];
        assert_eq!(select_config_dir(&candidates).unwrap(), primary);
        let blocked = primary.join("recovery.json");
        fs::create_dir(&blocked).unwrap();

        assert!(select_config_dir(&candidates).is_err());
        assert!(!fallback.join(CONFIG_AUTHORITY).exists());
        assert_eq!(fs::read_dir(&fallback).unwrap().count(), 0);

        fs::remove_dir(&blocked).unwrap();
        assert_eq!(select_config_dir(&candidates).unwrap(), primary);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn legacy_split_keeps_live_photos_and_the_newest_session() {
        use std::fs::FileTimes;

        let (first, root) = temp_store();
        let primary = first.data_dir().to_owned();
        let fallback = root.join("fallback-config");
        let second = Store::at(&fallback, first.settings()).unwrap();
        let pixels = Pixels {
            data: vec![0; 4],
            width: 1,
            height: 1,
        };
        let old_photo = first.save_photo(pixels.clone(), 0, false).unwrap();
        let deleted = first.save_photo(pixels.clone(), 0, false).unwrap();
        fs::remove_file(deleted.path).unwrap();
        let new_photo = second.save_photo(pixels, 0, false).unwrap();
        first.save_settings(first.settings()).unwrap();
        let mut settings = second.settings();
        settings.retention_days = None;
        second.save_settings(settings).unwrap();
        first.save_recovery(&1).unwrap();
        second.finish_session().unwrap();
        for name in [
            "settings.json",
            "managed-photos.json",
            "session.json",
            "recovery.json",
        ] {
            File::options()
                .write(true)
                .open(primary.join(name))
                .unwrap()
                .set_times(FileTimes::new().set_modified(SystemTime::now() - STALE_TEMP_AGE))
                .unwrap();
        }

        let active = select_config_dir(&[primary, fallback]).unwrap();
        let store = Store::at(&active, startup_settings(&active).unwrap()).unwrap();
        assert_eq!(store.settings().retention_days, None);
        assert_eq!(store.list_photos(), [old_photo, new_photo]);
        assert_eq!(store.load_recovery::<u8>().unwrap(), None);
        assert_eq!(store.state.lock().unwrap().registry.photos.len(), 2);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn delete_succeeds_when_registry_write_must_be_retried() {
        let (store, root) = temp_store();
        let photo = store
            .save_photo(
                Pixels {
                    data: vec![0; 4],
                    width: 1,
                    height: 1,
                },
                0,
                false,
            )
            .unwrap();
        store.finish_session().unwrap();
        let registry = store.data_dir().join("managed-photos.json");
        let backup = root.join("registry-backup.json");
        fs::rename(&registry, &backup).unwrap();
        fs::create_dir(&registry).unwrap();

        assert!(store.delete_photo(photo.id).unwrap());
        assert!(!photo.path.exists());
        assert!(store.list_photos().is_empty());
        assert!(store.state.lock().unwrap().registry_needs_save);

        fs::remove_dir(&registry).unwrap();
        fs::rename(backup, &registry).unwrap();
        store.finish_session().unwrap();
        assert!(
            read_json::<Registry>(&registry)
                .unwrap()
                .unwrap()
                .photos
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shell_delete_forgets_only_missing_files_even_if_the_registry_must_be_retried() {
        let (store, root) = temp_store();
        let source = root.join("source.mp4");
        fs::write(&source, b"source").unwrap();
        let save = || store.import_video(&source, 1, 1, Duration::ZERO).unwrap();
        let (gone, detached, kept) = (save(), save(), save());
        store.finish_session().unwrap();
        Arc::make_mut(&mut store.state.lock().unwrap().registry)
            .detached
            .push(detached.id);
        let selection = vec![gone.path.clone(), detached.path.clone(), kept.path.clone()];
        let unavailable = root.join("offline");
        let folder = store.settings().photo_dir;
        fs::rename(&folder, &unavailable).unwrap();
        assert!(Store::confirmed_removals(selection.clone()).is_empty());
        fs::rename(unavailable, &folder).unwrap();

        fs::remove_file(&gone.path).unwrap();
        fs::remove_file(&detached.path).unwrap();
        let removed = Store::confirmed_removals(selection);
        let ids = store.removed_photo_ids(&removed);
        assert_eq!(ids, HashSet::from([gone.id, detached.id]));
        // 模拟 Shell 返回后、工作线程执行前，同一位置已经放入新文件。
        fs::write(&gone.path, b"replacement").unwrap();
        let registry = store.data_dir().join("managed-photos.json");
        let backup = root.join("backup.json");
        fs::rename(&registry, &backup).unwrap();
        fs::create_dir(&registry).unwrap();
        assert!(store.forget_removed_photos(&ids).is_err());
        assert!(store.state.lock().unwrap().registry_needs_save);
        assert_eq!(store.list_photos(), std::slice::from_ref(&kept));
        assert_eq!(fs::read(&kept.path).unwrap(), b"source");
        fs::remove_dir(&registry).unwrap();
        fs::rename(backup, &registry).unwrap();
        store.finish_session().unwrap();
        let mut saved = read_json::<Registry>(&registry).unwrap().unwrap();
        assert!(saved.detached.is_empty());
        assert_eq!(saved.photos.len(), 1);
        assert_eq!(saved.photos[0].id, kept.id);

        let later = ZonedDateTime::now().date() + jiff::Span::new().days(400);
        cleanup_expired(&mut saved, Some(180), later).unwrap();
        assert_eq!(fs::read(&gone.path).unwrap(), b"replacement");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pending_photo_keeps_its_original_directory_after_settings_change() {
        let (store, root) = temp_store();
        let (id, photo_root, path, created) = store.new_photo_path("jpg", 1).unwrap();
        let mut settings = store.settings();
        settings.photo_dir = root.join("changed-photos");
        store.save_settings(settings).unwrap();
        fs::write(&path, b"photo").unwrap();
        let photo = SavedPhoto {
            id,
            path: path.clone(),
            width: 1,
            height: 1,
            created,
            duration_ms: None,
            pdf: None,
        };
        store.register(&photo_root, &photo).unwrap();
        assert_eq!(store.list_photos()[0].path, path);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn legacy_timestamps_keep_the_instant_and_use_the_system_day() {
        for text in [
            "2024-02-29T23:59:59.123456789-05:00",
            "2025-01-01T00:01:02+08:00",
            "2026-10-25T01:30:00.120Z",
        ] {
            let legacy = serde_json::json!({"activity":text,"payload":1});
            let record: Recovery<u8> = serde_json::from_value(legacy).unwrap();
            let instant = text.parse::<Timestamp>().unwrap();
            assert_eq!(record.activity.timestamp(), instant);
            assert_eq!(
                record.activity.date(),
                instant.to_zoned_datetime(TimeZone::system()).date()
            );
            let saved = serde_json::to_value(&record).unwrap();
            let wire = saved["activity"].as_str().unwrap();
            assert!(!wire.contains('['));
            assert_eq!(wire.parse::<Timestamp>().unwrap(), instant);
        }
    }

    #[test]
    fn recovery_expires_on_the_next_local_day() {
        let (store, root) = temp_store();
        store.save_recovery(&1u8).unwrap();
        let path = store.root.join("recovery.json");
        let yesterday = ZonedDateTime::now().date().yesterday().unwrap();
        let activity = yesterday
            .at(12, 0, 0, 0)
            .to_zoned_datetime(TimeZone::system())
            .unwrap();
        write_json_atomic(
            &path,
            &Recovery {
                activity,
                payload: 1u8,
            },
        )
        .unwrap();
        assert!(store.load_recovery::<u8>().unwrap().is_none());
        assert!(!path.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn clean_marker_prevents_stale_recovery_after_reopening() {
        let (store, root) = temp_store();
        store.save_recovery(&vec![1u8]).unwrap();
        let record = store.load_recovery_record::<Vec<u8>>().unwrap().unwrap();
        assert_eq!(record.payload, vec![1]);
        assert_eq!(record.activity.date(), ZonedDateTime::now().date());
        // Model a recovery file that could not be removed during clean exit.
        store.write_marker(false).unwrap();
        // 干净启动之后还没来得及保存新快照，又遇到断电。
        for _ in 0..2 {
            let reopened = Store::at(root.join("config"), store.settings()).unwrap();
            assert!(reopened.load_recovery::<Vec<u8>>().unwrap().is_none());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn distance_lookup_stays_within_calibrated_device_and_range() {
        let mut s = SoftwareFocusSettings::default();
        s.points.insert(
            "a".into(),
            vec![
                FocusPoint {
                    cm: 60,
                    value: 20,
                    step: 5,
                    spread: [0; 2],
                },
                FocusPoint {
                    cm: 20,
                    value: 80,
                    step: 5,
                    spread: [0; 2],
                },
            ],
        );
        assert_eq!(s.position_for_distance("a", 30, 5), Some(50));
        assert_eq!(s.position_for_distance("a", 60, 5), Some(20));
        for (key, cm, step) in [("b", 30, 5), ("a", 61, 5), ("a", 30, 2)] {
            assert_eq!(s.position_for_distance(key, cm, step), None);
        }
    }
    #[test]
    fn prediction_defaults_and_custom_weights_survive_restart() {
        use crate::ink_predict::{PredictionMode, PredictionSettings};
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.prediction, PredictionSettings::default());
        let (store, root) = temp_store();
        for mode in [
            PredictionMode::Fixed,
            PredictionMode::Off,
            PredictionMode::Adaptive,
        ] {
            let prediction = PredictionSettings {
                mode,
                speed: 0,
                acceleration: 65,
                turn_rate: 145,
                turn_acceleration: 200,
            };
            store
                .save_settings(Settings {
                    prediction,
                    ..store.settings()
                })
                .unwrap();
            assert_eq!(
                startup_settings(&root.join("config")).unwrap().prediction,
                prediction
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn logging_defaults_to_normal_and_persists() {
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(!old.detailed_logging);
        let (store, root) = temp_store();
        for detailed_logging in [true, false] {
            store
                .save_settings(Settings {
                    detailed_logging,
                    ..store.settings()
                })
                .unwrap();
            assert_eq!(
                startup_settings(&root.join("config"))
                    .unwrap()
                    .detailed_logging,
                detailed_logging
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn settings_save_when_photo_directory_is_unavailable() {
        let (store, root) = temp_store();
        let mut settings = store.settings();
        // 目录所在路径现在是文件，无法创建照片目录。
        fs::write(&settings.photo_dir, b"blocked").unwrap();
        settings.appearance = crate::theme::Appearance::Dark;
        store.save_settings(settings).unwrap();
        let saved = startup_settings(&root.join("config")).unwrap();
        assert_eq!(saved.appearance, crate::theme::Appearance::Dark);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_temps_are_removed_from_config_and_photo_directories() {
        use std::fs::FileTimes;

        let (store, root) = temp_store();
        let config = root.join("config");
        let settings = store.settings();
        let day = settings
            .photo_dir
            .join(ZonedDateTime::now().date().to_string());
        fs::create_dir_all(&day).unwrap();
        let stale = [
            config.join(".recovery.json.123.tmp"),
            day.join(".456.jpg.789.tmp"),
        ];
        let unrelated = [
            config.join(".custom.json.123.tmp"),
            day.join(".cover.jpg.789.tmp"),
        ];
        let recent = config.join(".settings.json.123.tmp");
        for path in stale.iter().chain(&unrelated) {
            File::create(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(SystemTime::now() - STALE_TEMP_AGE * 2))
                .unwrap();
        }
        fs::write(&recent, b"in progress").unwrap();
        drop(store);
        Store::at(&config, settings)
            .unwrap()
            .finish_session()
            .unwrap();
        assert!(stale.iter().all(|path| !path.exists()));
        assert!(unrelated.iter().all(|path| path.exists()));
        assert!(recent.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn finish_session_keeps_scanning_after_a_file_cannot_be_deleted() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (store, root) = temp_store();
        let photo_root = store.settings().photo_dir;
        let created = ZonedDateTime::now() - jiff::Span::new().days(181);
        let day = photo_root.join(created.date().to_string());
        fs::create_dir_all(&day).unwrap();
        for id in [1, 2] {
            let path = day.join(format!("{id}.jpg"));
            fs::write(&path, b"managed").unwrap();
            store
                .register(
                    &photo_root,
                    &SavedPhoto {
                        id,
                        path,
                        width: 1,
                        height: 1,
                        created: created.clone(),
                        duration_ms: None,
                        pdf: None,
                    },
                )
                .unwrap();
        }
        for entry in &mut Arc::make_mut(&mut store.state.lock().unwrap().registry).photos {
            entry.retention_start = None;
        }
        let first = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(day.join("1.jpg"))
            .unwrap();
        store.save_recovery(&1).unwrap();
        assert!(store.finish_session().is_err());
        assert!(!root.join("config/recovery.json").exists());
        assert!(!day.join("2.jpg").exists());
        assert_eq!(
            store
                .list_photos()
                .iter()
                .map(|photo| photo.id)
                .collect::<Vec<_>>(),
            [1]
        );
        drop(first);
        store.finish_session().unwrap();
        assert!(!day.join("1.jpg").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rgba_decode_reuses_the_buffer_and_preserves_alpha() {
        let image = RgbaImage::from_raw(2, 1, vec![10, 20, 30, 40, 50, 60, 70, 80]).unwrap();
        let buffer = image.as_raw().as_ptr();
        let pixels = image_to_pixels(DynamicImage::ImageRgba8(image));
        assert_eq!(pixels.data.as_ptr(), buffer);
        assert_eq!(pixels.data, [30, 20, 10, 40, 70, 60, 50, 80]);
    }

    #[test]
    fn thumbnail_fits_bounds_and_keeps_bgra_channels() {
        let (store, root) = temp_store();
        let source = root.join("thumbnail.png");
        RgbaImage::from_pixel(20, 10, image::Rgba([10, 20, 30, 255]))
            .save(&source)
            .unwrap();
        let thumb = Store::load_thumbnail(&source, 4, 4).unwrap();
        assert_eq!((thumb.width, thumb.height), (4, 2));
        assert_eq!(&thumb.data[..4], &[30, 20, 10, 255]);
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn png_thumbnail_matches_the_existing_pixel_average() {
        let (store, root) = temp_store();
        let source = root.join("thumbnail-gradient.png");
        let image = RgbaImage::from_fn(23, 13, |x, y| {
            image::Rgba([
                (x * 11) as u8,
                (y * 17) as u8,
                ((x + y) * 7) as u8,
                ((x * 3 + y * 5) % 256) as u8,
            ])
        });
        image.save(&source).unwrap();

        let actual = Store::load_thumbnail(&source, 8, 8).unwrap();
        let expected = image_to_pixels(decode_image(&source).unwrap().thumbnail(8, 8));
        assert_eq!(actual, expected);

        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn jpeg_thumbnail_is_decoded_at_a_reduced_size() {
        let (store, root) = temp_store();
        let source = root.join("thumbnail.jpg");
        RgbImage::from_pixel(1280, 720, image::Rgb([220, 40, 70]))
            .save(&source)
            .unwrap();

        let thumb = Store::load_thumbnail(&source, 160, 160).unwrap();
        assert_eq!((thumb.width, thumb.height), (160, 90));
        assert!(thumb.data[2] > 180, "red channel should be retained");
        assert!(thumb.data[1] < 90, "green channel should be retained");

        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bmp_thumbnail_matches_the_existing_pixel_average() {
        let (store, root) = temp_store();
        let source = root.join("thumbnail.bmp");
        let image = RgbaImage::from_fn(23, 13, |x, y| {
            image::Rgba([(x * 11) as u8, (y * 17) as u8, ((x + y) * 7) as u8, 255])
        });
        image.save_with_format(&source, ImageFormat::Bmp).unwrap();

        let actual = Store::load_thumbnail(&source, 8, 8).unwrap();
        let expected = image_to_pixels(decode_image(&source).unwrap().thumbnail(8, 8));
        assert_eq!(actual, expected);

        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn top_down_bmp_thumbnail_preserves_row_order() {
        let (store, root) = temp_store();
        let source = root.join("top-down.bmp");
        let image = RgbaImage::from_fn(4, 4, |_, y| image::Rgba([0, (y * 60) as u8, 0, 255]));
        image.save_with_format(&source, ImageFormat::Bmp).unwrap();
        let mut bytes = fs::read(&source).unwrap();
        let height = i32::from_le_bytes(bytes[22..26].try_into().unwrap());
        bytes[22..26].copy_from_slice(&(-height).to_le_bytes());
        let row_stride = (4 * 3 + 3) & !3;
        let pixel_offset = u32::from_le_bytes(bytes[10..14].try_into().unwrap()) as usize;
        for row in 0..2 {
            let top = pixel_offset + row * row_stride;
            let bottom = pixel_offset + (3 - row) * row_stride;
            for column in 0..row_stride {
                bytes.swap(top + column, bottom + column);
            }
        }
        fs::write(&source, bytes).unwrap();

        let thumbnail = Store::load_thumbnail(&source, 2, 2).unwrap();
        assert_eq!((thumbnail.width, thumbnail.height), (2, 2));
        assert!(thumbnail.data[1] < thumbnail.data[5]);

        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn save_rotates_and_mirrors_complete_frame() {
        let (store, root) = temp_store();
        let frame = Pixels {
            width: 2,
            height: 1,
            data: vec![0, 0, 255, 255, 0, 255, 0, 255],
        };
        let (photo, preview) = store.save_photo_with_preview(frame, 1, true).unwrap();
        assert_eq!((preview.width, preview.height), (1, 2));
        assert_eq!(&preview.data[..4], &[0, 255, 0, 255]);
        assert_eq!(&preview.data[4..8], &[0, 0, 255, 255]);
        let pixels = Store::load_pixels(&photo.path).unwrap();
        assert_eq!((pixels.width, pixels.height), (1, 2));
        let top = &pixels.data[..4];
        let bottom = &pixels.data[4..8];
        assert!(
            top[1] > 200 && top[2] < 40,
            "top pixel should be green: {top:?}"
        );
        assert!(
            bottom[2] > 200 && bottom[1] < 40,
            "bottom pixel should be red: {bottom:?}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn photo_conversion_preserves_colors_alpha_and_block_edges() {
        for (w, h) in [(1, 1), (1, 17), (7, 16), (13, 35)] {
            let frame = Pixels {
                width: w,
                height: h,
                data: (0..w * h * 4).map(|i| (i * 53 + i / 5) as u8).collect(),
            };
            for turns in [0, 1, 2, 3, 4, 255] {
                for mirror in [false, true] {
                    let mut expected = bgra_to_rgba(&frame).unwrap();
                    if mirror {
                        image::imageops::flip_horizontal_in_place(&mut expected);
                    }
                    let expected = match turns % 4 {
                        1 => image::imageops::rotate90(&expected),
                        2 => image::imageops::rotate180(&expected),
                        3 => image::imageops::rotate270(&expected),
                        _ => expected,
                    };
                    let original = frame.clone();
                    let address = original.data.as_ptr();
                    let (image, preview) = prepare_photo(original, turns, mirror, true).unwrap();
                    let preview = preview.unwrap();
                    if turns.is_multiple_of(2) {
                        assert_eq!(preview.data.as_ptr(), address);
                    }
                    assert_eq!(bgra_to_rgba(&preview).unwrap(), expected);
                    assert_eq!(image, DynamicImage::ImageRgba8(expected).into_rgb8());
                    let (jpeg_only, none) =
                        prepare_photo(frame.clone(), turns, mirror, false).unwrap();
                    assert!(none.is_none());
                    assert_eq!(jpeg_only, image);
                }
            }
        }
    }

    #[test]
    fn invalid_frame_is_rejected_before_rotation_or_allocation() {
        for (width, height, length) in [(0, 0, 0), (3, 2, 23), (3, 2, 25), (u32::MAX, u32::MAX, 0)]
        {
            for retain in [false, true] {
                for turns in 0..4 {
                    let pixels = Pixels {
                        width,
                        height,
                        data: vec![0; length],
                    };
                    let error = prepare_photo(pixels, turns, true, retain).unwrap_err();
                    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
                }
            }
        }
    }

    #[test]
    fn save_photo_preview_matches_oriented_bgra_for_each_turn_and_mirror() {
        let (store, root) = temp_store();
        let source_rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 127, 0, 0, 255, 64, 255, 255, 0, 0, 255, 0, 255, 200, 0,
            255, 255, 255,
        ];
        let frame = Pixels {
            width: 2,
            height: 3,
            data: source_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|rgba| [rgba[2], rgba[1], rgba[0], rgba[3]])
                .collect(),
        };

        for quarter_turns in 0..4 {
            for mirror in [false, true] {
                let mut expected = RgbaImage::from_raw(2, 3, source_rgba.clone()).unwrap();
                if mirror {
                    expected = image::imageops::flip_horizontal(&expected);
                }
                expected = match quarter_turns {
                    1 => image::imageops::rotate90(&expected),
                    2 => image::imageops::rotate180(&expected),
                    3 => image::imageops::rotate270(&expected),
                    _ => expected,
                };
                let expected_bgra: Vec<_> = expected
                    .as_raw()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|rgba| [rgba[2], rgba[1], rgba[0], rgba[3]])
                    .collect();
                let (expected_width, expected_height) = expected.dimensions();

                let (saved, preview) = store
                    .save_photo_with_preview(frame.clone(), quarter_turns, mirror)
                    .unwrap();
                assert_eq!(
                    (preview.width, preview.height),
                    (expected_width, expected_height)
                );
                assert_eq!(preview.data, expected_bgra);
                let decoded = Store::load_pixels(&saved.path).unwrap();
                assert_eq!(
                    (decoded.width, decoded.height),
                    (preview.width, preview.height)
                );
                assert_eq!((saved.width, saved.height), (preview.width, preview.height));

                // The original API still saves the same oriented JPEG dimensions.
                let original_api = store
                    .save_photo(frame.clone(), quarter_turns, mirror)
                    .unwrap();
                assert_eq!(
                    (original_api.width, original_api.height),
                    (preview.width, preview.height)
                );
            }
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn import_is_a_managed_copy_and_recovery_is_same_day_only() {
        let (store, root) = temp_store();
        let source = root.join("source.png");
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 3, image::Rgba([1, 2, 3, 255])))
            .save(&source)
            .unwrap();
        let imported = store.import_photo(&source).unwrap();
        assert!(source.exists());
        assert_eq!(Store::load_pixels(&imported.path).unwrap().width, 2);
        let original_dir = imported.path.parent().unwrap().parent().unwrap().to_owned();
        let mut changed = store.settings();
        changed.photo_dir = root.join("other-photos");
        store.save_settings(changed).unwrap();
        assert_eq!(store.list_photos()[0].path, imported.path);
        assert_eq!(
            imported.path.parent().unwrap().parent().unwrap(),
            original_dir
        );
        store.save_recovery(&vec![1u8, 2, 3]).unwrap();
        store.write_marker(true).unwrap();
        assert_eq!(
            store.load_recovery::<Vec<u8>>().unwrap(),
            Some(vec![1, 2, 3])
        );
        store.finish_session().unwrap();
        assert!(imported.path.exists());
        assert_eq!(store.load_recovery::<Vec<u8>>().unwrap(), None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn several_imports_register_in_order_and_skip_failures() {
        let (store, root) = temp_store();
        fs::create_dir_all(&root).unwrap();
        let image = |name: &str, width: u32| {
            let path = root.join(name);
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(width, 1, image::Rgba([9, 9, 9, 255])))
                .save(&path)
                .unwrap();
            path
        };
        let broken = root.join("broken.png");
        fs::write(&broken, b"not an image").unwrap();
        let sources = [
            image("one.png", 1),
            broken.clone(),
            root.join("missing.png"),
            image("two.png", 2),
        ];
        let results: Vec<_> = store.import_photos(&sources).collect();
        let tried: Vec<_> = results.iter().map(|(source, _)| *source).collect();
        assert_eq!(
            tried,
            sources.iter().map(PathBuf::as_path).collect::<Vec<_>>()
        );
        assert!(results[1].1.is_err() && results[2].1.is_err());
        let imported: Vec<_> = results
            .into_iter()
            .filter_map(|(_, result)| result.ok())
            .collect();
        assert_eq!(imported.len(), 2);
        let listed = store.list_photos();
        assert_eq!(
            listed.iter().map(|p| p.id).collect::<Vec<_>>(),
            imported.iter().map(|p| p.id).collect::<Vec<_>>()
        );
        assert_eq!(listed.iter().map(|p| p.width).collect::<Vec<_>>(), [1, 2]);
        assert!(broken.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn chunked_import_can_cancel_and_retry_without_leaking_partial_files() {
        let (store, root) = temp_store();
        let path = root.join("clip.mp4");
        fs::write(&path, vec![42u8; IMPORT_CHUNK + 33]).unwrap();
        let prepare = || store.prepare_import_video(&path, 320, 180, Duration::ZERO);
        let cancelled = with_copy_progress(|n| n == 0, prepare);
        assert!(matches!(cancelled, Err(e) if e.kind() == io::ErrorKind::Interrupted));
        let day = store
            .settings()
            .photo_dir
            .join(ZonedDateTime::now().date().to_string());
        assert_eq!(fs::read_dir(&day).unwrap().count(), 0);
        assert!(store.list_photos().is_empty());

        let reports = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = reports.clone();
        let item = with_copy_progress(
            move |n| {
                seen.borrow_mut().push(n);
                true
            },
            prepare,
        )
        .unwrap();
        drop(prepare().unwrap());
        assert_eq!(
            *reports.borrow(),
            [0, IMPORT_CHUNK as u64, IMPORT_CHUNK as u64 + 33]
        );
        let photos = store.commit_imports(vec![item]).unwrap();
        assert_eq!(fs::read(&photos[0].path).unwrap(), fs::read(&path).unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn appending_to_registry_preserves_live_snapshots_and_reuses_unshared_data() {
        let (store, root) = temp_store();
        let source = root.join("clip.mp4");
        fs::write(&source, b"video").unwrap();
        let import = || store.import_video(&source, 1, 1, Duration::ZERO).unwrap();
        let first = import();
        let old = store.state.lock().unwrap().registry.clone();
        let second = import();
        assert_eq!(old.photos.len(), 1);
        assert_eq!(old.photos[0].id, first.id);
        let pointer = Arc::as_ptr(&store.state.lock().unwrap().registry);
        let third = import();
        assert_eq!(pointer, Arc::as_ptr(&store.state.lock().unwrap().registry));
        let reopened = Store::at(store.data_dir(), store.settings()).unwrap();
        assert_eq!(reopened.list_photos(), [first, second, third]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn mixed_import_batch_publishes_prepared_files_once_in_selection_order() {
        let (store, root) = temp_store();
        let image = root.join("source.png");
        RgbaImage::from_pixel(3, 2, image::Rgba([9, 8, 7, 255]))
            .save(&image)
            .unwrap();
        let video = root.join("clip.MP4");
        fs::write(&video, b"video").unwrap();
        let first = store.prepare_import_photo(&image).unwrap();
        assert!(store.prepare_import_photo(&video).is_err());
        let second = store
            .prepare_import_video(&video, 640, 360, Duration::from_millis(1234))
            .unwrap();
        let third = store.prepare_import_photo(&image).unwrap();
        assert!(!first.photo.path.exists() && !second.photo.path.exists());
        assert!(store.list_photos().is_empty());
        let saved = store.commit_imports(vec![first, second, third]).unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[1].duration_ms, Some(1234));
        assert_ne!(saved[0].id, saved[2].id);
        for (copy, original) in saved.iter().zip([&image, &video, &image]) {
            assert_eq!(fs::read(&copy.path).unwrap(), fs::read(original).unwrap());
        }
        let reopened = Store::at(store.data_dir(), store.settings()).unwrap();
        assert_eq!(reopened.list_photos(), saved);
        let paths = saved.iter().map(|p| p.path.clone()).collect();
        let ids = |items: &[SavedPhoto]| items.iter().map(|p| p.id).collect::<HashSet<_>>();
        assert_eq!(store.removed_photo_ids(&paths), ids(&saved));
        assert!(reopened.delete_photo(saved[0].id).unwrap());
        assert_eq!(reopened.removed_photo_ids(&paths), ids(&saved[1..]));
        #[cfg(windows)]
        {
            let album = reopened.settings().photo_dir;
            let day = saved[1]
                .path
                .parent()
                .unwrap()
                .strip_prefix(&album)
                .unwrap();
            let entries = reopened.album_metadata(&album, Some(day));
            assert!(entries.contains_key(saved[1].path.strip_prefix(&album).unwrap()));
            assert!(!entries.contains_key(saved[0].path.strip_prefix(&album).unwrap()));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn abandoned_and_failed_batches_roll_back_only_their_own_copies() {
        let (store, root) = temp_store();
        let source = root.join("source.mp4");
        fs::write(&source, b"source").unwrap();
        let stage = || {
            store
                .prepare_import_video(&source, 1, 1, Duration::ZERO)
                .unwrap()
        };
        let prior = store.import_video(&source, 1, 1, Duration::ZERO).unwrap();
        let day = prior.path.parent().unwrap();
        drop(stage());
        assert_eq!(fs::read_dir(day).unwrap().count(), 1);

        let (a, b) = (stage(), stage());
        let conflict = b.photo.path.clone();
        fs::write(&conflict, b"other").unwrap();
        assert!(store.commit_imports(vec![a, b]).is_err());
        assert_eq!(fs::read(&conflict).unwrap(), b"other");
        assert_eq!(fs::read_dir(day).unwrap().count(), 2);

        let registry = store.data_dir().join("managed-photos.json");
        fs::rename(&registry, root.join("backup.json")).unwrap();
        fs::create_dir(&registry).unwrap();
        assert!(store.commit_imports(vec![stage(), stage()]).is_err());
        assert_eq!(fs::read_dir(day).unwrap().count(), 2);
        assert_eq!(fs::read(&prior.path).unwrap(), b"source");
        assert_eq!(fs::read(source).unwrap(), b"source");
        assert_eq!(store.list_photos(), [prior]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn video_import_is_a_dated_managed_copy_that_keeps_its_kind() {
        let (store, root) = temp_store();
        fs::create_dir_all(&root).unwrap();
        let source = root.join("实验.MP4");
        fs::write(&source, b"not decoded by the store").unwrap();
        let image = root.join("before.png");
        RgbaImage::from_pixel(1, 1, image::Rgba([1, 1, 1, 255]))
            .save(&image)
            .unwrap();
        let photo = store.import_photo(&image).unwrap();
        let length = std::time::Duration::from_micros(83_456_700);
        let video = store.import_video(&source, 1280, 720, length).unwrap();
        assert_eq!(video.duration_ms, Some(83_456));
        assert_eq!(photo.duration_ms, None);
        assert!(source.exists(), "the teacher's file stays where it was");
        assert_eq!(fs::read(&video.path).unwrap(), fs::read(&source).unwrap());
        assert_eq!(video.path.extension().unwrap(), "mp4");
        let day = video.path.parent().unwrap();
        assert_eq!(
            day.file_name().unwrap().to_string_lossy(),
            ZonedDateTime::now().date().to_string()
        );
        assert_eq!(day.parent().unwrap(), store.settings().photo_dir);
        let listed = store.list_photos();
        assert_eq!(listed.last(), Some(&video));
        assert_eq!((video.width, video.height), (1280, 720));
        assert_eq!(listed[0].id, photo.id);
        // The length is kept for the sidebar across starts.
        let reopened = Store::at(root.join("config"), store.settings()).unwrap();
        assert_eq!(reopened.list_photos(), [photo, video.clone()]);
        let registry = fs::read_to_string(root.join("config/managed-photos.json")).unwrap();
        assert_eq!(registry.matches("duration_ms").count(), 1, "{registry}");
        assert!(store.delete_photo(video.id).unwrap());
        assert!(!video.path.exists());
        let second = std::time::Duration::from_secs(1);
        for bad in ["clip", "clip.", "clip.m p4"] {
            let path = root.join(bad);
            fs::write(&path, b"x").unwrap();
            assert!(store.import_video(&path, 1, 1, second).is_err(), "{bad}");
        }
        assert!(
            store
                .import_video(&root.join("missing.mp4"), 1, 1, second)
                .is_err()
        );
        assert_eq!(store.list_photos().len(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_lost_registry_takes_back_its_videos_too() {
        let (store, root) = temp_store();
        let photo_dir = store.settings().photo_dir;
        let day = photo_dir.join(ZonedDateTime::now().date().to_string());
        fs::create_dir_all(&day).unwrap();
        RgbaImage::from_pixel(1, 1, image::Rgba([1, 1, 1, 255]))
            .save(day.join("1.png"))
            .unwrap();
        // A video is not decoded here: its copy is found by its name alone.
        fs::write(day.join("2.mp4"), b"managed video").unwrap();
        let found = scan_photos(&photo_dir).unwrap();
        let ids: Vec<u64> = found.iter().map(|p| p.id).collect();
        assert_eq!(ids, [1, 2], "{ids:?}");
        assert!(found[1].relative_path.to_string_lossy().ends_with("2.mp4"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_deletes_old_videos_like_photos() {
        let (store, root) = temp_store();
        let photo_dir = store.settings().photo_dir;
        let old = ZonedDateTime::now() - jiff::Span::new().days(181);
        let relative = PathBuf::from(old.date().to_string()).join("old.wmv");
        let old_path = photo_dir.join(&relative);
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, b"managed video").unwrap();
        let mut registry: Registry = Registry::default();
        registry.photos.push(ManagedPhoto {
            id: 1,
            photo_root: photo_dir,
            relative_path: relative,
            created: old,
            width: 640,
            height: 480,
            duration_ms: Some(5_000),
            pdf: None,
            inferred: false,
            retention_start: None,
        });
        cleanup_expired(&mut registry, Some(180), ZonedDateTime::now().date()).unwrap();
        assert!(!old_path.exists());
        assert!(registry.photos.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_only_deletes_registered_old_photos() {
        let (store, root) = temp_store();
        fs::create_dir_all(&store.settings().photo_dir).unwrap();
        let settings = store.settings();
        let unrelated = settings.photo_dir.join("unrelated.txt");
        fs::write(&unrelated, b"keep").unwrap();
        let mut registry: Registry = Registry::default();
        let old_day = (ZonedDateTime::now().date() - jiff::Span::new().days(181)).to_string();
        let relative = PathBuf::from(old_day).join("old.jpg");
        let old_path = settings.photo_dir.join(&relative);
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, b"managed").unwrap();
        registry.photos.push(ManagedPhoto {
            id: 1,
            photo_root: settings.photo_dir,
            relative_path: relative,
            created: ZonedDateTime::now() - jiff::Span::new().days(181),
            width: 1,
            height: 1,
            duration_ms: None,
            pdf: None,
            inferred: false,
            retention_start: None,
        });
        cleanup_expired(&mut registry, Some(180), ZonedDateTime::now().date()).unwrap();
        assert!(!old_path.exists());
        assert!(unrelated.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retention_uses_the_original_date_after_normal_inactivity() {
        let (store, root) = temp_store();
        let photo_root = store.settings().photo_dir;
        let now = ZonedDateTime::now();
        let days = |n: i32| jiff::Span::new().days(n);
        let created = &now - days(20);
        let created_day = created.date();
        let relative_path = PathBuf::from(created_day.to_string()).join("1.jpg");
        let path = photo_root.join(&relative_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"managed").unwrap();
        let mut registry = Registry {
            photos: vec![ManagedPhoto {
                id: 1,
                photo_root,
                relative_path,
                created,
                width: 1,
                height: 1,
                duration_ms: None,
                pdf: None,
                inferred: false,
                retention_start: None,
            }],
            last_cleanup_day: Some(now.date().to_string()),
            ..Registry::default()
        };
        assert!(!observe_cleanup_date(&mut registry, now.date() - days(1)));
        // 恰好 180 天仍保留，次日才清理。
        cleanup_expired(&mut registry, Some(180), now.date() + days(160)).unwrap();
        assert!(path.exists());
        let after_inactivity = now.date() + days(161);
        assert!(observe_cleanup_date(&mut registry, after_inactivity));
        assert_eq!(registry.photos[0].retention_start(), created_day);
        cleanup_expired(&mut registry, Some(180), after_inactivity).unwrap();
        assert!(!path.exists());
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(test)]
#[path = "fuzz/storage.rs"]
mod fuzz;
