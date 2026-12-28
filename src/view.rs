//! Presenter window and renderer (design doc §4.3).
//!
//! One UI thread owns the window, the renderer and the message loop. The renderer is
//! Direct2D on a D3D11 flip swap chain, falling back to WARP and then to GDI
//! `StretchDIBits` (Zhaoxin integrated graphics). `EASICAM_RENDERER=warp|gdi` forces a
//! fallback for field testing.
//!
//! Frames arrive through [`Shared::frame`]: the capture thread stores the newest frame
//! and posts [`WM_APP_FRAME`]; the UI thread takes it, draws it, and sends the frame it
//! replaces back through the recycle channel to the capture thread's pool.
//!
//! Closing the window posts [`Event::Hide`]; the window is only destroyed on quit.
//! 摄像头到达或移除时，采集线程处理通知并刷新信号源列表。

use crate::camera;
use crate::canvas::{Canvas, Color, Rect};
use crate::layout;
use crate::live_texture::{AdapterId, CachedUpload, LiveTexture, Upload, UploadChoice};
use crate::platform::{DeviceCommand, Shot};
use crate::render_canvas::{D2dCanvas, GdiCanvas, TextFormats};
use crate::resident::Msg;
use crate::session::{
    Area, INK_TOLERANCE, Instance, Point, Projection, Session, Source, Stroke, StrokeBounds,
    ViewTransform, ink_taper_factor, ink_taper_width,
};
use crate::state::Event;
use crate::still::{self, Calibration, Correction};
use crate::storage::{FocusChange, PendingImport, Pixels, Recovery, SavedPhoto, Settings, Store};
use crate::touch::{Device, Region, Role, Sample, Tool, Touches};
use crate::ui::{Command, InfoDialog, Mode, Model};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::KernelStreaming::{
    KSCATEGORY_CAPTURE, KSCATEGORY_VIDEO, KSCATEGORY_VIDEO_CAMERA,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GMMP_USE_DISPLAY_POINTS, GetMouseMovePointsEx, MOUSEMOVEPOINT, ReleaseCapture, SetCapture,
    VK_ESCAPE,
};
use windows::Win32::UI::Input::Pointer::{
    POINTER_FLAG_CANCELED, POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, GUID, Interface, Result, w};
use windows_numerics::Matrix3x2;

#[path = "view_scan.rs"]
mod scan;
use scan::{SCAN_TIMER, WM_APP_SCAN};
#[path = "view_import.rs"]
mod import_window;
#[path = "view_settings.rs"]
mod settings_window;
#[path = "window_style.rs"]
mod window_style;

pub const WM_APP_SHOW: u32 = WM_APP + 1;
pub const WM_APP_HIDE: u32 = WM_APP + 2;
pub const WM_APP_FRAME: u32 = WM_APP + 3;
pub const WM_APP_QUIT: u32 = WM_APP + 4;
pub const WM_APP_DEVICE: u32 = WM_APP + 5;
pub const WM_APP_RAISE: u32 = WM_APP + 10;
const WM_APP_WORK: u32 = WM_APP + 6;
pub(crate) const WM_APP_KEYS: u32 = WM_APP + 7;
pub(crate) const WM_APP_FOCUS: u32 = WM_APP + 11;
/// The video player has a new picture or status.
const WM_APP_VIDEO: u32 = WM_APP + 8;
const VIDEO_RETRY_DELAY: Duration = Duration::from_secs(1);
const UI_TIMER: usize = 1;
const TOAST_TIMER: usize = 2;
const PANEL_TIMER: usize = 3;
const RENDER_RETRY: Duration = Duration::from_secs(2);
/// 笔尖预测只在最近 12 ms 内收到新采样时显示，避免停笔后拖尾。
const PREDICT_STALE: Duration = Duration::from_millis(12);
/// 1920 像素宽屏上的橡皮大小（DIP）：原版 EraserSettings.DefaultEraserSize
/// （48×72）的两倍，原版的用起来太小。随屏幕宽度变，不随 DPI 和缩放变；手掌
/// 橡皮按它放大，所以也一并大了一倍。
const ERASER_DIP: (f32, f32) = (96.0, 144.0);
/// The smallest touch taken for a palm, shorter and longer side in mm: wider
/// than a thumb pressed flat, narrower than the side of a fist.
const PALM_MM: (f32, f32) = (25.0, 35.0);
/// Tablet input service flags (WM_TABLET_QUERYSYSTEMGESTURESTATUS): no press
/// and hold, no tap and barrel feedback, no flicks.
const WM_TABLET_QUERYSYSTEMGESTURESTATUS: u32 = 0x02CC;
const TABLET_GESTURES_OFF: isize = 0x1 | 0x8 | 0x10 | 0x1_0000 | 0x8_0000 | 0x10_0000;

/// One top-down BGRA frame.
#[derive(Clone)]
pub struct Frame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Frame {
    fn bgra(&self) -> Result<(u32, &[u8])> {
        crate::frame_layout::bgra(self.width, self.height, &self.data)
            .ok_or_else(|| E_INVALIDARG.into())
    }

    /// 两处 GDI 绘图共用同一份经过验证的位图头和有效像素范围。
    fn dib(&self) -> Option<(BITMAPINFO, &[u8])> {
        let (_, data) = self.bgra().ok()?;
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: i32::try_from(self.width).ok()?,
            biHeight: -i32::try_from(self.height).ok()?,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        Some((
            BITMAPINFO {
                bmiHeader: header,
                ..Default::default()
            },
            data,
        ))
    }
}

pub struct LiveFrame {
    pub(crate) frame: Frame,
    pub(crate) corrected: bool,
    pub(crate) comparison: Option<(Instant, Frame)>,
    recycler: Sender<Vec<u8>>,
    session: usize,
    device: Arc<crate::device_control::LightState>,
    read_at: Instant,
}

impl LiveFrame {
    // 只替换渲染输入。冻结、扫描、照片和白板发送仍使用各自的正式帧。
    fn displayed(&self) -> &Frame {
        self.comparison
            .as_ref()
            .filter(|(end, _)| *end > Instant::now())
            .map_or(&self.frame, |(_, frame)| frame)
    }

    pub(crate) fn new(
        data: Vec<u8>,
        width: u32,
        height: u32,
        recycler: Sender<Vec<u8>>,
        session: usize,
        device: Arc<crate::device_control::LightState>,
    ) -> Self {
        Self {
            corrected: false,
            comparison: None,
            frame: Frame {
                data,
                width,
                height,
            },
            recycler,
            session,
            device,
            read_at: Instant::now(),
        }
    }
}

impl std::ops::Deref for LiveFrame {
    type Target = Frame;

    fn deref(&self) -> &Frame {
        &self.frame
    }
}

impl Drop for LiveFrame {
    fn drop(&mut self) {
        let _ = self.recycler.send(std::mem::take(&mut self.frame.data));
    }
}

/// 每次打开摄像头都新建灯光状态，用于识别该次打开收到的 HID 报告。
#[derive(Clone)]
pub struct OpenCamera {
    pub path: String,
    pub epoch: u32,
    pub light: Arc<crate::device_control::LightState>,
    pub focus: Option<crate::device_control::FocusState>,
    pub focus_error: bool,
    pub profile_key: String,
    pub can_correct: bool,
    pub desk_status: &'static str,
    pub measuring: bool,
    pub still_size: Option<(u32, u32)>,
}

impl OpenCamera {
    pub fn desk_key(&self) -> Option<&str> {
        self.can_correct.then_some(self.profile_key.as_str())
    }
}
pub struct SignalSource {
    pub id: usize,
    pub name: String,
    pub link: String,
}

pub(crate) struct PointResult {
    pub device: Arc<crate::device_control::LightState>,
    pub change: FocusChange,
}
pub struct DeskSample {
    pub device: Arc<crate::device_control::LightState>,
    pub key: String,
    pub corners: Calibration,
    pub drift: (f32, Option<f32>),
}

#[derive(Default)]
pub struct Shared {
    pub scanning: AtomicBool,
    pub desk_sample: Mutex<Option<DeskSample>>,
    pub(crate) focus_point: Mutex<Option<PointResult>>,
    pub frame: Mutex<Option<LiveFrame>>,
    pub perf_logging: AtomicBool,
    pub detailed_logging: AtomicBool,
    pub auto_denoise: AtomicBool,
    pub(crate) enhancement: Mutex<crate::enhance::Live>,
    pub link: Mutex<Option<OpenCamera>>,
    pub controls: Mutex<Option<Sender<(usize, DeviceCommand)>>>,
    pub devices: Mutex<Vec<SignalSource>>,
    pub camera_keys: Mutex<Option<Arc<crate::device_keys::KeyReceiver>>>,
    pub formats: Mutex<Vec<(u32, u32)>>,
    pub status: Mutex<String>,
}
impl Shared {
    pub(crate) fn logging_enabled(&self) -> bool {
        self.detailed_logging.load(Ordering::Relaxed) || self.perf_logging.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy)]
pub struct ViewHandle(isize);
impl ViewHandle {
    pub(crate) fn post_show(&self, session: Option<usize>, from_whiteboard: bool) {
        let (message, session) = session.map_or((WM_APP_RAISE, 0), |id| (WM_APP_SHOW, id));
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.0 as *mut _)),
                message,
                WPARAM(session),
                LPARAM(isize::from(from_whiteboard)),
            );
        }
    }
    pub fn post(&self, msg: u32) {
        let _ = self.post_message(msg);
    }
    pub(crate) fn post_message(&self, msg: u32) -> bool {
        unsafe { PostMessageW(Some(HWND(self.0 as *mut _)), msg, WPARAM(0), LPARAM(0)).is_ok() }
    }
    /// The window's handle, for calls from other threads.
    pub fn raw(&self) -> isize {
        self.0
    }
}
pub struct View {
    handle: ViewHandle,
    thread: Option<JoinHandle<()>>,
}
impl View {
    pub fn spawn(inbox: Sender<Msg>, shared: Arc<Shared>) -> io::Result<Self> {
        let (tx, rx) = channel();
        let thread = thread::spawn(move || ui_main(inbox, shared, tx));
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                handle: ViewHandle(hwnd),
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(io::Error::other(format!("create window: {e}"))),
            Err(_) => Err(io::Error::other("UI thread exited")),
        }
    }
    pub fn handle(&self) -> ViewHandle {
        self.handle
    }
}
impl Drop for View {
    fn drop(&mut self) {
        self.handle.post(WM_APP_QUIT);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedSession {
    session: Session,
    photos: Vec<SavedPhoto>,
}
#[path = "pdf_history.rs"]
mod pdf_history;
#[path = "view_photo.rs"]
mod view_photo;
use pdf_history::ReadingHistory;
#[path = "view_tasks.rs"]
mod tasks;
use view_photo::PhotoRequest;

enum Job {
    Save(u64, PhotoOrigin, Pixels, u8, bool),
    Still(u64, PhotoOrigin, Pixels, Correction, Pixels, u8, bool),
    Import(u64, Vec<PathBuf>),
    Load(u64, PhotoRequest),
    Thumbnail(u64, PhotoRequest),
    Delete(u64, u64),
    ForgetRemoved(u64, HashSet<u64>),
    Export(u64, PhotoRequest, PathBuf),
    Send(u64, PhotoRequest),
    SaveSettings(u64, SettingChange),
    SaveUploadCache(CachedUpload),
    LogPerformance(String),
    MaintainRegistry,
    Quit,
}
enum RecoveryJob {
    Reading(ReadingHistory),
    Snapshot(Box<SavedSession>, SnapshotReply),
    Finish,
    Quit,
}
enum SnapshotReply {
    Notify { generation: u64, revision: u64 },
    Flush(Sender<io::Result<()>>),
}

/// 在已经排队的快照之后写入，返回实际写盘结果。
fn flush_snapshot(tx: &Sender<RecoveryJob>, saved: SavedSession, wait: Duration) -> io::Result<()> {
    let (done, written) = channel();
    tx.send(RecoveryJob::Snapshot(
        Box::new(saved),
        SnapshotReply::Flush(done),
    ))
    .map_err(|_| io::Error::other("recovery worker stopped"))?;
    written.recv_timeout(wait).map_err(io::Error::other)?
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PhotoOrigin {
    Capture,
    Whiteboard,
    Scan(u64),
}
#[derive(Clone, Copy)]
enum WorkClass {
    User,
    Import,
    Load,
    Thumbnail,
    Scan,
    Diagnostics,
}
impl WorkClass {
    fn limit(self) -> usize {
        match self {
            Self::User | Self::Import => 3,
            Self::Thumbnail => 2,
            Self::Load | Self::Scan | Self::Diagnostics => 1,
        }
    }
}
impl Job {
    fn work_class(&self) -> Option<WorkClass> {
        match self {
            Self::Import(..) => Some(WorkClass::Import),
            Self::Load(..) => Some(WorkClass::Load),
            Self::Thumbnail(..) => Some(WorkClass::Thumbnail),
            Self::Save(_, PhotoOrigin::Scan(_), ..) => Some(WorkClass::Scan),
            Self::LogPerformance(_) => Some(WorkClass::Diagnostics),
            Self::SaveSettings(..)
            | Self::SaveUploadCache(_)
            | Self::ForgetRemoved(..)
            | Self::MaintainRegistry
            | Self::Quit => None,
            _ => Some(WorkClass::User),
        }
    }
}
enum WorkResult {
    Photo(u64, PhotoOrigin, io::Result<SavedPhoto>),
    Imported(u64, Vec<SavedPhoto>),
    Loaded(u64, u64, io::Result<Frame>),
    Thumbnail(u64, u64, io::Result<Frame>),
    Deleted(u64, u64, io::Result<bool>),
    Forgotten(u64, HashSet<u64>, io::Result<usize>),
    Notice(u64, String),
    WhiteboardSent(u64, io::Result<()>),
    SettingsWritten(u64, io::Result<()>),
    SnapshotWritten(u64, u64, bool),
}

#[derive(Clone)]
enum SettingChange {
    Appearance(crate::theme::Appearance),
    Presenter(String),
    Video(String, crate::storage::VideoPreference),
    InkPressure(u8),
    SteadyInk(bool),
    Prediction(crate::ink_predict::PredictionSettings),
    Focus(FocusChange),
    Desk(String, Option<Calibration>),
    Retention(Option<u32>),
    DetailedLogging(bool),
    JpegQuality(u8),
    Enhance(crate::enhance::Feature, bool),
    AutoDenoise(bool),
    PhotoFolder(PathBuf),
}

impl SettingChange {
    fn apply(&self, settings: &mut Settings) -> bool {
        match self {
            Self::Appearance(value) => settings.appearance = *value,
            Self::Presenter(link) => {
                settings.migrate_video();
                settings.device_link = Some(link.clone());
            }
            Self::Video(path, pref) => settings.set_video(path, *pref),
            Self::SteadyInk(on) => settings.steady_ink = *on,
            Self::InkPressure(strength) => settings.ink_pressure = *strength,
            Self::Prediction(value) => settings.prediction = *value,
            Self::Focus(change) => return settings.software_focus.apply(change),
            Self::Desk(key, pair) => still::save(&mut settings.desk_calibration, key, *pair),
            Self::JpegQuality(value) => settings.jpeg_quality = *value,
            Self::Enhance(f, on) => *settings.enhancement.switch(*f) = *on,
            Self::AutoDenoise(value) => settings.auto_denoise = *value,
            Self::DetailedLogging(value) => settings.detailed_logging = *value,
            Self::Retention(days) => settings.retention_days = *days,
            Self::PhotoFolder(path) => settings.photo_dir = path.clone(),
        }
        true
    }

    fn confirmation(&self) -> Option<&'static str> {
        match self {
            Self::PhotoFolder(_) => Some("照片保存位置已更新"),
            Self::Focus(FocusChange::Distance(..)) => Some("距离标定记录已更新"),
            Self::Focus(FocusChange::Desktop(..)) => Some("已保存桌面焦点"),
            Self::Focus(FocusChange::ClearLearned(_)) => {
                Some("已清除当前设备和分辨率的自动学习记录")
            }
            _ => None,
        }
    }

    fn failure(&self) -> &'static str {
        match self {
            Self::Appearance(_) => "主题保存失败",
            Self::PhotoFolder(_) => "照片文件夹设置失败",
            _ => "设置保存失败",
        }
    }
}
/// What to tell the user once an import has tried every chosen image. A
/// single photo that went in says so itself, through the photo it adds.
fn import_notice(imported: usize, failed: &[(PathBuf, io::Error)]) -> Option<String> {
    let Some((path, e)) = failed.first() else {
        return (imported > 1).then(|| format!("已导入 {imported} 张照片"));
    };
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    Some(match (imported, failed.len()) {
        (0, 1) => format!("导入失败：{name}（{e}）"),
        (0, n) => format!("{n} 张照片都未能导入，如 {name}（{e}）"),
        (_, 1) => format!("已导入 {imported} 张，{name} 未能导入（{e}）"),
        (_, n) => format!("已导入 {imported} 张，{n} 张未能导入，如 {name}（{e}）"),
    })
}

/// The shortest wait between recovery snapshots.
const SNAPSHOT_MIN: Duration = Duration::from_millis(500);
/// The longest: what a crash can lose of a very large board.
const SNAPSHOT_MAX: Duration = Duration::from_secs(10);
const SHUTDOWN_SNAPSHOT_WAIT: Duration = Duration::from_secs(5);

/// How long to wait after a recovery snapshot before the next, given what
/// the last one cost to write. Each snapshot serializes the whole session,
/// so a large board is saved less often: writing takes at most about a
/// twentieth of the time, between 0.5 s and 10 s apart.
fn snapshot_interval(cost: Duration) -> Duration {
    cost.saturating_mul(20).clamp(SNAPSHOT_MIN, SNAPSHOT_MAX)
}

struct SnapshotState {
    revision: u64,
    saved_revision: u64,
    pending: Option<u64>,
    last_attempt: Instant,
}
impl SnapshotState {
    fn new() -> Self {
        Self {
            revision: 0,
            saved_revision: 0,
            pending: None,
            last_attempt: Instant::now(),
        }
    }
    fn changed(&mut self) {
        self.revision += 1;
    }
    fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }
    fn due(&self, interval: Duration) -> bool {
        self.pending.is_none() && self.is_dirty() && self.last_attempt.elapsed() >= interval
    }
    fn queued(&mut self) {
        self.last_attempt = Instant::now();
        self.pending = Some(self.revision);
    }
    fn completed(&mut self, revision: u64, written: bool) {
        if self.pending == Some(revision) {
            self.pending = None;
            if written {
                self.saved_revision = revision;
            }
        }
    }
}

fn frame_of(p: Pixels) -> Frame {
    Frame {
        data: p.data,
        width: p.width,
        height: p.height,
    }
}

/// The length each video shows on its thumbnail. A video whose length is not
/// known (a registry rebuilt from its folder keeps none) shows none, rather
/// than a length of 0.
fn video_length(photo: &SavedPhoto) -> Option<(u64, Duration)> {
    let ms = photo.duration_ms.filter(|&ms| ms > 0)?;
    photo
        .is_video()
        .then(|| (photo.id, Duration::from_millis(ms)))
}

fn photo_row(photo: &SavedPhoto) -> (u64, String) {
    if let Some(pdf) = &photo.pdf {
        return (photo.id, pdf.name.clone());
    }
    let name = photo.path.file_name().unwrap_or_default().to_string_lossy();
    (photo.id, name.into_owned())
}

/// Lang.FileExplorer.ImportVideoFailed: a video Windows cannot open.
fn video_failed(path: &std::path::Path) -> String {
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    format!("文件 {name} 已损坏，导入失败")
}

/// 用缩略图尺寸验证视频可解码，再保存到相册。
fn prepare_video(
    store: &Store,
    source: &std::path::Path,
) -> std::result::Result<PendingImport, String> {
    let (info, _) = crate::video::probe_thumbnail(source).map_err(|error| {
        crate::diagnostic!("video probe {}: {error}", source.display());
        if error.kind() == io::ErrorKind::Unsupported {
            error.to_string()
        } else {
            video_failed(source)
        }
    })?;
    store
        .prepare_import_video(source, info.width, info.height, info.duration)
        .map_err(|e| {
            let name = source
                .file_name()
                .unwrap_or(source.as_os_str())
                .to_string_lossy();
            format!("无法保存视频 {name}：{e}")
        })
}

/// 整个导入只占一个用户任务名额。首个成功项立即显示，之后逐批落盘、通知界面。
struct ImportRun {
    generation: u64,
    paths: std::vec::IntoIter<PathBuf>,
    imported: usize,
    failed: Vec<(PathBuf, io::Error)>,
    first: bool,
}

impl ImportRun {
    fn new(generation: u64, paths: Vec<PathBuf>) -> Self {
        Self {
            generation,
            paths: paths.into_iter(),
            imported: 0,
            failed: vec![],
            first: true,
        }
    }

    /// 返回本次导入是否已结束。每个小批次内绝不暴露尚未完成登记的副本。
    fn advance(
        &mut self,
        store: &Store,
        closing: &AtomicBool,
        out: &Sender<WorkResult>,
        view: ViewHandle,
        report: &tasks::Progress,
    ) -> bool {
        const BATCH: usize = 16;
        const SLICE: Duration = Duration::from_millis(120);
        let started = Instant::now();
        let mut pending = Vec::with_capacity(BATCH);
        let mut sources = Vec::with_capacity(BATCH);
        let mut media_error = None;
        for _ in 0..BATCH {
            report.next(self.paths.len());
            if closing.load(Ordering::Relaxed) || report.cancelled() || started.elapsed() >= SLICE {
                break;
            }
            let Some(path) = self.paths.next() else { break };
            if crate::video::is_audio(&path) {
                continue;
            }
            let pdf = crate::storage::is_pdf_path(&path);
            let video = crate::video::is_video(&path);
            if video || pdf {
                let result = if pdf {
                    store.prepare_import_pdf(&path).map_err(|error| {
                        let name = path.file_name().unwrap_or_default().to_string_lossy();
                        format!("无法导入 {name}：{error}")
                    })
                } else {
                    prepare_video(store, &path)
                };
                match result {
                    Ok(item) => pending.push(item),
                    Err(text) => {
                        media_error = Some(text);
                        break;
                    }
                }
            } else {
                match store.prepare_import_photo(&path) {
                    Ok(item) => pending.push(item),
                    Err(error) => {
                        self.failed.push((path, error));
                        continue;
                    }
                }
            }
            sources.push(path);
            // 文档单独交付，避免后面的解码操作拖延已就绪的封面。
            if self.first
                || pdf
                || (!video
                    && self.paths.as_slice().first().is_some_and(|p| {
                        crate::video::is_video(p) || crate::storage::is_pdf_path(p)
                    }))
            {
                break;
            }
        }

        let generation = self.generation;
        let mut changed = false;
        if !pending.is_empty() {
            match store.commit_imports(pending) {
                Ok(photos) => {
                    for (source, photo) in sources.iter().zip(&photos) {
                        if photo.is_video() {
                            crate::video::reuse_poster(source, &photo.path);
                        }
                    }
                    self.first = false;
                    self.imported += photos
                        .iter()
                        .filter(|p| !p.is_video() && p.pdf.is_none())
                        .count();
                    let _ = out.send(WorkResult::Imported(generation, photos));
                    changed = true;
                }
                Err(error) => {
                    crate::diagnostic!("import registry: {error}");
                    for source in sources {
                        if crate::video::is_video(&source) || crate::storage::is_pdf_path(&source) {
                            let kind = if crate::storage::is_pdf_path(&source) {
                                "PDF"
                            } else {
                                "视频"
                            };
                            let name = source.file_name().unwrap_or_default().to_string_lossy();
                            let _ = out.send(WorkResult::Notice(
                                generation,
                                format!("无法保存{kind} {name}：{error}"),
                            ));
                            changed = true;
                        } else {
                            self.failed
                                .push((source, io::Error::new(error.kind(), error.to_string())));
                        }
                    }
                }
            }
        }
        if report.cancelled() {
            let _ = out.send(WorkResult::Notice(
                generation,
                "已取消导入，已保存的文件仍在相册中".into(),
            ));
            view.post(WM_APP_WORK);
            return true;
        }
        if let Some(text) = media_error {
            let _ = out.send(WorkResult::Notice(generation, text));
            changed = true;
        }
        let done = self.paths.len() == 0 || closing.load(Ordering::Relaxed);
        if done && let Some(text) = import_notice(self.imported, &self.failed) {
            let _ = out.send(WorkResult::Notice(generation, text));
            changed = true;
        }
        if changed {
            view.post(WM_APP_WORK);
        }
        done
    }
}

/// 每批之间处理一个交互任务。后续导入和设置按原顺序排队，拍照不能越过
/// 尚未写盘的设置，否则可能把整批照片分散到不同目录，或把新照片写到旧目录。
fn between_imports(queue: &mut VecDeque<Job>) -> Option<Job> {
    let mut settings_pending = false;
    let index = queue.iter().position(|job| match job {
        Job::SaveSettings(..) => {
            settings_pending = true;
            false
        }
        Job::Save(..) | Job::Still(..) => !settings_pending,
        Job::Load(..)
        | Job::Thumbnail(..)
        | Job::ForgetRemoved(..)
        | Job::Send(..)
        | Job::Export(..) => true,
        _ => false,
    })?;
    queue.remove(index)
}

struct Worker {
    loads: Option<tasks::Loads>,
    _pdf: crate::pdf::CacheGuard,
    progress: Arc<tasks::Progress>,
    tx: Sender<Job>,
    rx: std::sync::mpsc::Receiver<WorkResult>,
    pending: Arc<[AtomicUsize; 6]>,
    closing: Arc<AtomicBool>,
    recovery_tx: Sender<RecoveryJob>,
    /// 上一次快照写入耗时（微秒）。
    snapshot_cost: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
    recovery_thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn spawn(store: Store, view: ViewHandle) -> Self {
        let (tx, rx) = channel::<Job>();
        let (recovery_tx, recovery_rx) = channel();
        let (out, results) = channel();
        let pending = Arc::<[AtomicUsize; 6]>::default();
        let p = pending.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let closing = stop.clone();
        let pdf = crate::pdf::cache();
        let loads = Some(tasks::Loads::spawn(&out, view, &closing));
        let progress = Arc::new(tasks::Progress::default());
        let active = progress.clone();
        let snapshot_cost = Arc::new(AtomicU64::new(0));
        let cost = snapshot_cost.clone();
        let recovery_store = store.clone();
        let recovery_out = out.clone();
        // 快照和会话结束标志走同一条队列，避开可能耗时的媒体处理。
        let recovery_thread = thread::spawn(move || {
            for job in recovery_rx {
                match job {
                    RecoveryJob::Snapshot(saved, reply) => {
                        let started = Instant::now();
                        let result = recovery_store.save_recovery(&saved);
                        let took = started.elapsed().as_micros().min(u64::MAX as u128);
                        cost.store(took as u64, Ordering::Relaxed);
                        match reply {
                            SnapshotReply::Notify {
                                generation,
                                revision,
                            } => {
                                if let Err(e) = &result {
                                    crate::diagnostic!("recovery: {e}");
                                }
                                let _ = recovery_out.send(WorkResult::SnapshotWritten(
                                    generation,
                                    revision,
                                    result.is_ok(),
                                ));
                                view.post(WM_APP_WORK);
                            }
                            SnapshotReply::Flush(done) => {
                                let _ = done.send(result);
                            }
                        }
                    }
                    RecoveryJob::Finish => {
                        if let Err(e) = recovery_store.finish_recovery() {
                            crate::diagnostic!("finish recovery: {e}");
                        }
                    }
                    RecoveryJob::Reading(history) => {
                        if let Err(e) = history.save(recovery_store.data_dir()) {
                            crate::diagnostic!("PDF 阅读记录保存失败：{e}");
                        }
                    }
                    RecoveryJob::Quit => break,
                }
            }
        });
        let thread = thread::spawn(move || {
            // Videos are opened here to probe them (Media Foundation).
            let _mf = crate::mf::MfThread::init()
                .map_err(|e| crate::diagnostic!("worker media foundation: {e}"))
                .ok();
            let mut maps = still::MapCache::default();
            let mut expires = None::<Instant>;
            view_photo::start_cleanup();
            let mut importing: Option<JoinHandle<()>> = None;
            let mut deferred = VecDeque::new();
            loop {
                let job = if let Some(run) = &importing {
                    if run.is_finished() {
                        if importing.take().unwrap().join().is_err() {
                            crate::diagnostic!("导入线程异常退出");
                        }
                        active.current.lock().unwrap().take();
                        p[WorkClass::Import as usize].fetch_sub(1, Ordering::Relaxed);
                        continue;
                    }
                    deferred.extend(rx.try_iter().take(16));
                    let Some(job) = between_imports(&mut deferred) else {
                        if let Ok(job) = rx.recv_timeout(Duration::from_millis(15)) {
                            deferred.push_back(job);
                        }
                        continue;
                    };
                    job
                } else if let Some(job) = deferred.pop_front() {
                    job
                } else if let Some(deadline) = expires {
                    let now = Instant::now();
                    if now >= deadline {
                        maps = Default::default();
                        expires = None;
                        continue;
                    }
                    match rx.recv_timeout(deadline - now) {
                        Ok(job) => job,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(_) => break,
                    }
                } else if let Ok(job) = rx.recv() {
                    job
                } else {
                    break;
                };

                let class = job.work_class();
                if closing.load(Ordering::Relaxed)
                    && matches!(job, Job::Load(..) | Job::Thumbnail(..))
                {
                    p[class.unwrap() as usize].fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                let save = |generation, origin, pixels, turns, mirror| {
                    let photo = if origin == PhotoOrigin::Whiteboard {
                        crate::whiteboard::check_available().and_then(|()| {
                            store.save_photo_after_confirmation(pixels, turns, mirror, |path| {
                                crate::whiteboard::send_and_return(&[path.to_path_buf()])
                            })
                        })
                    } else {
                        store.save_photo(pixels, turns, mirror)
                    };
                    Some(WorkResult::Photo(generation, origin, photo))
                };
                let result = match job {
                    Job::Save(generation, origin, pixels, turns, mirror) => {
                        save(generation, origin, pixels, turns, mirror)
                    }
                    Job::Still(generation, origin, mut photo, mode, backup, turns, mirror) => {
                        let settings = store.settings();
                        if settings.auto_denoise {
                            crate::denoise::spatial(&mut photo);
                        }
                        // 独立单帧没有上一帧曝光，无需计算和保存抑闪历史。
                        let mut options = settings.enhancement;
                        options.flicker = false;
                        if options.enabled {
                            crate::enhance::Processor::default().apply(
                                &mut photo.data,
                                photo.width as usize,
                                options,
                            );
                        }
                        // 高清照片只做一次独立矫正，随后复用普通拍照的旋转、镜像和白板确认流程。
                        let pixels = maps.correct(photo, mode).unwrap_or_else(|| {
                            crate::diagnostic!("高清校正不可用，保存快门时的预览");
                            backup
                        });
                        expires = Some(Instant::now() + Duration::from_secs(15));
                        save(generation, origin, pixels, turns, mirror)
                    }
                    Job::Import(generation, paths) => {
                        if closing.load(Ordering::Relaxed) || active.expired(generation) {
                            p[WorkClass::Import as usize].fetch_sub(1, Ordering::Relaxed);
                            continue;
                        }
                        let (store, stop, results, report) =
                            (store.clone(), closing.clone(), out.clone(), active.clone());
                        importing = Some(thread::spawn(move || {
                            let _mf = crate::mf::MfThread::init().ok();
                            report.begin(generation, &paths, &stop);
                            let mut run = ImportRun::new(generation, paths);
                            let copy_report = report.clone();
                            let copy_stop = stop.clone();
                            crate::storage::with_copy_progress(
                                move |bytes| {
                                    !copy_stop.load(Ordering::Relaxed) && copy_report.update(bytes)
                                },
                                || {
                                    while !run.advance(&store, &stop, &results, view, &report) {}
                                },
                            );
                        }));
                        continue;
                    }
                    Job::Load(generation, photo) => Some(WorkResult::Loaded(
                        generation,
                        photo.id,
                        photo.load(false).map(frame_of),
                    )),
                    Job::Thumbnail(generation, photo) => Some(WorkResult::Thumbnail(
                        generation,
                        photo.id,
                        photo.load(true).map(frame_of),
                    )),
                    Job::Delete(generation, id) => {
                        Some(WorkResult::Deleted(generation, id, store.delete_photo(id)))
                    }
                    Job::ForgetRemoved(generation, removed) => {
                        let result = store.forget_removed_photos(&removed);
                        if let Err(error) = &result {
                            crate::diagnostic!("forget removed photos: {error}");
                        }
                        Some(WorkResult::Forgotten(generation, removed, result))
                    }
                    Job::Export(generation, from, to) => Some(WorkResult::Notice(
                        generation,
                        match from.export(&to) {
                            Ok(text) => text.into(),
                            Err(e) => format!("导出失败：{e}"),
                        },
                    )),
                    Job::Send(generation, photo) => {
                        Some(WorkResult::WhiteboardSent(generation, photo.send()))
                    }
                    Job::MaintainRegistry => {
                        if let Err(e) = store.maintain_registry() {
                            crate::diagnostic!("photo retention: {e}");
                        }
                        None
                    }
                    Job::SaveSettings(generation, change) => {
                        // 使用实际落盘的上一版。单项失败不会覆盖随后写入的其他设置。
                        let mut settings = store.settings();
                        let written = if change.apply(&mut settings) {
                            store.save_settings(settings)
                        } else {
                            Ok(())
                        };
                        if let Err(error) = &written {
                            crate::diagnostic!("{}：{error}", change.failure());
                        }
                        Some(WorkResult::SettingsWritten(generation, written))
                    }
                    Job::SaveUploadCache(cache) => {
                        store.save_cached_upload(&cache);
                        None
                    }
                    Job::LogPerformance(line) => {
                        crate::diagnostic!("{line}");
                        None
                    }
                    Job::Quit => break,
                };
                if let Some(class) = class
                    && !matches!(class, WorkClass::Load | WorkClass::Thumbnail)
                {
                    p[class as usize].fetch_sub(1, Ordering::Relaxed);
                }
                if let Some(r) = result {
                    let _ = out.send(r);
                    view.post(WM_APP_WORK);
                }
            }
        });
        Self {
            loads,
            _pdf: pdf,
            progress,
            tx,
            rx: results,
            pending,
            closing: stop,
            recovery_tx,
            snapshot_cost,
            thread: Some(thread),
            recovery_thread: Some(recovery_thread),
        }
    }
    /// How long to wait after the last recovery snapshot before the next.
    fn snapshot_interval(&self) -> Duration {
        snapshot_interval(Duration::from_micros(
            self.snapshot_cost.load(Ordering::Relaxed),
        ))
    }
    fn queue_snapshot(&self, saved: SavedSession, generation: u64, revision: u64) -> bool {
        self.recovery_tx
            .send(RecoveryJob::Snapshot(
                Box::new(saved),
                SnapshotReply::Notify {
                    generation,
                    revision,
                },
            ))
            .is_ok()
    }
    fn finish_session(&self) {
        if !self.closing.load(Ordering::Relaxed) {
            let _ = self.recovery_tx.send(RecoveryJob::Finish);
            let _ = self.tx.send(Job::MaintainRegistry);
        }
    }
    fn submit(&self, job: Job) -> bool {
        if self.closing.load(Ordering::Relaxed) {
            return false;
        }
        let Some(class) = job.work_class() else {
            return self.tx.send(job).is_ok();
        };
        // 加载只占用自己的名额。扫描结果也有独立容量，不会被连续拍照挤掉。
        let pending = &self.pending[class as usize];
        if pending
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < class.limit()).then_some(count + 1)
            })
            .is_err()
        {
            return false;
        }
        let sender = self.loads.as_ref().map(|l| l.sender(&self.tx, class));
        if sender.as_ref().unwrap_or(&self.tx).send(job).is_err() {
            pending.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    #[cfg(test)]
    fn next_result(&self) -> WorkResult {
        let result = self
            .rx
            .recv_timeout(Duration::from_secs(30))
            .expect("未收到后台任务结果");
        self.receive(result)
    }

    fn receive(&self, result: WorkResult) -> WorkResult {
        // 加载名额一直占用到界面取走结果，避免待绘制的大图堆积。
        let class = match result {
            WorkResult::Loaded(..) => WorkClass::Load,
            WorkResult::Thumbnail(..) => WorkClass::Thumbnail,
            _ => return result,
        };
        self.pending[class as usize].fetch_sub(1, Ordering::Relaxed);
        result
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Job::Quit);
        let _ = self.recovery_tx.send(RecoveryJob::Quit);
        if let Some(t) = self.recovery_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 同帧书写和擦除分别统计，各自只保留尚未呈现的最早采样时间（QPC 毫秒）。
#[derive(Default)]
struct PendingSamples {
    ink: Option<f64>,
    eraser: Option<f64>,
}

impl PendingSamples {
    fn note(&mut self, role: Option<Role>, time: f64) {
        let earliest = match role {
            Some(Role::Ink) => &mut self.ink,
            Some(Role::Erase(_)) => &mut self.eraser,
            _ => return,
        };
        *earliest = Some(earliest.map_or(time, |at| at.min(time)));
    }

    fn presented(&mut self, clock: impl FnOnce() -> f64) -> (Option<Duration>, Option<Duration>) {
        let samples = std::mem::take(self);
        if samples.ink.is_none() && samples.eraser.is_none() {
            return (None, None);
        }
        let now = clock();
        let elapsed = |at| Duration::try_from_secs_f64((now - at) / 1000.0).ok();
        (
            samples.ink.and_then(elapsed),
            samples.eraser.and_then(elapsed),
        )
    }
}

struct PendingPhoto {
    device: Arc<crate::device_control::LightState>,
    reply: std::sync::mpsc::Receiver<Shot>,
    at: Instant,
    backup: Option<Pixels>,
    notified: bool,
    origin: PhotoOrigin,
    turns: u8,
    mirror: bool,
}

struct Ui {
    handle: ViewHandle,
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    renderer: Renderer,
    current: Option<LiveFrame>,
    visible: bool,
    camera_session: usize,
    model: Model,
    whiteboard_busy: bool,
    pending_photo: Option<PendingPhoto>,
    boundary: Option<Arc<AtomicBool>>,
    panel_timer_running: bool,
    session: Session,
    store: Store,
    reading: ReadingHistory,
    worker: Worker,
    photos: Vec<SavedPhoto>,
    images: BTreeMap<u64, Frame>,
    thumbnails: BTreeMap<u64, Frame>,
    loading: BTreeSet<u64>,
    loading_thumbnails: BTreeSet<u64>,
    failed_images: BTreeSet<u64>,
    failed_thumbnails: BTreeSet<u64>,
    generation: u64,
    initial_recovery: Option<Recovery<SavedSession>>,
    /// Contacts on the pictures: writing, erasing and gestures.
    touches: Touches,
    /// The pointer pressing the toolbar or a menu; one at a time.
    overlay: Option<u32>,
    /// A comparison cell being dragged to another place.
    drag: Option<(u64, Area, bool)>,
    /// The pointer dragging it, and where it is.
    dragging: Option<(u32, Point)>,
    /// The smallest touch taken for a palm, in window pixels, where the
    /// screen's physical size is known.
    palm: Option<(f32, f32)>,
    /// The screen's width in pixels.
    screen_width: f32,
    /// How many times a second the screen showing the window refreshes.
    refresh_hz: Option<f32>,
    /// The last frame showed a guess of where a pen tip is going.
    guessing: bool,
    /// How long a frame takes to draw, from its input to its present, as the
    /// longest of late (fading).
    frame_cost: Duration,
    /// A camera frame arrived since the last render and must be uploaded.
    upload: bool,
    minimized: bool,
    preview_suspended: bool,
    /// When the frame waiting for upload arrived.
    frame_at: Option<Instant>,
    pending_samples: PendingSamples,
    /// How long the live picture takes from arrival to the screen.
    perf: crate::perf::Meter,
    snapshot: SnapshotState,
    pending_settings: VecDeque<SettingChange>,
    countdown: Option<(Instant, u8)>,
    /// When the visible window last started without any SC06 (NoCameraPromote timer).
    no_camera_since: Option<Instant>,
    /// 画面锁定: keep showing the current live frame.
    frozen: bool,
    /// Camera settings last sent, shown by the forms. Kept here because the
    /// Model is rebuilt whenever the window hides.
    auto_brightness: bool,
    picture: crate::ui::PictureKind,
    focus_pending: bool,
    /// The video page shown and its player; dropped when the page is left.
    player: Option<(u64, crate::video::Player)>,
    /// Ends of the playing video already handled.
    player_ends: u32,
    playback_retry: PlaybackRetry,
    /// 有条目表示已切换到播放帧，None 表示封面尚未到达或已在最小化时释放。
    posters: BTreeMap<u64, Option<Frame>>,
    /// Pictures whose pixels changed since the last render (video frames).
    fresh: BTreeSet<u64>,
    /// When the bar's time and progress last refreshed.
    media_refreshed: Instant,
    /// The pointer pressing the video controls.
    media_pointer: Option<u32>,
    /// 自动扫描, while it runs.
    scan: Option<scan::Scan>,
    /// The scan's image thread, started with the first scan.
    scan_worker: Option<crate::doc_scan::worker::Worker>,
    /// Numbers the scans, so that late answers of an old one are dropped.
    scan_ticket: u64,
}

struct ModalRecovery {
    saved: Option<SavedSession>,
    tx: Sender<RecoveryJob>,
    closing: Arc<AtomicBool>,
}
/// 每次进入视频页，首次失败允许自动重开一次。
#[derive(Clone, Copy)]
enum PlaybackRetry {
    Available,
    Scheduled { at: Instant, resume: bool },
    Opening { resume: bool },
    Used,
}

thread_local! {
    static MODAL_RECOVERY: RefCell<Option<ModalRecovery>> = const { RefCell::new(None) };
}
fn session_ending() {
    // 原生对话框在 Ui 仍被借用时处理关机消息，使用进入对话框前的版本。
    if let Some(recovery) = MODAL_RECOVERY.with(|state| state.borrow_mut().take()) {
        recovery.closing.store(true, Ordering::Relaxed);
        if let Some(saved) = recovery.saved
            && let Err(e) = flush_snapshot(&recovery.tx, saved, SHUTDOWN_SNAPSHOT_WAIT)
        {
            crate::diagnostic!("shutdown recovery: {e}");
        }
    } else {
        with_ui(|ui| ui.session_ending());
    }
}
thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static DEFERRED_LIFECYCLE: RefCell<VecDeque<(u32, WPARAM, LPARAM)>> =
        const { RefCell::new(VecDeque::new()) };
}
// STA 的初始化计数属于窗口线程，不能把释放职责移交给其他线程。
struct ComApartment(std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
fn with_ui(f: impl FnOnce(&mut Ui)) {
    UI.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut()
            && let Some(ui) = g.as_mut()
        {
            f(ui);
        }
    });
}
fn ui_main(inbox: Sender<Msg>, shared: Arc<Shared>, ready: Sender<Result<isize>>) {
    // The native folder dialog runs in the UI thread's STA.
    let _com = match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() } {
        Ok(()) => ComApartment(std::marker::PhantomData),
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    crate::win_compat::enable_dpi_awareness();
    let hwnd = match unsafe { create_window() } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    unsafe { touch_setup(hwnd) };
    let store = match Store::open() {
        Ok(s) => s,
        Err(e) => {
            unsafe {
                message(hwnd, &format!("无法打开照片存储：{e}"));
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready.send(Err(E_FAIL.into()));
            return;
        }
    };
    let recovery = store
        .load_recovery_record::<SavedSession>()
        .unwrap_or_else(|e| {
            crate::diagnostic!("recovery ignored: {e}");
            None
        });
    let settings = store.settings();
    let mut model = Model::new(crate::theme::Metrics::scaled(
        crate::win_compat::window_dpi(hwnd),
    ));
    model.storage_path = settings.photo_dir.display().to_string();
    model.retention_enabled = settings.retention_days.is_some();
    model.retention_days = settings.retention_days.unwrap_or(180).min(u16::MAX as u32) as u16;
    model.prefer_high_frame_rate = settings.prefer_high_frame_rate;
    model.appearance = settings.appearance;
    model.prediction = settings.prediction;
    let (w, h) = client_size(hwnd);
    model.resize(w as f32, h as f32);
    let renderer = Renderer::Gdi { retry_at: None };
    let worker = Worker::spawn(store.clone(), ViewHandle(hwnd.0 as isize));
    UI.with(|c| {
        *c.borrow_mut() = Some(Ui {
            handle: ViewHandle(hwnd.0 as isize),
            inbox,
            shared,
            renderer,
            current: None,
            visible: false,
            model,
            whiteboard_busy: false,
            pending_photo: None,
            boundary: None,
            panel_timer_running: false,
            session: Session::new(),
            reading: ReadingHistory::load(store.data_dir()),
            store,
            worker,
            photos: vec![],
            images: BTreeMap::new(),
            thumbnails: BTreeMap::new(),
            loading: BTreeSet::new(),
            loading_thumbnails: BTreeSet::new(),
            failed_images: BTreeSet::new(),
            failed_thumbnails: BTreeSet::new(),
            camera_session: 0,
            generation: 1,
            initial_recovery: recovery,
            touches: Touches::default(),
            overlay: None,
            drag: None,
            dragging: None,
            palm: None,
            screen_width: 1920.0,
            refresh_hz: None,
            guessing: false,
            frame_cost: FRAME_COST,
            upload: false,
            minimized: false,
            preview_suspended: false,
            frame_at: None,
            pending_samples: PendingSamples::default(),
            perf: crate::perf::Meter::new("window"),
            snapshot: SnapshotState::new(),
            pending_settings: VecDeque::new(),
            countdown: None,
            no_camera_since: None,
            frozen: false,
            auto_brightness: true,
            picture: crate::ui::PictureKind::Image,
            focus_pending: false,
            player: None,
            player_ends: 0,
            playback_retry: PlaybackRetry::Available,
            posters: BTreeMap::new(),
            fresh: BTreeSet::new(),
            media_refreshed: Instant::now(),
            media_pointer: None,
            scan: None,
            scan_worker: None,
            scan_ticket: 0,
        })
    });
    let notify = unsafe { register_device_notification(hwnd) };
    let _ = ready.send(Ok(hwnd.0 as isize));
    unsafe {
        let mut msg = MSG::default();
        'messages: while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if !import_window::translate(&msg) && !settings_window::translate(&msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // 模态对话框退出且外层分发返回后，再按原顺序执行窗口操作。
            while let Some((message, wp, lp)) =
                DEFERRED_LIFECYCLE.with(|pending| pending.borrow_mut().pop_front())
            {
                window_message(hwnd, message, wp, lp);
                if message == WM_APP_QUIT {
                    break 'messages;
                }
            }
        }
        if let Ok(n) = notify {
            let _ = UnregisterDeviceNotification(n);
        }
    }
    UI.with(|c| c.borrow_mut().take());
}
/// Touch and pen go to the ink without Windows drawing its own feedback over
/// them or turning a held finger into a right click, and swipes in from the
/// screen edge do not open the system panels while the window covers it.
unsafe fn touch_setup(hwnd: HWND) {
    use windows::Win32::UI::Controls::*;
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyStore, SHGetPropertyStoreForWindow,
    };
    type SetFeedback =
        unsafe extern "system" fn(HWND, FEEDBACK_TYPE, u32, u32, *const core::ffi::c_void) -> BOOL;

    unsafe {
        if let Some(proc) =
            crate::win_compat::user32_proc(windows::core::s!("SetWindowFeedbackSetting"))
        {
            // 签名与 user32 的 SetWindowFeedbackSetting 一致，Win7 跳过此设置。
            let set_feedback =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, SetFeedback>(proc);
            let off = BOOL(0);
            for kind in [
                FEEDBACK_TOUCH_CONTACTVISUALIZATION,
                FEEDBACK_PEN_BARRELVISUALIZATION,
                FEEDBACK_PEN_TAP,
                FEEDBACK_PEN_DOUBLETAP,
                FEEDBACK_PEN_PRESSANDHOLD,
                FEEDBACK_PEN_RIGHTTAP,
                FEEDBACK_TOUCH_TAP,
                FEEDBACK_TOUCH_DOUBLETAP,
                FEEDBACK_TOUCH_PRESSANDHOLD,
                FEEDBACK_TOUCH_RIGHTTAP,
                FEEDBACK_GESTURE_PRESSANDTAP,
            ] {
                let _ = set_feedback(
                    hwnd,
                    kind,
                    0,
                    size_of::<BOOL>() as u32,
                    (&off as *const BOOL).cast(),
                );
            }
        }
        // PKEY_EdgeGesture_DisableTouchWhenFullscreen.
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
            let key = PROPERTYKEY {
                fmtid: GUID::from_u128(0x32ce38b2_2c9a_41b1_9bc5_b3784394aa44),
                pid: 2,
            };
            let on = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(true);
            let _ = store.SetValue(&key, &on);
        }
    }
}

/// The screen's width in pixels, and the smallest palm in them, from the
/// screen's size in mm as its EDID gives it; none when the monitor does not say.
fn screen_px(hwnd: HWND) -> (f32, Option<(f32, f32)>) {
    unsafe {
        let hdc = GetDC(Some(hwnd));
        let (mm, px) = (
            GetDeviceCaps(Some(hdc), HORZSIZE),
            GetDeviceCaps(Some(hdc), HORZRES),
        );
        ReleaseDC(Some(hwnd), hdc);
        let palm = (mm > 0 && px > 0).then(|| {
            let per_mm = px as f32 / mm as f32;
            (PALM_MM.0 * per_mm, PALM_MM.1 * per_mm)
        });
        (if px > 0 { px as f32 } else { 1920.0 }, palm)
    }
}

/// The eraser in pixels on a screen `width` pixels wide: the original's
/// EraserSettings.GetEraserSize, its size in DIP times the screen's width over
/// 1920, divided by 1.2.
fn eraser_px(width: f32) -> (f32, f32) {
    let k = width / 1920.0 / 1.2;
    (ERASER_DIP.0 * k, ERASER_DIP.1 * k)
}

unsafe fn create_window() -> Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // RT_GROUP_ICON 1, embedded by build.rs.
            hIcon: app_icon(instance, SM_CXICON),
            hIconSm: app_icon(instance, SM_CXSMICON),
            hbrBackground: CreateSolidBrush(gdi_color(crate::theme::VIDEO_BG)),
            lpszClassName: w!("EasiCamPresenter"),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EasiCamPresenter"),
            w!("视频展台"),
            WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
            100,
            100,
            1280,
            760,
            None,
            None,
            Some(instance),
            None,
        )
    }
}
/// How many times a second the screen showing `hwnd` refreshes.
fn refresh_hz(hwnd: HWND) -> Option<f32> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return None;
        }
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let name = windows::core::PCWSTR(info.szDevice.as_ptr());
        if !EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode).as_bool() {
            return None;
        }
        (mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency as f32)
    }
}

/// A borderless presenter covers the monitor including the taskbar area.
unsafe fn cover_monitor(hwnd: HWND) {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcMonitor;
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }
    }
}
unsafe fn register_device_notification(hwnd: HWND) -> Result<HDEVNOTIFY> {
    unsafe {
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            ..Default::default()
        };
        RegisterDeviceNotificationW(
            HANDLE(hwnd.0),
            &filter as *const _ as *const _,
            DEVICE_NOTIFY_WINDOW_HANDLE | DEVICE_NOTIFY_ALL_INTERFACE_CLASSES,
        )
    }
}
unsafe fn message(hwnd: HWND, text: &str) {
    unsafe {
        let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        MessageBoxW(
            Some(hwnd),
            windows::core::PCWSTR(text.as_ptr()),
            w!("视频展台"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(
        msg,
        WM_CLOSE | WM_APP_SHOW | WM_APP_RAISE | WM_APP_HIDE | WM_APP_QUIT
    ) && DEFERRED_LIFECYCLE.with(|pending| {
        let mut pending = pending.borrow_mut();
        if pending.is_empty() && UI.with(|ui| ui.try_borrow_mut().is_ok()) {
            return false;
        }
        pending.push_back((msg, wp, lp));
        true
    }) {
        return LRESULT(0);
    }
    unsafe { window_message(hwnd, msg, wp, lp) }
}

#[cfg(test)]
#[test]
fn modal_lifecycle_messages_preserve_order_and_session() {
    let hwnd = HWND::default();
    UI.with(|ui| {
        let _dialog = ui.borrow_mut();
        unsafe {
            wndproc(hwnd, WM_APP_HIDE, WPARAM(0), LPARAM(0));
            wndproc(hwnd, WM_APP_SHOW, WPARAM(42), LPARAM(0));
        }
    });
    // 外层循环分发前，后来到达的消息也排在队尾。
    unsafe {
        wndproc(hwnd, WM_APP_RAISE, WPARAM(0), LPARAM(0));
        wndproc(hwnd, WM_APP_QUIT, WPARAM(0), LPARAM(0));
    }
    let pending = DEFERRED_LIFECYCLE.with(|pending| {
        pending
            .borrow_mut()
            .drain(..)
            .map(|(msg, wp, _)| (msg, wp.0))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        pending,
        [
            (WM_APP_HIDE, 0),
            (WM_APP_SHOW, 42),
            (WM_APP_RAISE, 0),
            (WM_APP_QUIT, 0),
        ]
    );
}

unsafe fn window_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                with_ui(|ui| ui.send(Event::Hide));
                LRESULT(0)
            }
            WM_APP_SHOW | WM_APP_RAISE => {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                cover_monitor(hwnd);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(import_window::handle().unwrap_or(hwnd));
                with_ui(|ui| {
                    let from_whiteboard = lp.0 != 0;
                    let changed = ui.model.from_whiteboard != from_whiteboard;
                    ui.model.from_whiteboard = from_whiteboard;
                    if msg == WM_APP_SHOW {
                        ui.show(hwnd, wp.0);
                    } else if changed {
                        ui.model.clamp_sidebar_scroll();
                        ui.ensure_images();
                        ui.invalidate(hwnd);
                    }
                });
                LRESULT(0)
            }
            WM_APP_HIDE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
                with_ui(|ui| ui.hidden(hwnd));
                LRESULT(0)
            }
            WM_APP_FRAME => {
                with_ui(|ui| ui.take_frame(hwnd));
                LRESULT(0)
            }
            WM_APP_DEVICE => {
                with_ui(|ui| {
                    ui.scan_check_device(hwnd);
                    ui.device_status();
                    ui.invalidate(hwnd);
                });
                LRESULT(0)
            }
            WM_APP_FOCUS => {
                with_ui(|ui| {
                    ui.focus_pending = false;
                    ui.sync_settings_window();
                });
                LRESULT(0)
            }
            import_window::MESSAGE => {
                if let Some(paths) = import_window::take_selection() {
                    with_ui(|ui| {
                        if ui.visible && !ui.worker.submit(Job::Import(ui.generation, paths)) {
                            ui.toast(hwnd, "暂时无法导入，请稍后重试");
                        }
                    });
                }
                LRESULT(0)
            }
            settings_window::MESSAGE => {
                for action in settings_window::take_actions() {
                    with_ui(|ui| {
                        if !ui.visible || !settings_window::is_open() {
                            return;
                        }
                        match action {
                            settings_window::Action::Command(command) => ui.command(hwnd, command),
                            settings_window::Action::Focus(command) => ui.change_focus(command),
                            settings_window::Action::FocusSetting(change) => {
                                ui.save_setting(hwnd, SettingChange::Focus(change));
                                ui.sync_settings_window();
                            }
                            settings_window::Action::Calibration(action) => {
                                ui.calibration_action(hwnd, action)
                            }
                            settings_window::Action::Prediction(value) => {
                                ui.save_setting(hwnd, SettingChange::Prediction(value));
                                ui.sync_settings();
                                ui.invalidate(hwnd);
                            }
                            settings_window::Action::Enhance(f, on) => {
                                ui.save_setting(hwnd, SettingChange::Enhance(f, on));
                                ui.sync_settings_window();
                            }
                            settings_window::Action::SteadyInk(on) => {
                                ui.save_setting(hwnd, SettingChange::SteadyInk(on));
                                ui.sync_settings();
                            }
                            settings_window::Action::InkPressure(strength) => {
                                ui.save_setting(hwnd, SettingChange::InkPressure(strength));
                                ui.sync_settings();
                            }
                        }
                    });
                }
                LRESULT(0)
            }
            WM_APP_WORK => {
                with_ui(|ui| ui.work_results(hwnd));
                LRESULT(0)
            }
            WM_APP_KEYS => {
                with_ui(|ui| ui.physical_keys(hwnd));
                LRESULT(0)
            }
            WM_APP_VIDEO => {
                with_ui(|ui| ui.video_ready(hwnd));
                LRESULT(0)
            }
            WM_APP_SCAN => {
                with_ui(|ui| ui.scan_results(hwnd));
                LRESULT(0)
            }
            WM_APP_QUIT => {
                with_ui(|ui| {
                    if ui.visible {
                        ui.hidden(hwnd);
                    }
                });
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_ENDSESSION => {
                if wp.0 != 0 {
                    session_ending();
                }
                LRESULT(0)
            }
            WM_SIZE => {
                if wp.0 as u32 == SIZE_MINIMIZED {
                    with_ui(|ui| ui.minimize());
                } else {
                    with_ui(|ui| ui.resize(hwnd));
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                cover_monitor(hwnd);
                with_ui(|ui| {
                    ui.model.metrics = crate::theme::Metrics::scaled((wp.0 & 0xffff) as u32);
                    ui.resize(hwnd);
                });
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                DEVICE_RECTS.with(|d| d.borrow_mut().clear());
                if !IsIconic(hwnd).as_bool() {
                    cover_monitor(hwnd);
                    with_ui(|ui| ui.resize(hwnd));
                }
                LRESULT(0)
            }
            WM_PAINT => {
                // Wait until the swap chain takes a frame without queueing, and
                // then until just before the screen's next refresh, then handle
                // the input that arrived meanwhile: the frame drawn next carries
                // the newest pen points and still makes that refresh.
                let swap_deadline = Instant::now() + SWAP_WAIT_MAX;
                wait_for_swap(hwnd, swap_deadline);
                let mut start = None;
                with_ui(|ui| start = ui.frame_start());
                if let Some(at) = start {
                    wait_handling_input(hwnd, at);
                }
                let started = Instant::now();
                pump_input(hwnd, None);
                // 输入处理也可能新建或销毁交换链。
                wait_for_swap(hwnd, swap_deadline);
                if !IsWindow(Some(hwnd)).as_bool() {
                    return LRESULT(0);
                }
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut camera_upload = false;
                with_ui(|ui| {
                    camera_upload = ui.upload;
                    ui.paint(hwnd, hdc);
                });
                let _ = EndPaint(hwnd, &ps);
                with_ui(|ui| {
                    if !camera_upload {
                        ui.drawn(started.elapsed());
                    }
                    // A guess of the pen tip goes once the pen is still: look
                    // again next frame.
                    if ui.guessing {
                        ui.invalidate(hwnd);
                    }
                });
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE => {
                // Win7 通过系统合成的鼠标消息接收触控和笔输入。
                // 能读取 WM_POINTER 时才过滤同一接触点合成的鼠标消息。
                let from_pointer = (GetMessageExtraInfo().0 as usize & 0xffffff00) == 0xff515700;
                if !(from_pointer && PointerApi::get().is_some()) {
                    let p = Point {
                        x: lp.0 as i16 as f32,
                        y: (lp.0 >> 16) as i16 as f32,
                    };
                    let sample = |point: Point, time: f64| Sample {
                        point,
                        time,
                        ..Default::default()
                    };
                    let now = GetMessageTime() as u32 as f64;
                    with_ui(|ui| match msg {
                        WM_LBUTTONDOWN => {
                            SetCapture(hwnd);
                            mouse_trail(hwnd, lp, false);
                            ui.pointer_down(hwnd, 0, Device::Mouse, sample(p, now));
                        }
                        WM_LBUTTONUP => {
                            ui.pointer_up(hwnd, 0, sample(p, now), false);
                            let _ = ReleaseCapture();
                        }
                        // While a button is down, replay the moves Windows merged.
                        _ if ui.pressed(0) => {
                            let samples: Vec<_> = mouse_trail(hwnd, lp, true)
                                .into_iter()
                                .map(|(p, ms)| sample(p, ms))
                                .collect();
                            ui.pointer_moves(hwnd, 0, &samples);
                        }
                        _ => ui.pointer_move(hwnd, 0, sample(p, now)),
                    });
                }
                LRESULT(0)
            }
            WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
                let Some(api) = PointerApi::get() else {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                };
                let id = (wp.0 & 0xffff) as u32;
                if let Some((device, samples, flags)) =
                    pointer_samples(api, hwnd, id, msg == WM_POINTERUPDATE)
                {
                    let canceled = flags.0 & POINTER_FLAG_CANCELED.0 != 0;
                    let last = *samples.last().expect("at least the current sample");
                    with_ui(|ui| {
                        let previous_role = ui.touches.role(id);
                        match msg {
                            WM_POINTERDOWN => ui.pointer_down(hwnd, id, device, last),
                            WM_POINTERUP => ui.pointer_up(hwnd, id, last, canceled),
                            // A contact the digitizer gives up on may say so on
                            // an update rather than on lifting.
                            _ if canceled => ui.pointer_up(hwnd, id, last, true),
                            _ => ui.pointer_moves(hwnd, id, &samples),
                        }
                        if !canceled && ui.shared.logging_enabled() {
                            // 抬起后触点已移除。移动时取处理后的角色，包含刚识别的手掌。
                            let role = if msg == WM_POINTERUP {
                                previous_role
                            } else {
                                ui.touches.role(id)
                            };
                            ui.pending_samples.note(role, samples[0].time);
                        }
                    });
                }
                LRESULT(0)
            }
            WM_POINTERCAPTURECHANGED => {
                let id = (wp.0 & 0xffff) as u32;
                with_ui(|ui| ui.pointer_cancel(hwnd, id));
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                with_ui(|ui| ui.pointer_cancel(hwnd, 0));
                LRESULT(0)
            }
            WM_POINTERDEVICECHANGE => {
                DEVICE_RECTS.with(|d| d.borrow_mut().clear());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_TABLET_QUERYSYSTEMGESTURESTATUS => LRESULT(TABLET_GESTURES_OFF),
            WM_KEYDOWN => {
                let mut closed = false;
                with_ui(|ui| {
                    if let Some(cmd) = ui.model.pdf_keyboard(wp.0) {
                        if let Some(cmd) = cmd {
                            ui.command(hwnd, cmd);
                            ui.snapshot.changed();
                            ui.sync_model();
                            ui.ensure_images();
                        }
                        ui.invalidate(hwnd);
                        closed = true;
                        return;
                    }
                    closed = wp.0 == usize::from(VK_ESCAPE.0) && ui.model.close_info_dialog();
                    if closed {
                        ui.overlay = None;
                        ui.invalidate(hwnd);
                    }
                });
                if closed {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wp, lp)
                }
            }
            WM_MOUSEWHEEL => {
                // 滚轮在侧栏上滚动列表，在画面上进行缩放。
                let mut at = POINT {
                    x: lp.0 as i16 as i32,
                    y: (lp.0 >> 16) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut at);
                with_ui(|ui| {
                    if ui.model.info_dialog_open()
                        || ui.model.scan_dialog_open()
                        || ui.scan.is_some()
                        || ui.countdown.is_some()
                    {
                        return;
                    }
                    let delta = (wp.0 >> 16) as i16 as i32;
                    if ui.model.over_sidebar(at.x as f32, at.y as f32) {
                        if ui.model.scroll(delta) {
                            ui.ensure_images();
                        }
                    } else {
                        // 以指针所在位置为中心缩放画面。
                        let at = Point {
                            x: at.x as f32,
                            y: at.y as f32,
                        };
                        let factor = if delta > 0 { 1.14 } else { 1.0 / 1.14 };
                        if let Some((id, _, rect)) = ui.picture_at(at)
                            && let Some(i) = ui.session.instance_mut(id)
                        {
                            crate::touch::zoom_about(&mut i.transform, rect, at, at, factor);
                        }
                        ui.snapshot.changed();
                    }
                    ui.invalidate(hwnd);
                });
                LRESULT(0)
            }
            WM_TIMER => {
                with_ui(|ui| {
                    if wp.0 == TOAST_TIMER {
                        ui.model.clear_toast();
                        let _ = KillTimer(Some(hwnd), TOAST_TIMER);
                        ui.invalidate(hwnd);
                    } else if wp.0 == PANEL_TIMER {
                        ui.panel_animation_tick(hwnd);
                    } else if wp.0 == SCAN_TIMER {
                        ui.scan_tick(hwnd);
                    } else {
                        ui.tick(hwnd);
                    }
                });
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                if wp.0 as u32 == PBT_APMSUSPEND {
                    with_ui(|ui| {
                        if let Some(camera) = ui.shared.link.lock().unwrap().as_ref() {
                            ui.send(Event::DeviceLost(camera.epoch));
                        }
                    });
                } else if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC {
                    with_ui(|ui| ui.send(Event::RetryTimer));
                }
                LRESULT(1)
            }
            WM_DEVICECHANGE => {
                if let Some((event, name, class)) = device_change(wp, lp) {
                    with_ui(|ui| ui.device_change(event, &name, class));
                }
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
unsafe fn device_change(wp: WPARAM, lp: LPARAM) -> Option<(u32, String, GUID)> {
    unsafe {
        let event = wp.0 as u32;
        if (event != DBT_DEVICEARRIVAL && event != DBT_DEVICEREMOVECOMPLETE) || lp.0 == 0 {
            return None;
        }
        // Windows 保证消息派发期间通知头及其声明的负载有效。只复制固定头，
        // 后续字段都从原始消息指针读取，不对变长结构或尾部数组建立引用。
        let base = lp.0 as *const u8;
        let hdr = base.cast::<DEV_BROADCAST_HDR>().read_unaligned();
        if hdr.dbch_devicetype != DBT_DEVTYP_DEVICEINTERFACE {
            return None;
        }
        let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
        let name = crate::device_path::broadcast(base, hdr.dbch_size as usize, offset)?;
        // 名称已通过长度校验，位于它之前的 GUID 也完整存在。
        let class = base
            .add(std::mem::offset_of!(
                DEV_BROADCAST_DEVICEINTERFACE_W,
                dbcc_classguid
            ))
            .cast::<GUID>()
            .read_unaligned();
        Some((event, name, class))
    }
}
#[test]
fn device_notifications_check_the_variable_length_name() {
    let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
    let class = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_classguid);
    let mut message = vec![0u8; offset];
    let name = r"USB#VID_1FF7&PID_0F51#展台";
    message.extend(name.encode_utf16().chain([0]).flat_map(u16::to_ne_bytes));
    let size = message.len() as u32;
    message[4..8].copy_from_slice(&DBT_DEVTYP_DEVICEINTERFACE.0.to_ne_bytes());
    let expected = GUID::from_values(0x12345678, 0, 0, [0; 8]);
    message[class..class + 4].copy_from_slice(&expected.data1.to_ne_bytes());
    let decode = |message: &mut [u8], len: u32| {
        message[..4].copy_from_slice(&len.to_ne_bytes());
        unsafe {
            device_change(
                WPARAM(DBT_DEVICEARRIVAL as usize),
                LPARAM(message.as_ptr() as isize),
            )
        }
    };
    assert_eq!(
        decode(&mut message, size),
        Some((DBT_DEVICEARRIVAL, name.to_owned(), expected))
    );
    for len in [
        size_of::<DEV_BROADCAST_HDR>() as u32,
        offset as u32,
        size - 2,
        size - 1,
    ] {
        assert_eq!(decode(&mut message, len), None);
    }
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (
        (r.right - r.left).max(0) as u32,
        (r.bottom - r.top).max(0) as u32,
    )
}
impl Ui {
    fn send(&self, event: Event) {
        let _ = self.inbox.send(Msg::Event(event));
    }
    fn invalidate(&self, hwnd: HWND) {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    fn toast(&mut self, hwnd: HWND, text: impl Into<String>) {
        self.model.show_toast(text);
        unsafe {
            SetTimer(Some(hwnd), TOAST_TIMER, 3500, None);
        }
        self.invalidate(hwnd);
    }
    fn control(&self, c: DeviceCommand) {
        if self.visible
            && let Some(tx) = self.shared.controls.lock().unwrap().as_ref()
        {
            let _ = tx.send((self.camera_session, c));
        }
    }
    /// What the 画面调节 popup shows after the camera reopens: opening applies
    /// 4419's start settings (auto exposure and focus, default picture).
    fn picture_reset(&mut self) {
        self.auto_brightness = true;
        self.picture = crate::ui::PictureKind::Image;
    }
    fn show(&mut self, hwnd: HWND, camera_session: usize) {
        if self.visible {
            return;
        }
        self.camera_session = camera_session;
        self.visible = true;
        self.minimized = false;
        self.preview_suspended = false;
        self.renderer = Renderer::create(hwnd, &self.store);
        crate::diagnostic!("renderer: {}", self.renderer.name());
        if let Some(saved) = self.initial_recovery.take() {
            let prompt = format!(
                "检测到今天未正常结束的展台会话。\n上次活动：{}\n\n是否恢复照片、批注和对比布局？\n选择“否”开始新会话。",
                saved.activity.strftime("%H:%M:%S")
            );
            let prompt: Vec<u16> = prompt.encode_utf16().chain(Some(0)).collect();
            let response = self.native_dialog(|| unsafe {
                MessageBoxW(
                    Some(hwnd),
                    windows::core::PCWSTR(prompt.as_ptr()),
                    w!("恢复上次会话"),
                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                )
            });
            if response == IDYES {
                self.session = saved.payload.session;
                let mut missing = 0;
                // 便携目录移动后快照中的绝对路径可能已指向别的副本，按登记 ID 恢复。
                let mut registered: BTreeMap<_, _> = self
                    .store
                    .list_photos()
                    .into_iter()
                    .map(|p| (p.id, p))
                    .collect();
                for photo in saved.payload.photos {
                    if let Some(current) = registered.remove(&photo.id) {
                        self.photos.push(current);
                    } else {
                        self.session.forget_pages(photo.id, photo.page_count());
                        missing += 1;
                    }
                }
                self.sync_photo_rows();
                if missing > 0 {
                    self.toast(hwnd, format!("已跳过 {missing} 个被外部删除的文件"));
                }
                self.ensure_images();
            } else {
                self.worker.finish_session();
            }
        }
        self.no_camera_since = None;
        self.sync_model();
        self.device_status();
        self.snapshot.changed();
        unsafe {
            SetTimer(Some(hwnd), UI_TIMER, 100, None);
        }
        self.invalidate(hwnd);
    }
    fn saved_session(&self) -> SavedSession {
        SavedSession {
            session: self.session.clone(),
            photos: self.photos.clone(),
        }
    }
    fn native_dialog<T>(&self, open: impl FnOnce() -> T) -> T {
        let recovery = ModalRecovery {
            saved: self.snapshot.is_dirty().then(|| self.saved_session()),
            tx: self.worker.recovery_tx.clone(),
            closing: self.worker.closing.clone(),
        };
        MODAL_RECOVERY.with(|state| *state.borrow_mut() = Some(recovery));
        let result = open();
        MODAL_RECOVERY.with(|state| state.borrow_mut().take());
        result
    }
    /// 关机或注销时，直接等最新版本落盘，即使它仍在普通快照队列中。
    fn session_ending(&mut self) {
        let already_ending = self.worker.closing.swap(true, Ordering::Relaxed);
        if !already_ending && self.visible && self.snapshot.is_dirty() {
            match flush_snapshot(
                &self.worker.recovery_tx,
                self.saved_session(),
                SHUTDOWN_SNAPSHOT_WAIT,
            ) {
                Ok(()) => {
                    self.snapshot.saved_revision = self.snapshot.revision;
                    self.snapshot.pending = None;
                }
                Err(e) => crate::diagnostic!("shutdown recovery: {e}"),
            }
        }
    }
    fn hidden(&mut self, hwnd: HWND) {
        import_window::close();
        settings_window::close();
        self.focus_pending = false;
        self.exit_scan(hwnd);
        self.visible = false;
        self.minimized = false;
        self.preview_suspended = false;
        self.perf.set_enabled(false);
        self.frame_at = None;
        self.pending_samples = PendingSamples::default();
        // A held picture never outlives the window (it would look like a hang).
        self.frozen = false;
        self.touches = Touches::default();
        self.overlay = None;
        self.drag = None;
        self.dragging = None;
        self.countdown = None;
        self.current = None;
        self.shared.frame.lock().unwrap().take();
        self.worker.progress.end_session(self.generation);
        crate::pdf::trim();
        crate::video::trim_posters();
        self.photos.clear();
        self.images.clear();
        self.thumbnails.clear();
        self.loading.clear();
        self.loading_thumbnails.clear();
        self.failed_images.clear();
        self.failed_thumbnails.clear();
        self.player = None;
        self.posters.clear();
        self.fresh.clear();
        self.media_pointer = None;
        self.whiteboard_busy = false;
        self.pending_photo = None;
        self.boundary = None;
        self.session = Session::new();
        self.generation += 1;
        self.model = Model::new(self.model.metrics);
        let (w, h) = client_size(hwnd);
        self.model.resize(w as f32, h as f32);
        self.sync_model();
        // 窗口空闲时释放 GPU 缓冲和交换链。
        self.renderer = Renderer::Gdi { retry_at: None };
        self.snapshot = SnapshotState::new();
        self.worker.finish_session();
        self.panel_timer_running = false;
        unsafe {
            let _ = KillTimer(Some(hwnd), UI_TIMER);
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            let _ = KillTimer(Some(hwnd), PANEL_TIMER);
        }
    }
    fn forget_missing_photos(&mut self, removed: &HashSet<PathBuf>) {
        let mut ids = self.store.removed_photo_ids(removed);
        ids.extend(
            self.photos
                .iter()
                .filter(|p| removed.contains(&p.path))
                .map(|p| p.id),
        );
        if ids.is_empty() {
            return;
        }
        self.forget_photos(&ids);
        // Shell 已经删除文件。即使正在关闭，也要在 Quit 前处理登记，不能再发 Delete。
        if let Err(std::sync::mpsc::SendError(Job::ForgetRemoved(_, ids))) = self
            .worker
            .tx
            .send(Job::ForgetRemoved(self.generation, ids))
            && let Err(error) = self.store.forget_removed_photos(&ids)
        {
            crate::diagnostic!("forget removed photos after worker stopped: {error}");
        }
    }

    fn forget_photos(&mut self, ids: &HashSet<u64>) {
        let mut removed = Vec::new();
        self.photos.retain(|p| {
            if ids.contains(&p.id) {
                removed.push((p.id, p.page_count()));
                return false;
            }
            true
        });
        if removed.is_empty() {
            return;
        }
        self.sync_photo_rows();
        // 清理已打开的页和在途请求，不为整份长文档创建逐页记录。
        for &(id, count) in &removed {
            self.session.forget_pages(id, count);
        }
        let keep = |id: &u64| {
            !removed.iter().any(|&(base, count)| {
                id.checked_sub(base)
                    .is_some_and(|index| index < u64::from(count))
            })
        };
        self.images.retain(|id, _| keep(id));
        self.thumbnails.retain(|id, _| keep(id));
        self.loading.retain(keep);
        self.loading_thumbnails.retain(keep);
        self.posters.retain(|id, _| keep(id));
        self.fresh.retain(keep);
        self.failed_images.retain(keep);
        self.failed_thumbnails.retain(keep);
        self.sync_model();
        self.snapshot.changed();
    }

    fn append_photo(&mut self, photo: SavedPhoto) {
        if photo.pdf.is_some() {
            self.model
                .add_pdf(self.photos.len(), photo.id, photo.page_count());
        }
        self.model.append_row(photo_row(&photo));
        if let Some(page) = self.reading.page(&photo) {
            self.model.restore_pdf(self.photos.len(), page);
        }
        if let Some((id, duration)) = video_length(&photo) {
            self.model.video_durations.insert(id, duration);
        }
        self.photos.push(photo);
    }

    fn sync_photo_rows(&mut self) {
        self.model.photo_rows = self.photos.iter().map(photo_row).collect();
        self.model.sync_pdfs(
            self.photos
                .iter()
                .enumerate()
                .filter_map(|(row, p)| p.pdf.as_ref().map(|_| (row, p.id, p.page_count()))),
        );
        for (row, photo) in self.photos.iter().enumerate() {
            if let Some(page) = self.reading.page(photo) {
                self.model.restore_pdf(row, page);
            }
        }
        self.model.video_durations = self.photos.iter().filter_map(video_length).collect();
    }
    fn sync_model(&mut self) {
        self.model.selected_photo = match self.session.current().source {
            Source::Photo(id) => Some(id),
            _ => None,
        };
        self.model.compare = self.session.comparison_active;
        self.model.is_live = self.session.current().source == Source::Live;
        self.model.mirrored = self.session.current().transform.mirror;
        self.model.frozen = self.frozen;
        self.model.auto_brightness = self.auto_brightness;
        self.model.picture = self.picture;
        self.model.fullscreen = self.session.fullscreen_cell_id().is_some();
        self.model.add_enabled = self.session.comparison_active && self.session.cells().len() < 4;
        self.model.can_add_live = !self
            .session
            .cells()
            .iter()
            .any(|c| c.instance.source == Source::Live);
        self.sync_settings();
        self.model.clamp_sidebar_scroll();
        self.sync_media();
        self.sync_touch_regions();
    }
    fn sync_settings(&mut self) {
        let settings = self.effective_settings();
        self.model.retention_enabled = settings.retention_days.is_some();
        self.model.retention_days =
            settings.retention_days.unwrap_or(180).min(u16::MAX as u32) as u16;
        if let Some(active) = self.shared.link.lock().unwrap().as_ref() {
            let pref = settings.video_for(&active.path);
            self.model.prefer_high_frame_rate =
                camera::high_frame_rate_for(&active.path, pref.high);
            self.model.preferred_resolution = pref.resolution;
        }
        self.touches.steady_ink = settings.steady_ink;
        self.model.ink_pressure = settings.ink_pressure.min(100);
        self.model.appearance = settings.appearance;
        self.model.prediction = settings.prediction;
        self.model.storage_path = settings.photo_dir.display().to_string();
        if settings_window::is_open() {
            self.show_settings(&settings);
        }
    }
    fn sync_settings_window(&self) {
        if settings_window::is_open() {
            self.show_settings(&self.effective_settings());
        }
    }

    fn can_calibrate(&self, c: &OpenCamera) -> bool {
        self.model.is_live
            && !self.frozen
            && self.scan.is_none()
            && self.pending_photo.is_none()
            && !self.focus_pending
            && !c.measuring
            && self
                .current
                .as_ref()
                .is_some_and(|f| Arc::ptr_eq(&c.light, &f.device))
    }

    fn show_settings(&self, effective: &Settings) {
        let camera = self.shared.link.lock().unwrap().clone();
        let settings = &effective.software_focus;
        let available = camera.as_ref().is_some_and(|c| self.can_calibrate(c));
        let focus = settings_window::FocusDisplay {
            calibration_available: available,
            progress: camera.as_ref().map(|c| settings.progress(&c.profile_key)),
            desk_status: camera.as_ref().map_or("", |c| c.desk_status),
            desk_enabled: available
                && camera.as_ref().is_some_and(|c| c.can_correct)
                && !self
                    .pending_settings
                    .iter()
                    .any(|c| matches!(c, SettingChange::Desk(..))),
            desk_saved: camera
                .as_ref()
                .and_then(OpenCamera::desk_key)
                .is_some_and(|k| effective.desk_calibration.contains_key(k)),
            state: camera.as_ref().and_then(|camera| camera.focus),
            failed: camera.as_ref().is_some_and(|camera| camera.focus_error),
            pending: self.focus_pending,
            experimental: settings.enabled,
            saved_position: camera
                .as_ref()
                .and_then(|camera| settings.saved_position(&camera.path)),
        };
        let distances = camera
            .as_ref()
            .and_then(|c| settings.points.get(&c.profile_key))
            .map(|v| {
                v.iter()
                    .map(|p| format!("{} cm → {}", p.cm, p.value))
                    .collect::<Vec<_>>()
                    .join("，")
            })
            .unwrap_or_default();
        settings_window::sync(
            &self.model,
            &self.store.data_dir().to_string_lossy(),
            focus,
            effective,
            &distances,
        );
    }

    /// 标定、调用距离值和清除记录统一校验直播帧与打开的设备，避免换机时串用。
    fn calibration_action(&mut self, hwnd: HWND, action: settings_window::CalibrationAction) {
        use settings_window::CalibrationAction::*;
        let active = self.shared.link.lock().unwrap().clone();
        let Some(c) = active.filter(|c| self.can_calibrate(c)) else {
            return;
        };
        let manual = c
            .focus
            .filter(|s| !c.focus_error && s.matches_manual(s.value));
        let change = match action {
            CompareDesk if c.can_correct => {
                self.control(DeviceCommand::CompareDesk(c.light));
                self.toast(hwnd, "显示校正前画面 3 秒，拍照仍使用校正结果");
                return;
            }
            Desk(false) if c.can_correct => {
                self.control(DeviceCommand::MeasureDesk(c.light));
                return;
            }
            Desk(true) if c.can_correct => SettingChange::Desk(c.profile_key, None),
            Distance(None) => SettingChange::Focus(FocusChange::Distance(c.profile_key, None)),
            ClearLearned => SettingChange::Focus(FocusChange::ClearLearned(c.profile_key)),
            Distance(Some(cm)) => {
                if let Some(state) = manual {
                    self.control(DeviceCommand::Fit(c.light, cm, state.value));
                }
                return;
            }
            Recall(cm) => {
                let Some(range) = manual.and_then(|s| s.range) else {
                    return;
                };
                if let Some(v) = self
                    .effective_settings()
                    .software_focus
                    .position_for_distance(&c.profile_key, cm, range.step)
                    .filter(|v| (range.min..=range.max).contains(v))
                {
                    self.send_focus(
                        crate::device_control::FocusCommand::Manual(range.align(v)),
                        c.light,
                    );
                } else {
                    self.toast(hwnd, "请先标定该距离或两侧距离");
                }
                return;
            }
            SaveCalibration if self.effective_settings().software_focus.enabled => {
                let Some(focus) = manual else {
                    return;
                };
                SettingChange::Focus(FocusChange::Desktop(
                    crate::layout::device_instance(&c.path),
                    focus.value,
                ))
            }
            _ => return,
        };
        self.save_setting(hwnd, change);
        self.sync_settings_window();
    }
    fn change_focus(&mut self, command: crate::device_control::FocusCommand) {
        if self.focus_pending || !self.model.is_live {
            return;
        }
        let camera = self.shared.link.lock().unwrap().clone();
        let Some(camera) = camera else { return };
        self.send_focus(command, camera.light);
    }
    fn send_focus(
        &mut self,
        command: crate::device_control::FocusCommand,
        device: Arc<crate::device_control::LightState>,
    ) {
        self.focus_pending = self
            .shared
            .controls
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| {
                tx.send((self.camera_session, DeviceCommand::Focus(command, device)))
                    .is_ok()
            });
        self.sync_settings_window();
    }
    /// The video page shown, outside comparisons (whose cells show posters).
    fn video_page(&self) -> Option<&SavedPhoto> {
        if !self.visible || self.session.comparison_active {
            return None;
        }
        let Source::Photo(id) = self.session.current().source else {
            return None;
        };
        self.model
            .entity_row(id)
            .and_then(|row| self.photos.get(row))
            .filter(|p| p.is_video())
    }
    /// Open a player when a video page is shown and stop it when the page is
    /// left (Video.Unloaded): coming back starts from the beginning.
    fn sync_media(&mut self) {
        let page = self.video_page().map(|p| (p.id, p.path.clone()));
        let playing = self.player.as_ref().map(|(id, _)| *id);
        if playing == page.as_ref().map(|p| p.0) && (page.is_none() || self.model.media.is_some()) {
            return;
        }
        if let Some((old, _)) = self.player.take() {
            self.show_poster(old);
        }
        self.model.media = None;
        self.media_pointer = None;
        self.playback_retry = PlaybackRetry::Available;
        if let Some((id, path)) = page {
            let volume = 0.5;
            self.open_player(id, path, volume);
            self.model.media = Some(crate::ui::MediaBar::new(0.0, volume));
            self.place_play_button();
        }
    }
    fn open_player(&mut self, id: u64, path: PathBuf, volume: f64) {
        let handle = self.handle;
        let player = crate::video::Player::open(path, volume, move || handle.post(WM_APP_VIDEO));
        self.player = Some((id, player));
        self.player_ends = 0;
        self.media_refreshed = Instant::now();
    }
    fn retry_player(&mut self, resume: bool) {
        let Some((id, path)) = self.video_page().map(|p| (p.id, p.path.clone())) else {
            return;
        };
        let Some(media) = &mut self.model.media else {
            return;
        };
        media.retrying();
        let volume = media.volume;
        self.playback_retry = PlaybackRetry::Opening { resume };
        self.open_player(id, path, volume);
    }
    /// Put the poster frame back on a video's page.
    fn show_poster(&mut self, id: u64) {
        match self.posters.remove(&id) {
            Some(Some(poster)) => {
                self.images.insert(id, poster);
                self.fresh.insert(id);
            }
            Some(None) => {
                self.images.remove(&id);
                if let Renderer::D2d(r) = &mut self.renderer {
                    r.photos.remove(&id);
                }
                if self.player.is_some() {
                    self.ensure_images();
                }
            }
            None => {}
        }
    }
    /// 播放按钮随画面中心移动，大小固定。
    fn place_play_button(&mut self) {
        if self.player.is_none() {
            return;
        }
        let r = self.model.video_rect();
        let t = self.session.current().transform;
        if let Some(media) = &mut self.model.media {
            media.center = Some((r.x + r.w * 0.5 + t.pan_x, r.y + r.h * 0.5 + t.pan_y));
        }
    }
    /// The player has a new picture, played to the end or failed.
    fn video_ready(&mut self, hwnd: HWND) {
        let Some((id, player)) = &self.player else {
            return;
        };
        let id = *id;
        let status = player.status();
        let warning = player.take_warning();
        let frame = player.take_frame();
        let Some(media) = &mut self.model.media else {
            return;
        };
        if let Some(error) = status.failed {
            if !media.is_failed() {
                crate::diagnostic!("video {id}: {error}");
                if matches!(self.playback_retry, PlaybackRetry::Available) {
                    self.playback_retry = PlaybackRetry::Scheduled {
                        at: Instant::now() + VIDEO_RETRY_DELAY,
                        resume: media.state == crate::ui::PlayState::Play,
                    };
                } else {
                    self.playback_retry = PlaybackRetry::Used;
                }
                media.failed();
                self.show_poster(id);
                self.invalidate(hwnd);
            }
            return;
        }
        let mut changed = false;
        if status.ready && media.duration != status.duration {
            media.duration = status.duration;
            changed = true;
        }
        if status.ready
            && let PlaybackRetry::Opening { resume } = self.playback_retry
        {
            self.playback_retry = PlaybackRetry::Used;
            media.recovered(resume);
            player.set_rate(media.rate);
            if resume {
                player.play();
            }
            changed = true;
        }
        if status.ends != self.player_ends {
            // MediaEnded: stopped at the start, the poster and the button back.
            self.player_ends = status.ends;
            media.ended();
            self.show_poster(id);
            changed = true;
        } else if let Some(frame) = frame
            && media.shows_frame()
        {
            self.posters
                .entry(id)
                .or_insert_with(|| self.images.remove(&id));
            if media.state == crate::ui::PlayState::Pause && !media.dragging() {
                media.position = status.position;
            }
            self.images.insert(id, frame_of(frame));
            self.fresh.insert(id);
            changed = true;
        }
        if let Some((text, rate)) = warning {
            if let Some(bar) = self.model.media.as_mut() {
                bar.rate = rate;
            }
            self.toast(hwnd, text);
        }
        if changed {
            self.invalidate(hwnd);
        }
    }
    /// Carry out what the video controls ask for.
    fn media_actions(&mut self, actions: Vec<crate::ui::MediaAction>) {
        use crate::ui::MediaAction as A;
        for action in actions {
            let Some((_, player)) = &self.player else {
                return;
            };
            match action {
                A::Play => player.play(),
                A::Pause => player.pause(),
                A::Seek(s) => player.seek(s),
                A::Volume(v) => player.set_volume(v),
                A::Rate(rate) => player.set_rate(rate),
                A::Step(forward) => player.step(forward),
                A::Retry => self.retry_player(true),
            }
        }
        self.media_refreshed = Instant::now();
    }
    /// The bar's time and progress (once a second) and its automatic hide.
    fn media_tick(&mut self, hwnd: HWND) {
        // 即使通知消息未能投递，定时器也会处理播放结束或失败。
        self.video_ready(hwnd);
        if let PlaybackRetry::Scheduled { at, resume } = self.playback_retry
            && Instant::now() >= at
        {
            self.retry_player(resume);
            self.invalidate(hwnd);
        }
        let (Some((_, player)), Some(media)) = (&self.player, &mut self.model.media) else {
            return;
        };
        let mut changed = media.tick(Instant::now());
        if media.shows_frame()
            && !media.dragging()
            && self.media_refreshed.elapsed() >= crate::ui::refresh_interval(media.duration)
        {
            self.media_refreshed = Instant::now();
            media.position = player.status().position;
            changed = true;
        }
        if changed {
            self.invalidate(hwnd);
        }
    }
    fn device_status(&mut self) {
        let point = self.shared.focus_point.lock().unwrap().take();
        if let Some(p) = point
            && self.visible
            && self.scan.is_none()
            && self
                .shared
                .link
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(&c.light, &p.device))
        {
            self.save_setting(
                HWND(self.handle.0 as *mut _),
                SettingChange::Focus(p.change),
            );
        }
        let sample = self.shared.desk_sample.lock().unwrap().take();
        if let Some(sample) = sample
            && self.visible
            && self.scan.is_none()
            && self
                .shared
                .link
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(&sample.device, &c.light))
        {
            let (preview, photo) = sample.drift;
            let hd = photo.map_or_else(String::new, |v| format!("，高清 {v:.2}%"));
            let text = format!("校正角点最大偏移占短边比例  预览 {preview:.2}%{hd}");
            crate::diagnostic!("{text}");
            self.toast(HWND(self.handle.0 as *mut _), text);
            self.save_setting(
                HWND(self.handle.0 as *mut _),
                SettingChange::Desk(sample.key, Some(sample.corners)),
            );
        }
        let status = self.shared.status.lock().unwrap().clone();
        if !status.is_empty() && self.model.connection_status != status {
            if self.visible && self.current.is_some() {
                self.toast(HWND(self.handle.0 as *mut _), status.clone());
            }
            self.model.connection_status = status;
        }
        let devices = self.shared.devices.lock().unwrap();
        self.model.cameras = devices.iter().map(|d| (d.id, d.name.clone())).collect();
        self.model.clamp_sidebar_scroll();
        if !self.model.cameras.is_empty() {
            self.no_camera_since = None;
        } else if self.visible && self.no_camera_since.is_none() {
            self.no_camera_since = Some(Instant::now());
        }
        let active = self.shared.link.lock().unwrap().clone();
        self.model.presenter = active
            .as_ref()
            .and_then(|active| camera::presenter(&active.path));
        self.model.current_camera = active.as_ref().and_then(|active| {
            devices
                .iter()
                .find(|d| camera::same_link(&d.link, &active.path))
                .map(|d| d.id)
        });
        self.model.resolutions = self.shared.formats.lock().unwrap().clone();
        if active.is_none()
            || self.current.as_ref().is_some_and(|f| {
                active
                    .as_ref()
                    .is_none_or(|c| !Arc::ptr_eq(&f.device, &c.light))
            })
        {
            self.model.has_frame = false;
            self.frozen = false;
            self.model.current_resolution = None;
            self.current = None;
            if let Renderer::D2d(r) = &mut self.renderer {
                r.clear_live();
            }
        }
        drop(devices);
        self.sync_settings();
    }
    fn physical_keys(&mut self, hwnd: HWND) {
        use crate::device_keys::DeviceKey;
        let mut keys = Vec::new();
        if let Some(receiver) = self.shared.camera_keys.lock().unwrap().as_ref() {
            let active = self.shared.link.lock().unwrap();
            while let Ok((light, key)) = receiver.try_recv_with_light() {
                if active
                    .as_ref()
                    .is_none_or(|active| !Arc::ptr_eq(&active.light, &light))
                {
                    continue;
                }
                keys.push(key);
            }
        }
        for key in keys {
            if let DeviceKey::Cover(open) = key {
                // 合盖只最小化，保留当前课堂内容。
                if open && !self.visible {
                    self.send(Event::Show);
                } else if self.visible {
                    unsafe {
                        let _ = ShowWindow(hwnd, if open { SW_RESTORE } else { SW_MINIMIZE });
                    }
                }
            } else if key == DeviceKey::ToggleMinimize {
                if !self.visible {
                    self.send(Event::Show);
                } else {
                    unsafe {
                        let _ = ShowWindow(
                            hwnd,
                            if IsIconic(hwnd).as_bool() {
                                SW_RESTORE
                            } else {
                                SW_MINIMIZE
                            },
                        );
                    }
                }
            } else if self.visible && !self.model.info_dialog_open() {
                let cmd = match key {
                    DeviceKey::ZoomIn => Command::ZoomIn,
                    DeviceKey::ZoomOut => Command::ZoomOut,
                    DeviceKey::RotateCounterClockwise => Command::RotateLeft,
                    DeviceKey::Capture => Command::TakePhoto,
                    DeviceKey::ToggleMinimize | DeviceKey::Cover(_) => unreachable!(),
                };
                // CanCaptureImage: the key takes no photo while scanning.
                if cmd == Command::TakePhoto && self.scan.is_some() {
                    continue;
                }
                self.command(hwnd, cmd);
            }
        }
    }
    fn take_frame(&mut self, hwnd: HWND) {
        let frame = self.shared.frame.lock().unwrap().take();
        let Some(frame) = frame else {
            return;
        };
        if !self.visible || self.preview_suspended || frame.session != self.camera_session {
            return;
        }
        if self
            .boundary
            .as_ref()
            .is_some_and(|done| !done.load(Ordering::Acquire))
            || self
                .shared
                .link
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|c| !Arc::ptr_eq(&frame.device, &c.light))
        {
            return;
        }
        self.boundary = None;
        let new_device = self
            .current
            .as_ref()
            .is_none_or(|f| !Arc::ptr_eq(&f.device, &frame.device));
        if new_device {
            self.frozen = false;
        }
        let resolution = Some((frame.width, frame.height));
        let resolution_changed = self.model.current_resolution != resolution;
        self.model.current_resolution = resolution;
        if self.frozen && self.current.is_some() {
            if resolution_changed {
                self.invalidate(hwnd);
            }
            return;
        }
        self.current = Some(frame);
        self.model.has_frame = true;
        if resolution_changed || new_device {
            self.sync_settings_window();
        }
        if self.minimized {
            return;
        }
        // 相机继续保留最新一帧供拍照，但照片页不需要随相机重绘。
        if self.countdown.is_none() && !shows_live(&self.session) {
            if resolution_changed {
                self.invalidate(hwnd);
            }
            return;
        }
        if self.scan.as_ref().is_some_and(|s| s.shown.is_some()) {
            // 定格时仍保留最新直播帧，恢复直播时再上传。
            return;
        }
        self.perf.set_enabled(self.shared.logging_enabled());
        self.perf.count("frame taken");
        if self.upload {
            self.perf.count("replaced before drawn");
        }
        if !self.upload || self.frame_at.is_none() {
            self.frame_at = self.perf.start_timing();
        }
        // Rendered with the next WM_PAINT, after pending input, so a busy camera
        // never holds the pen's points back behind a frame of its own.
        self.upload = true;
        self.invalidate(hwnd);
    }
    fn work_results(&mut self, hwnd: HWND) {
        let mut received = false;
        while let Ok(r) = self
            .worker
            .rx
            .try_recv()
            .map(|result| self.worker.receive(result))
        {
            if let WorkResult::SnapshotWritten(generation, revision, written) = r {
                if generation == self.generation {
                    self.snapshot.completed(revision, written);
                }
                continue;
            }
            received = true;
            match r {
                WorkResult::Imported(generation, photos)
                    if generation == self.generation && self.visible =>
                {
                    let pictures = photos.iter().any(|p| !p.is_video() && p.pdf.is_none());
                    let pdf_pages = photos
                        .iter()
                        .find_map(|p| p.pdf.as_ref().map(|pdf| pdf.pages));
                    for photo in photos {
                        self.append_photo(photo);
                    }
                    self.sync_model();
                    self.snapshot.changed();
                    if let Some(pages) = pdf_pages {
                        self.model.pdf_imported();
                        self.animate(hwnd);
                        self.toast(hwnd, format!("已导入 PDF，共 {pages} 页"));
                    } else {
                        self.model.scroll_to_end();
                        if pictures {
                            self.toast(hwnd, "照片已保存");
                        }
                    }
                }
                WorkResult::Photo(generation, origin, result)
                    if generation == self.generation && self.visible =>
                {
                    if origin == PhotoOrigin::Whiteboard {
                        self.whiteboard_busy = false;
                    }
                    if let PhotoOrigin::Scan(ticket) = origin {
                        self.scan_save_finished(hwnd, ticket, result.is_ok());
                    }
                    match result {
                        Ok(photo) => {
                            let id = photo.id;
                            self.append_photo(photo);
                            self.sync_model();
                            self.model.photo_captured(id);
                            self.animate(hwnd);
                            self.snapshot.changed();
                            if origin == PhotoOrigin::Whiteboard {
                                self.whiteboard_sent(hwnd);
                            } else {
                                self.toast(hwnd, "照片已保存");
                            }
                        }
                        Err(e) => {
                            let operation = match origin {
                                PhotoOrigin::Capture => "拍照",
                                PhotoOrigin::Whiteboard => "发送到希沃白板",
                                PhotoOrigin::Scan(_) => "扫描结果保存",
                            };
                            self.toast(hwnd, format!("{operation}失败：{e}"));
                        }
                    }
                }
                WorkResult::Loaded(generation, id, result) if generation == self.generation => {
                    // 导入窗口可能在读图期间已经删除了这张照片。
                    if !self.loading.remove(&id) {
                        continue;
                    }
                    match result {
                        Ok(frame) => {
                            if self.minimized {
                                continue;
                            }
                            // A video already playing keeps its picture; the
                            // poster waits for it to stop.
                            if let Some(poster) = self.posters.get_mut(&id) {
                                *poster = Some(frame);
                            } else {
                                self.images.insert(id, frame);
                                self.fresh.insert(id);
                            }
                        }
                        Err(e) => {
                            self.failed_images.insert(id);
                            let text = match self
                                .model
                                .entity_row(id)
                                .and_then(|row| self.photos.get(row))
                            {
                                Some(p) if p.pdf.is_some() => {
                                    format!("无法读取 PDF 第 {} 页：{e}", id - p.id + 1)
                                }
                                Some(p) if p.is_video() => format!("无法读取视频封面：{e}"),
                                _ => format!("照片无法读取：{e}"),
                            };
                            self.toast(hwnd, text);
                        }
                    }
                }
                WorkResult::Thumbnail(generation, id, result) if generation == self.generation => {
                    if !self.loading_thumbnails.remove(&id) {
                        continue;
                    }
                    match result {
                        Ok(frame) => {
                            if !self.minimized {
                                self.thumbnails.insert(id, frame);
                            }
                        }
                        Err(_) => {
                            self.failed_thumbnails.insert(id);
                        }
                    }
                }
                WorkResult::Deleted(generation, id, result) if generation == self.generation => {
                    match result {
                        Ok(_) => self.forget_photos(&HashSet::from([id])),
                        Err(e) => self.toast(hwnd, format!("删除失败：{e}")),
                    }
                }
                WorkResult::Forgotten(generation, ids, result) if generation == self.generation => {
                    // 之前已经落盘的导入或拍照结果可能还在队列里，按发送顺序再核对一次。
                    self.forget_photos(&ids);
                    if result.is_err() {
                        self.toast(hwnd, "文件已删除，相册登记更新失败");
                    }
                }
                WorkResult::Notice(generation, s) if generation == self.generation => {
                    self.toast(hwnd, s)
                }
                WorkResult::WhiteboardSent(generation, result)
                    if generation == self.generation && self.visible =>
                {
                    self.whiteboard_busy = false;
                    match result {
                        Ok(()) => self.whiteboard_sent(hwnd),
                        Err(e) => self.toast(hwnd, format!("发送到希沃白板失败：{e}")),
                    }
                }
                WorkResult::SettingsWritten(generation, written) => {
                    if let Some(change) = self.pending_settings.pop_front() {
                        if written.is_ok() {
                            self.apply_saved_setting(&change);
                        }
                        if self.visible && generation == self.generation {
                            match written {
                                Ok(()) => {
                                    if let Some(text) = change.confirmation() {
                                        self.toast(hwnd, text);
                                    }
                                }
                                Err(error) => {
                                    self.toast(hwnd, format!("{}：{error}", change.failure()))
                                }
                            }
                        }
                        self.sync_settings();
                    }
                }
                _ => {}
            }
        }
        if received {
            self.ensure_images();
            self.invalidate(hwnd);
        }
    }
    fn ensure_images(&mut self) {
        if self.minimized {
            return;
        }
        let mut ids = vec![];
        if self.session.comparison_active {
            for c in visible_cells(&self.session) {
                if let Source::Photo(id) = c.instance.source {
                    ids.push(id);
                }
            }
        } else if let Source::Photo(id) = self.session.current().source {
            ids.push(id);
        }
        ids.sort();
        ids.dedup();
        self.images.retain(|id, _| ids.contains(id));
        for id in ids {
            let Some(p) = self
                .model
                .entity_row(id)
                .and_then(|row| self.photos.get(row))
            else {
                continue;
            };
            let cached_static_photo = !p.is_video()
                && matches!(&self.renderer, Renderer::D2d(renderer) if renderer.photos.get(&id).is_some_and(|(bitmap, _, _)| bitmap.is_some()));
            if !self.images.contains_key(&id)
                && !cached_static_photo
                && !self.loading.contains(&id)
                && !self.failed_images.contains(&id)
                && self
                    .worker
                    .submit(Job::Load(self.generation, PhotoRequest::new(p, id)))
            {
                self.loading.insert(id);
            }
        }
        let visible: BTreeSet<_> = self
            .model
            .thumbnail_rects()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        self.thumbnails.retain(|id, _| visible.contains(id));
        for id in visible {
            if !self.thumbnails.contains_key(&id)
                && !self.loading_thumbnails.contains(&id)
                && !self.failed_thumbnails.contains(&id)
                && let Some(p) = self
                    .model
                    .entity_row(id)
                    .and_then(|row| self.photos.get(row))
                && self
                    .worker
                    .submit(Job::Thumbnail(self.generation, PhotoRequest::new(p, id)))
            {
                self.loading_thumbnails.insert(id);
            }
        }
    }
    fn tick(&mut self, hwnd: HWND) {
        if !self.visible {
            return;
        }
        self.poll_photo(hwnd);
        let progress = self
            .worker
            .progress
            .current
            .lock()
            .unwrap()
            .as_ref()
            .filter(|t| t.generation == self.generation)
            .and_then(tasks::Transfer::display);
        if progress != self.model.import_progress {
            self.model.import_progress = progress;
            self.invalidate(hwnd);
        }
        // ShowWindow 也会重入窗口过程，借用 Ui 时可能错过同步的 WM_SIZE。
        let iconic = unsafe { IsIconic(hwnd) }.as_bool();
        if iconic != self.minimized {
            if iconic {
                self.minimize();
            } else {
                self.resize(hwnd);
            }
        }
        if let Renderer::Gdi {
            retry_at: Some(retry_at),
        } = self.renderer
            && Instant::now() >= retry_at
            && !iconic
        {
            let (w, h) = client_size(hwnd);
            if w != 0 && h != 0 {
                self.renderer = Renderer::create(hwnd, &self.store);
                if matches!(self.renderer, Renderer::D2d(_)) {
                    crate::diagnostic!("renderer recovered: {}", self.renderer.name());
                    self.invalidate(hwnd);
                } else {
                    self.renderer = Renderer::retrying();
                }
                self.ensure_images();
            }
        }
        // Modal Win32 dialogs can consume a posted completion while Ui is borrowed.
        self.work_results(hwnd);
        self.media_tick(hwnd);
        if self.model.long_press_tick() {
            if let Some(cmd) = self.model.take_command() {
                self.command(hwnd, cmd);
            }
            self.animate(hwnd);
            self.invalidate(hwnd);
        }
        let light_on = self
            .shared
            .link
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| active.light.is_on());
        let hint = self
            .no_camera_since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(15));
        if light_on != self.model.light_on || hint != self.model.no_camera_hint {
            self.model.light_on = light_on;
            self.model.no_camera_hint = hint;
            self.invalidate(hwnd);
        }
        if let Some((started, seconds)) = self.countdown {
            if started.elapsed() >= Duration::from_secs(seconds as u64) {
                self.countdown = None;
                self.capture(hwnd, PhotoOrigin::Capture);
            }
            self.invalidate(hwnd);
        }
        self.sync_preview_suspension();
        // 移动模式下单指按住对比画面，随后可拖动换位。
        if self.overlay.is_none()
            && self.drag.is_none()
            && self.model.mode == Mode::Move
            && self.session.comparison_active
            && self.session.fullscreen_cell_id().is_none()
            && let Some((id, cell, point)) = self
                .touches
                .held_gesture(Duration::from_millis(550), 12.0 * self.touch_settings().dip)
        {
            if let Some(c) = self.session.cells().iter().find(|c| c.id() == cell) {
                self.drag = Some((cell, c.area, false));
                self.dragging = Some((id, point));
                self.touches.forget(&mut self.session, id);
            }
            self.invalidate(hwnd);
        }
        // 同时只排一个定时快照。失败仍保留待写版本，按原间隔重试。
        if !self.worker.closing.load(Ordering::Relaxed)
            && self.snapshot.due(self.worker.snapshot_interval())
            && self.worker.queue_snapshot(
                self.saved_session(),
                self.generation,
                self.snapshot.revision,
            )
        {
            self.snapshot.queued();
        }
    }
    /// 仅发布已成功写入的设置。即使窗口已隐藏，常驻采集线程也要拿到新值。
    fn apply_saved_setting(&self, change: &SettingChange) {
        let command = match change {
            SettingChange::Desk(key, corners) => DeviceCommand::Desk(key.clone(), *corners),
            SettingChange::Focus(edit) => {
                let updated = match edit {
                    FocusChange::Desktop(device, _) => Some(device.clone()),
                    _ => None,
                };
                DeviceCommand::SoftwareFocus(self.store.settings().software_focus, updated)
            }
            SettingChange::Enhance(f, on) => {
                let mut live = self.shared.enhancement.lock().unwrap();
                let mut options = live.requested();
                *options.switch(*f) = *on;
                live.configure(options);
                return;
            }
            SettingChange::AutoDenoise(enabled) => {
                self.shared.auto_denoise.store(*enabled, Ordering::Release);
                return;
            }
            SettingChange::DetailedLogging(enabled) => {
                self.shared
                    .detailed_logging
                    .store(*enabled, Ordering::Relaxed);
                crate::diagnostic!("详细日志启用：{enabled}");
                return;
            }
            _ => return,
        };
        if let Some(tx) = self.shared.controls.lock().unwrap().as_ref() {
            let _ = tx.send((self.camera_session, command));
        }
    }

    fn effective_settings(&self) -> Settings {
        let mut settings = self.store.settings();
        // 自动学习的合并只由后台执行一次，不把未落盘样本重复计入界面。
        for change in &self.pending_settings {
            if !matches!(change, SettingChange::Focus(FocusChange::Observed { .. })) {
                change.apply(&mut settings);
            }
        }
        settings
    }

    fn save_setting(&mut self, hwnd: HWND, change: SettingChange) {
        // 图片和用户设置优先，不为后台学习挤占用户的设置队列或弹出繁忙提示。
        if matches!(change, SettingChange::Focus(FocusChange::Observed { .. }))
            && !self.pending_settings.is_empty()
        {
            return;
        }
        // 设置和拍照（特别是修改保存目录）在同一条后台队列按操作顺序执行。
        if self.pending_settings.len() >= 4
            || !self
                .worker
                .submit(Job::SaveSettings(self.generation, change.clone()))
        {
            self.toast(hwnd, "暂时无法保存设置，请稍后重试");
        } else {
            self.pending_settings.push_back(change);
        }
    }
    /// Run the 16 ms animation timer while the sidebar moves, a thumbnail flashes
    /// or a popup fades in.
    fn animate(&mut self, hwnd: HWND) {
        if self.model.take_fresh_toast() {
            unsafe {
                SetTimer(Some(hwnd), TOAST_TIMER, 3500, None);
            }
        }
        // 对同一窗口和 ID 再调用 SetTimer 会重置计时，密集点击会推迟下一帧。
        if !self.panel_timer_running
            && (self.model.panel_transition_active()
                || self.model.emphasis_active()
                || self.model.popup_fade_active()
                || self.model.scan_animating())
        {
            self.panel_timer_running = unsafe { SetTimer(Some(hwnd), PANEL_TIMER, 16, None) != 0 };
        }
    }
    fn advance_panel(&mut self) {
        if self.model.advance_panel_transition() && !self.model.panel_transition_active() {
            self.ensure_images();
        }
    }
    fn panel_animation_tick(&mut self, hwnd: HWND) {
        self.advance_panel();
        let flashing = self.model.emphasis_active();
        if !self.model.panel_transition_active()
            && !flashing
            && !self.model.popup_fade_active()
            && !self.model.scan_animating()
        {
            self.panel_timer_running = false;
            unsafe {
                let _ = KillTimer(Some(hwnd), PANEL_TIMER);
            }
        }
        // One more frame after a flash ends clears its last state.
        self.invalidate(hwnd);
    }
    fn cancel_photo(&mut self, hwnd: HWND, message: &str) {
        if let Some(p) = self.pending_photo.take() {
            if p.origin == PhotoOrigin::Whiteboard {
                self.whiteboard_busy = false;
            }
            crate::diagnostic!(
                "shutter cancelled elapsed_ms={} {message}",
                p.at.elapsed().as_millis()
            );
            self.toast(hwnd, message);
        }
    }
    fn change_stream(&mut self, hwnd: HWND, command: DeviceCommand) {
        self.cancel_photo(hwnd, "画面已切换，已取消拍照");
        self.current = None;
        self.frozen = false;
        self.model.has_frame = false;
        if let Renderer::D2d(r) = &mut self.renderer {
            r.clear_live();
        }
        let done = Arc::new(AtomicBool::new(false));
        self.boundary = Some(done.clone());
        self.control(command);
        self.control(DeviceCommand::Boundary(done));
    }
    fn poll_photo(&mut self, hwnd: HWND) {
        use std::sync::mpsc::TryRecvError;
        let Some(p) = self.pending_photo.as_mut() else {
            return;
        };
        let current = self
            .shared
            .link
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(&c.light, &p.device));
        if !current
            || self.frozen
            || self.scan.is_some()
            || self.session.current().source != Source::Live
        {
            self.cancel_photo(hwnd, "画面已切换，已取消拍照");
            return;
        }
        let full = loop {
            match p.reply.try_recv() {
                Ok(Shot::Preview(frame, hd)) => {
                    p.backup = Some(frame);
                    if !hd {
                        break None;
                    }
                    p.at = Instant::now();
                }
                Ok(Shot::Full(photo, mode)) => break Some((photo, mode)),
                Err(TryRecvError::Empty)
                    if p.at.elapsed()
                        < if p.backup.is_some() {
                            still::TIMEOUT + Duration::from_millis(800)
                        } else {
                            crate::software_focus::SHUTTER_TIMEOUT
                        } =>
                {
                    if !p.notified
                        && p.backup.is_none()
                        && p.at.elapsed() >= Duration::from_millis(350)
                    {
                        p.notified = true;
                        self.toast(hwnd, "正在等待对焦稳定，请保持画面静止…");
                    }
                    return;
                }
                Err(_) if p.backup.is_none() => {
                    self.cancel_photo(hwnd, "未取得稳定画面，请检查对焦后重拍");
                    return;
                }
                Err(_) => {
                    self.toast(hwnd, "高清抓拍不可用，已改用稳定的预览画面");
                    break None;
                }
            }
        };
        let p = self.pending_photo.take().unwrap();
        let backup = p.backup.expect("先收到预览备份");
        let job = if let Some((photo, mode)) = full {
            Job::Still(
                self.generation,
                p.origin,
                photo,
                mode,
                backup,
                p.turns,
                p.mirror,
            )
        } else {
            Job::Save(self.generation, p.origin, backup, p.turns, p.mirror)
        };
        if !self.worker.submit(job) {
            if p.origin == PhotoOrigin::Whiteboard {
                self.whiteboard_busy = false;
            }
            self.toast(hwnd, "暂时无法拍照，请稍后重试");
        }
    }
    fn capture(&mut self, hwnd: HWND, origin: PhotoOrigin) {
        if self.pending_photo.is_some() {
            self.toast(hwnd, "正在拍照，请稍候");
            return;
        }
        if self.session.current().source != Source::Live {
            self.model.remind_return_to_live();
            self.animate(hwnd);
            self.ensure_images();
            self.invalidate(hwnd);
            return;
        }
        let active = self.shared.link.lock().unwrap().clone();
        let Some((frame, c)) =
            self.current.as_ref().zip(active).filter(|(f, c)| {
                f.session == self.camera_session && Arc::ptr_eq(&f.device, &c.light)
            })
        else {
            self.toast(hwnd, "正在连接展台，请稍候");
            return;
        };
        if c.measuring || self.scan.is_some() {
            self.toast(hwnd, "请先完成标定或退出自动扫描");
            return;
        }
        let t = self.session.current().transform;
        if self.frozen {
            let pixels = Pixels {
                data: frame.data.clone(),
                width: frame.width,
                height: frame.height,
            };
            if !self.worker.submit(Job::Save(
                self.generation,
                origin,
                pixels,
                t.quarter_turns,
                t.mirror,
            )) {
                self.toast(hwnd, "暂时无法拍照，请稍后重试");
                return;
            }
        } else {
            let (tx, reply) = channel();
            self.pending_photo = Some(PendingPhoto {
                device: c.light.clone(),
                reply,
                at: Instant::now(),
                backup: None,
                notified: false,
                origin,
                turns: t.quarter_turns,
                mirror: t.mirror,
            });
            self.control(DeviceCommand::Still(c.light, tx));
        }
        if origin == PhotoOrigin::Whiteboard {
            self.whiteboard_busy = true;
        }
    }
    fn whiteboard_sent(&mut self, hwnd: HWND) {
        // 等待确认期间如果用户已从桌面重新唤起展台，保留当前窗口。
        if self.model.from_whiteboard && !self.minimized {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        } else {
            self.toast(hwnd, "已发送到希沃白板");
        }
    }

    fn command(&mut self, hwnd: HWND, cmd: Command) {
        use Command::*;
        if self.countdown.is_some() {
            return;
        }
        match cmd {
            CancelImport => self.worker.progress.cancel(self.generation),
            Minimize => unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            },
            Exit => {
                self.hidden(hwnd);
                let (reply, _) = channel();
                let _ = self.inbox.send(Msg::Pipe(crate::ipc::Request {
                    cmd: crate::ipc::Command::Quit,
                    reply,
                }));
            }
            TakePhoto => self.capture(hwnd, PhotoOrigin::Capture),
            Countdown(seconds) => {
                if self.current.is_some() && self.session.current().source == Source::Live {
                    self.touches.cancel(&mut self.session);
                    self.drag = None;
                    self.dragging = None;
                    self.countdown = Some((Instant::now(), seconds));
                }
            }
            Undo => {
                self.session.current_mut().undo();
            }
            Clear => {
                let picture = self.session.current().id;
                self.touches.clear_ink(&mut self.session, picture);
                self.model.mode = crate::ui::Mode::Pen;
            }
            ClearInk => {
                let picture = self.session.current().id;
                self.touches.clear_ink(&mut self.session, picture);
                self.toast(hwnd, "长按清屏，单击撤销");
            }
            RotateLeft => {
                let t = &mut self.session.current_mut().transform;
                t.quarter_turns = (t.quarter_turns + 3) % 4;
            }
            RotateRight => {
                let t = &mut self.session.current_mut().transform;
                t.quarter_turns = (t.quarter_turns + 1) % 4;
            }
            ZoomIn => {
                let t = &mut self.session.current_mut().transform;
                t.set_zoom(t.zoom * 1.14);
            }
            ZoomOut => {
                let t = &mut self.session.current_mut().transform;
                t.set_zoom(t.zoom / 1.14);
            }
            Fit => {
                let t = &mut self.session.current_mut().transform;
                t.zoom = 1.0;
                t.pan_x = 0.0;
                t.pan_y = 0.0;
            }
            Mirror => {
                let t = &mut self.session.current_mut().transform;
                t.mirror = !t.mirror;
            }
            Photo(id) => {
                // 短暂的文件占用或磁盘离线恢复后，重新选择可以重试。
                self.failed_images.remove(&id);
                self.failed_thumbnails.remove(&id);
                if self.session.comparison_active {
                    if let Err(e) = self.session.add_comparison(Source::Photo(id)) {
                        self.toast(hwnd, format!("无法添加：{e:?}"));
                    }
                } else {
                    self.session.set_source(Source::Photo(id));
                    if let Some(row) = self.model.entity_row(id)
                        && let Some(photo) = self.photos.get(row)
                        && photo.pdf.is_some()
                    {
                        let page = (id - photo.id) as u32 + 1;
                        self.model.restore_pdf(row, page);
                        if self.reading.record(photo, page) {
                            let _ = self
                                .worker
                                .recovery_tx
                                .send(RecoveryJob::Reading(self.reading.clone()));
                        }
                    }
                }
            }
            ReturnLive => self.session.set_source(Source::Live),
            Compare => {
                self.session.enter_compare();
            }
            AddLive => {
                if let Err(e) = self.session.add_comparison(Source::Live) {
                    self.toast(hwnd, format!("无法添加直播：{e:?}"));
                }
            }
            ExitCompare => self.session.exit_compare(),
            RemoveCell => {
                if let Some(id) = self.session.active_cell_id() {
                    self.session.remove_cell(id);
                }
            }
            RestoreLayout => {
                self.session.exit_fullscreen();
            }
            Import => {
                if let Err(e) = import_window::show(
                    hwnd,
                    self.effective_settings().photo_dir,
                    self.store.clone(),
                ) {
                    crate::diagnostic!("打开导入窗口失败：{e}");
                    self.toast(hwnd, "无法打开导入窗口，请稍后重试");
                }
            }
            DeletePhoto(id) => {
                let Some(photo) = self
                    .model
                    .entity_row(id)
                    .and_then(|row| self.photos.get(row))
                else {
                    return;
                };
                let id = photo.id;
                let (text, title) = if photo.pdf.is_some() {
                    (
                        w!("删除相册中的整份 PDF 及其所有页面？原文件将保留。"),
                        w!("删除 PDF"),
                    )
                } else if photo.is_video() {
                    (w!("删除这个视频文件？"), w!("删除视频"))
                } else {
                    (w!("删除这张照片文件？"), w!("删除照片"))
                };
                let answer = self.native_dialog(|| unsafe {
                    MessageBoxW(
                        Some(hwnd),
                        text,
                        title,
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    )
                });
                if answer == IDYES && !self.worker.submit(Job::Delete(self.generation, id)) {
                    self.toast(hwnd, "暂时无法删除，请稍后重试");
                }
            }
            ExportPhoto => {
                if let Some(id) = self.model.selected_photo
                    && let Some(p) = self
                        .model
                        .entity_row(id)
                        .and_then(|row| self.photos.get(row))
                {
                    let request = PhotoRequest::new(p, id);
                    let name = request.export_name(p);
                    match self.native_dialog(|| crate::dialogs::save_copy(hwnd, &name)) {
                        Ok(Some(to)) => {
                            if !self
                                .worker
                                .submit(Job::Export(self.generation, request, to))
                            {
                                self.toast(hwnd, "暂时无法导出，请稍后重试");
                            }
                        }
                        Ok(None) => {}
                        Err(e) => self.toast(hwnd, format!("导出失败：{e}")),
                    }
                }
            }
            OpenDataFolder | OpenPhotoFolder => {
                let path = if cmd == OpenDataFolder {
                    self.store.data_dir().to_path_buf()
                } else {
                    self.effective_settings().photo_dir
                };
                if let Err(e) = std::process::Command::new("explorer.exe").arg(path).spawn() {
                    self.toast(hwnd, format!("无法打开目录：{e}"));
                }
            }
            SetAppearance(appearance) => {
                self.save_setting(hwnd, SettingChange::Appearance(appearance));
            }
            Settings | AppSettings => {
                let page = if cmd == Settings {
                    settings_window::Page::Camera
                } else {
                    settings_window::Page::Display
                };
                match settings_window::show(hwnd, page) {
                    Ok(()) => {
                        self.sync_settings_window();
                        if page == settings_window::Page::Camera {
                            self.change_focus(crate::device_control::FocusCommand::Read);
                        }
                    }
                    Err(error) => self.toast(hwnd, format!("无法打开设置窗口：{error}")),
                }
                self.invalidate(hwnd);
                return;
            }
            SendToWhiteboard => {
                if !self.model.from_whiteboard {
                    return;
                }
                if self.whiteboard_busy {
                    self.toast(hwnd, "正在发送到希沃白板");
                } else if let Some(id) = self.model.selected_photo {
                    if let Some(photo) = self
                        .model
                        .entity_row(id)
                        .and_then(|row| self.photos.get(row))
                    {
                        if self
                            .worker
                            .submit(Job::Send(self.generation, PhotoRequest::new(photo, id)))
                        {
                            self.whiteboard_busy = true;
                        } else {
                            self.toast(hwnd, "暂时无法发送到希沃白板，请稍后重试");
                        }
                    }
                } else if self.model.is_live {
                    self.capture(hwnd, PhotoOrigin::Whiteboard);
                }
            }
            SelectCamera(id) => {
                let link = self
                    .shared
                    .devices
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| d.link.clone());
                let open = self.shared.link.lock().unwrap().clone();
                let same =
                    matches!((&link, &open), (Some(l), Some(o)) if camera::same_link(l, &o.path));
                // Choosing the open camera only returns to live; reopening it would
                // blank the picture for seconds.
                if let (Some(link), false) = (link, same) {
                    // CameraApi_CameraSwitched: a camera switch leaves the scan.
                    self.exit_scan(hwnd);
                    // 只记住展台，其他摄像头的选择随会话结束。
                    if camera::presenter_model(&link).is_some() {
                        self.save_setting(hwnd, SettingChange::Presenter(link));
                    }
                    self.frozen = false;
                    self.picture_reset();
                    self.change_stream(hwnd, DeviceCommand::SelectCamera(id));
                }
                if !self.session.comparison_active {
                    self.session.set_source(Source::Live);
                }
            }
            SetResolution(..) | AutoResolution | SetHighFrameRate(_) | ToggleFrameRate => {
                let active = self.shared.link.lock().unwrap().clone();
                let Some(active) = active else {
                    return;
                };
                let mut pref = self.effective_settings().video_for(&active.path);
                let before = pref;
                match cmd {
                    SetResolution(w, h) => pref.resolution = Some((w, h)),
                    AutoResolution => pref.resolution = None,
                    SetHighFrameRate(high) => pref.high = high,
                    ToggleFrameRate => pref.high = !pref.high,
                    _ => unreachable!(),
                }
                if before != pref {
                    self.save_setting(hwnd, SettingChange::Video(active.path.clone(), pref));
                    self.picture_reset();
                    self.change_stream(hwnd, DeviceCommand::Video(active.path, pref));
                }
            }
            SetFreeze(on) => {
                self.frozen = on;
            }
            SetMirror(on) => {
                self.session.current_mut().transform.mirror = on;
            }
            RetentionOff => {
                if self.effective_settings().retention_days.is_some() {
                    self.command(hwnd, ToggleRetention);
                }
            }
            BrightnessDown => {
                self.auto_brightness = false;
                self.control(DeviceCommand::Brightness(-1))
            }
            BrightnessUp => {
                self.auto_brightness = false;
                self.control(DeviceCommand::Brightness(1))
            }
            AutoBrightness => {
                self.auto_brightness = true;
                self.control(DeviceCommand::AutoBrightness)
            }
            TextMode => {
                self.picture = crate::ui::PictureKind::Text;
                self.change_stream(hwnd, DeviceCommand::TextMode)
            }
            ImageMode => {
                self.picture = crate::ui::PictureKind::Image;
                self.change_stream(hwnd, DeviceCommand::ImageMode)
            }
            DynamicMode => {
                self.picture = crate::ui::PictureKind::Dynamic;
                self.change_stream(hwnd, DeviceCommand::DynamicMode)
            }
            ToggleRetention => {
                let days = self
                    .effective_settings()
                    .retention_days
                    .is_none()
                    .then_some(180);
                self.save_setting(hwnd, SettingChange::Retention(days));
            }
            SetJpegQuality(q) => self.save_setting(hwnd, SettingChange::JpegQuality(q)),
            SetAutoDenoise(on) => self.save_setting(hwnd, SettingChange::AutoDenoise(on)),
            SetDetailedLogging(enabled) => {
                self.save_setting(hwnd, SettingChange::DetailedLogging(enabled));
                self.sync_settings_window();
            }
            SetRetention(days) => {
                self.save_setting(hwnd, SettingChange::Retention(Some(days as u32)));
            }
            ChangePhotoFolder => {
                let folder = self.effective_settings().photo_dir;
                if let Some(path) = self.native_dialog(|| {
                    crate::dialogs::choose_folder(
                        settings_window::handle().unwrap_or(hwnd),
                        &folder,
                    )
                }) {
                    self.save_setting(hwnd, SettingChange::PhotoFolder(path));
                }
            }
            Light => self.control(DeviceCommand::Light),
            Help | About => {
                self.touches.cancel(&mut self.session);
                self.drag = None;
                self.dragging = None;
                if self.media_pointer.take().is_some() {
                    let actions = self.model.media_cancel();
                    self.media_actions(actions);
                }
                self.model.show_info_dialog(if cmd == Help {
                    InfoDialog::Help
                } else {
                    InfoDialog::About
                });
                self.invalidate(hwnd);
                return;
            }
            StartScan(kind) => self.start_scan(hwnd, kind),
            ExitScan => self.exit_scan(hwnd),
            Rescan => self.rescan(hwnd),
            PenColor(_) | PenWidth(_) | Menu | Mode(_) | OpenCountdown | Adjust | TogglePanel
            | Custom(_) | OpenScan => {}
        }
        self.snapshot.changed();
        self.sync_model();
        self.ensure_images();
        self.invalidate(hwnd);
    }
    fn regions(&self) -> Vec<(&Instance, Rect)> {
        let v = self.model.video_rect();
        if self.session.comparison_active {
            let full = self.session.fullscreen_cell_id();
            self.session
                .cells()
                .iter()
                .filter(|c| full.is_none() || full == Some(c.id()))
                .map(|c| {
                    (
                        &c.instance,
                        Rect::new(
                            v.x + c.area.x * v.w,
                            v.y + c.area.y * v.h,
                            c.area.w * v.w,
                            c.area.h * v.h,
                        ),
                    )
                })
                .collect()
        } else {
            vec![(self.session.current(), v)]
        }
    }
    /// 指针下的画面，即使仍在加载也可以命中。
    fn picture_at(&self, p: Point) -> Option<(u64, Source, Rect)> {
        let (i, rect) = self
            .regions()
            .into_iter()
            .find(|(_, r)| r.contains(p.x, p.y))?;
        Some((i.id, i.source, rect))
    }

    fn dimensions(&self, source: Source) -> Option<(f32, f32)> {
        let frame_size = |f: &Frame| (f.width, f.height);
        let size = match source {
            Source::Live => self.live_frame().map(frame_size),
            Source::Photo(id) => self.images.get(&id).map(frame_size).or_else(|| {
                if let Renderer::D2d(renderer) = &self.renderer
                    && let Some((Some(_), width, height)) = renderer.photos.get(&id)
                {
                    return Some((*width, *height));
                }
                // PDF 的不同页面可能横竖混排，仅首页能预用文档登记尺寸。
                self.model
                    .entity_row(id)
                    .and_then(|row| self.photos.get(row))
                    .filter(|p| p.id == id)
                    .map(|p| {
                        if p.is_video() {
                            // 视频海报和播放帧采用固定画布，登记尺寸来自源视频。
                            crate::video::PAGE
                        } else {
                            (p.width, p.height)
                        }
                    })
            }),
        };
        size.filter(|&(w, h)| w > 0 && h > 0)
            .map(|(w, h)| (w as f32, h as f32))
    }

    /// 画面移位、变形或隐藏后，不再用之前的坐标解释已按下的触点。
    fn sync_touch_regions(&mut self) {
        if self.touches.is_empty() {
            return;
        }
        let regions: Vec<Region> = self
            .regions()
            .into_iter()
            .filter_map(|(i, rect)| {
                Some(Region {
                    id: i.id,
                    rect,
                    image: self.dimensions(i.source)?,
                })
            })
            .collect();
        if self
            .touches
            .settle_changed_regions(&mut self.session, &regions)
        {
            self.snapshot.changed();
        }
    }

    fn touch_settings(&self) -> crate::touch::Settings {
        crate::touch::Settings {
            tool: match self.model.mode {
                Mode::Pen => Tool::Pen,
                Mode::Eraser => Tool::Eraser,
                Mode::Move => Tool::Move,
            },
            color: self.model.pen_color,
            width: self.model.pen_stroke_px(),
            ink_pressure: self.model.ink_pressure,
            eraser: eraser_px(self.screen_width),
            palm_boost: if self.screen_width < 2000.0 { 1.2 } else { 1.0 },
            dip: self.model.metrics.radius / crate::theme::Metrics::BASE.radius,
            palm: self.palm,
        }
    }
    /// Pointer `id` is pressing something: the toolbar, a cell or a picture.
    fn pressed(&self, id: u32) -> bool {
        self.overlay == Some(id)
            || self.media_pointer == Some(id)
            || self.dragging.is_some_and(|(d, _)| d == id)
            || self.touches.contains(id)
    }
    fn pointer_down(&mut self, hwnd: HWND, id: u32, device: Device, s: Sample) {
        if self.countdown.is_some() {
            return;
        }
        let p = s.point;
        // 工具栏、菜单和侧栏一次只接收一个触点。
        if self.model.takes(p.x, p.y) {
            if self.overlay.is_none() {
                let taken = if device == Device::Touch {
                    self.model.touch_down(p.x, p.y)
                } else {
                    self.model.pointer_down(p.x, p.y)
                };
                if taken {
                    self.overlay = Some(id);
                }
            }
            self.invalidate(hwnd);
            return;
        }
        // The video controls and play button lie over the picture.
        self.place_play_button();
        // While scanning the picture takes neither ink nor gestures.
        if self.scan.is_some() {
            return;
        }
        if self.model.media_takes(p.x, p.y) {
            if self.media_pointer.is_none() && self.touches.is_empty() {
                self.media_pointer = Some(id);
                let actions = self.model.media_down(p.x, p.y);
                self.media_actions(actions);
            }
            self.invalidate(hwnd);
            return;
        }
        let Some((picture, source, rect)) = self.picture_at(p) else {
            return;
        };
        if self.session.comparison_active
            && self.session.active_cell_id() != Some(picture)
            && self.session.select_cell(picture)
        {
            self.snapshot.changed();
            self.sync_model();
            self.ensure_images();
        }
        // In the move mode a press on a video shows or hides its controls.
        if self.model.mode == Mode::Move
            && self.touches.is_empty()
            && let Some(media) = &mut self.model.media
        {
            media.toggle_visible();
        }
        // 画面尺寸未知时，不能把窗口坐标换算为批注坐标。
        let Some(image) = self.dimensions(source) else {
            self.invalidate(hwnd);
            return;
        };
        let region = Region {
            id: picture,
            rect,
            image,
        };
        self.sync_touch_regions();
        let settings = self.touch_settings();
        if self
            .touches
            .down(&mut self.session, &settings, region, id, device, s)
        {
            self.snapshot.changed();
        }
        self.invalidate(hwnd);
    }
    fn pointer_move(&mut self, hwnd: HWND, id: u32, s: Sample) {
        let p = s.point;
        if self.overlay == Some(id) {
            if self.model.move_captured_pointer(p.x, p.y) {
                self.ensure_images();
            }
            self.invalidate(hwnd);
            return;
        }
        if self.media_pointer == Some(id) {
            let actions = self.model.media_move(p.x);
            if !actions.is_empty() {
                self.media_actions(actions);
                self.invalidate(hwnd);
            }
            return;
        }
        if self.dragging.is_some_and(|(d, _)| d == id) {
            self.dragging = Some((id, p));
            if let Some((cell, _, _)) = self.drag {
                let area = self.drop_area(p);
                let mut preview = self.session.clone();
                let valid = self.model.video_rect().contains(p.x, p.y)
                    && preview.apply_drop(cell, area).is_ok();
                self.drag = Some((cell, area, valid));
            }
            self.invalidate(hwnd);
            return;
        }
        if !self.touches.contains(id) {
            // 工具条被按住时，其他指针不能移动色板或推进清屏滑块。
            if self.overlay.is_none() && self.model.pointer_move(p.x, p.y) {
                self.invalidate(hwnd);
            }
            return;
        }
        self.sync_touch_regions();
        let settings = self.touch_settings();
        self.touches.moved(&mut self.session, &settings, id, s);
        self.invalidate(hwnd);
    }
    /// 按顺序处理一批 Windows 历史样本；触控状态逐样本更新，布局同步和重绘只做一次。
    fn pointer_moves(&mut self, hwnd: HWND, id: u32, samples: &[Sample]) {
        if samples.is_empty() {
            return;
        }
        if !self.touches.contains(id) {
            for &sample in samples {
                self.pointer_move(hwnd, id, sample);
            }
            return;
        }
        self.sync_touch_regions();
        let settings = self.touch_settings();
        let started = self.perf.start_timing();
        for &sample in samples {
            self.touches.moved(&mut self.session, &settings, id, sample);
        }
        if let Some(started) = started
            && matches!(self.touches.role(id), Some(Role::Erase(_)))
        {
            self.perf.add("eraser batch", started.elapsed());
        }
        self.invalidate(hwnd);
    }
    /// Pointer `id` lifted; `canceled` when the system took it away, which
    /// keeps nothing it was doing.
    fn pointer_up(&mut self, hwnd: HWND, id: u32, s: Sample, canceled: bool) {
        if self.overlay == Some(id) {
            self.overlay = None;
            if canceled {
                self.model.pointer_cancel();
            } else if let Some(cmd) = self.model.pointer_up(s.point.x, s.point.y) {
                self.command(hwnd, cmd);
            }
            // 另一根手指写着时点了别的工具：那一笔马上收笔，好让新工具擦得到。
            let settings = self.touch_settings();
            self.touches.retool(&mut self.session, &settings);
        } else if self.media_pointer == Some(id) {
            self.media_pointer = None;
            let actions = if canceled {
                self.model.media_cancel()
            } else {
                self.model.media_up(s.point.x, s.point.y)
            };
            self.media_actions(actions);
        } else if self.dragging.is_some_and(|(d, _)| d == id) {
            self.dragging = None;
            if let Some((cell, area, true)) = self.drag.take()
                && !canceled
            {
                let _ = self.session.apply_drop(cell, area);
            }
        } else if self.touches.contains(id) {
            if canceled {
                self.touches.forget(&mut self.session, id);
            } else {
                self.sync_touch_regions();
                let settings = self.touch_settings();
                self.touches.finish(&mut self.session, &settings, id, s);
            }
        } else {
            return;
        }
        self.animate(hwnd);
        self.snapshot.changed();
        self.sync_model();
        self.ensure_images();
        self.invalidate(hwnd);
    }
    fn pointer_cancel(&mut self, hwnd: HWND, id: u32) {
        self.pointer_up(hwnd, id, Sample::default(), true);
    }
    fn drop_area(&self, p: Point) -> Area {
        let r = self.model.video_rect();
        let x = ((p.x - r.x) / r.w).clamp(0.0, 1.0);
        let y = ((p.y - r.y) / r.h).clamp(0.0, 1.0);
        if (0.35..0.65).contains(&x) && (0.35..0.65).contains(&y) {
            Area::FULL
        } else if (0.3..0.7).contains(&y) {
            if x < 0.5 { Area::LEFT } else { Area::RIGHT }
        } else {
            match (x < 0.5, y < 0.5) {
                (true, true) => Area::TOP_LEFT,
                (false, true) => Area::TOP_RIGHT,
                (true, false) => Area::BOTTOM_LEFT,
                _ => Area::BOTTOM_RIGHT,
            }
        }
    }
    fn minimize(&mut self) {
        if self.minimized {
            return;
        }
        self.minimized = true;
        crate::pdf::trim();
        crate::video::trim_posters();
        for poster in self.posters.values_mut() {
            *poster = None;
        }
        self.renderer = Renderer::Gdi { retry_at: None };
        self.images.retain(|id, _| self.posters.contains_key(id));
        self.thumbnails.clear();
        self.upload = false;
        self.frame_at = None;
        self.pending_samples = PendingSamples::default();
        self.perf.set_enabled(false);
        self.sync_preview_suspension();
    }

    fn sync_preview_suspension(&mut self) {
        // 已开始的倒计时和自动扫描仍需要新帧。
        let suspend = self.minimized
            && self.countdown.is_none()
            && self.scan.is_none()
            && self.pending_photo.is_none();
        if self.preview_suspended == suspend {
            return;
        }
        self.preview_suspended = suspend;
        if suspend {
            self.shared.frame.lock().unwrap().take();
            if !self.frozen {
                self.current = None;
                self.model.has_frame = false;
            }
        }
        self.control(DeviceCommand::PreviewMinimized(suspend));
    }

    fn resize(&mut self, hwnd: HWND) {
        let (w, h) = client_size(hwnd);
        self.model.metrics =
            crate::theme::Metrics::for_window(crate::win_compat::window_dpi(hwnd), w);
        self.model.resize(w as f32, h as f32);
        self.sync_touch_regions();
        (self.screen_width, self.palm) = screen_px(hwnd);
        self.refresh_hz = refresh_hz(hwnd);
        if w != 0 && h != 0 && std::mem::take(&mut self.minimized) && self.visible {
            self.sync_preview_suspension();
            self.renderer = Renderer::create(hwnd, &self.store);
            crate::diagnostic!("renderer restored: {}", self.renderer.name());
        } else if let Renderer::D2d(r) = &mut self.renderer
            && w != 0
            && h != 0
            && let Err(e) = unsafe { r.resize() }
        {
            crate::diagnostic!("render resize failed: {e}");
            self.renderer = Renderer::retrying();
        }
        self.ensure_images();
        self.invalidate(hwnd);
    }
    fn present(&mut self, upload: bool) {
        self.guessing = false;
        if !self.visible {
            return;
        }
        self.sync_touch_regions();
        let dip = self.model.metrics.radius / crate::theme::Metrics::BASE.radius;
        let tips = self
            .touches
            .predicted_tips(self.model.prediction, dip, PREDICT_STALE);
        let moving: Vec<u64> = self.touches.moving().collect();
        let erasers = self.touches.erasers();
        let outline = self.scan_outline();
        let inkless = self.inkless();
        // Field by field, apart from the renderer borrowed below.
        let live = self
            .scan
            .as_ref()
            .and_then(|s| s.shown.as_ref())
            .or_else(|| self.current.as_ref().map(|f| f.displayed()));
        let live = live.filter(|_| self.countdown.is_some() || shows_live(&self.session));
        let Renderer::D2d(r) = &mut self.renderer else {
            return;
        };
        self.perf.set_enabled(self.shared.logging_enabled());
        let started = self.perf.start_timing();
        let measure_upload = started.is_some() && upload && live.is_some();
        if let Err(e) = unsafe {
            r.scene(
                Shown {
                    live,
                    outline: outline.as_deref(),
                    inkless,
                    images: &self.images,
                    failed_images: &self.failed_images,
                    fresh: &self.fresh,
                    thumbnails: &self.thumbnails,
                    session: &self.session,
                    model: &self.model,
                    drag: self.drag,
                    drag_point: self.dragging.map(|(_, point)| point),
                    countdown: self.countdown,
                    tips: &tips,
                    moving: &moving,
                    erasers: &erasers,
                },
                upload,
                measure_upload,
            )
        } {
            crate::diagnostic!("render failed: {e}");
            self.pending_samples = PendingSamples::default();
            self.renderer = Renderer::retrying();
            self.ensure_images();
        } else {
            let paint = started.map(|started| (started, Instant::now()));
            let (ink_time, eraser_time) = self.pending_samples.presented(qpc_ms);
            if let Some(cache) = r.pending_upload_cache.take() {
                self.worker.submit(Job::SaveUploadCache(cache));
            }
            self.guessing = !tips.is_empty();
            self.fresh.clear();
            self.images.retain(|id, _| {
                !r.photos
                    .get(id)
                    .is_some_and(|(bitmap, _, _)| bitmap.is_some())
                    || self
                        .model
                        .entity_row(*id)
                        .and_then(|row| self.photos.get(row))
                        .is_some_and(SavedPhoto::is_video)
            });
            if let Some((started, presented)) = paint {
                let took = presented.duration_since(started);
                self.perf.add("paint to present", took);
                if measure_upload {
                    self.perf.add("upload", r.upload_time);
                    self.perf.add("draw with the new frame", took);
                    if let Some(frame_at) = self.frame_at {
                        self.perf
                            .add("arrival to drawn", presented.duration_since(frame_at));
                    }
                }
                if let Some(took) = eraser_time {
                    self.perf.add("eraser sample to present", took);
                }
                if let Some(took) = ink_time {
                    self.perf.add("ink sample to present", took);
                    let stage = if measure_upload {
                        "ink to present with upload"
                    } else {
                        "ink to present without upload"
                    };
                    self.perf.add(stage, took);
                }
                if let Some(line) = self.perf.take_report() {
                    self.worker.submit(Job::LogPerformance(format!(
                        "{line}; {}",
                        r.bitmap_payload()
                    )));
                }
            }
        }
        if upload {
            self.frame_at = None;
        }
    }
    /// 根据下一次刷新计算绘制时刻，让本帧用上尽可能新的输入。
    fn frame_start(&self) -> Option<Instant> {
        // 相机上传可能耗掉一整个刷新周期，交换链空出后立即准备这一帧。
        if !self.visible
            || self.minimized
            || self.upload
            || !matches!(self.renderer, Renderer::D2d(_))
        {
            return None;
        }
        let next = next_refresh(self.refresh_hz)?;
        let lead = self.frame_cost + FRAME_MARGIN;
        let mut wait = next.until;
        if wait < lead {
            wait += next.period;
        }
        Some(Instant::now() + wait.saturating_sub(lead))
    }
    /// A frame took `cost` to draw, from its input to its present.
    fn drawn(&mut self, cost: Duration) {
        let fading = self.frame_cost.mul_f32(0.97);
        self.frame_cost = cost
            .max(fading)
            .clamp(FRAME_COST, Duration::from_millis(12));
    }
    fn paint(&mut self, hwnd: HWND, hdc: HDC) {
        if !self.visible || self.minimized {
            return;
        }
        // 直播帧和输入也会触发绘制，即使 WM_TIMER 还没派发也要显示当前动画位置。
        self.advance_panel();
        self.place_play_button();
        let upload = std::mem::take(&mut self.upload);
        if upload
            && self.scan.is_none()
            && !self.frozen
            && shows_live(&self.session)
            && self
                .shared
                .enhancement
                .lock()
                .unwrap()
                .painted(Instant::now(), self.refresh_hz)
        {
            self.toast(hwnd, "当前设备画面卡顿，建议降低摄像头分辨率");
        }
        if matches!(self.renderer, Renderer::D2d(_)) {
            self.present(upload);
            if matches!(self.renderer, Renderer::D2d(_)) {
                return;
            }
        }
        // GDI draws the pictures straight from their pixels.
        self.sync_touch_regions();
        self.frame_at = None;
        self.pending_samples = PendingSamples::default();
        self.fresh.clear();
        let (w, h) = client_size(hwnd);
        unsafe {
            let brush = CreateSolidBrush(gdi_color(self.model.appearance.video_bg()));
            FillRect(
                hdc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                },
                brush,
            );
            let _ = DeleteObject(brush.into());
        }
        if let Some(countdown) = self.countdown {
            let preview = countdown_preview(&self.session);
            let rect = self.model.video_rect();
            unsafe {
                gdi_region(
                    hdc,
                    self.live_frame(),
                    preview.current(),
                    rect,
                    &self.model,
                    false,
                    false,
                );
            }
            draw_countdown(&mut GdiCanvas(hdc), rect, countdown);
            return;
        }
        let inkless = self.inkless();
        for (i, r) in self.regions() {
            let (frame, preview, failed) = match i.source {
                Source::Live => (self.live_frame(), false, false),
                Source::Photo(id) => {
                    let failed = self.failed_images.contains(&id);
                    let full = self.images.get(&id);
                    let preview = full.is_none() && !failed && self.model.is_pdf_page(id);
                    (
                        if preview {
                            self.thumbnails.get(&id)
                        } else {
                            full
                        },
                        preview,
                        failed,
                    )
                }
            };
            unsafe {
                gdi_region(
                    hdc,
                    frame,
                    i,
                    r,
                    &self.model,
                    !preview && inkless != Some(i.id),
                    failed,
                );
            }
        }
        let mut c = GdiCanvas(hdc);
        if let Some(outline) = self.scan_outline() {
            let dip = self.model.metrics.radius / crate::theme::Metrics::BASE.radius;
            scan::draw_scan_outline(&mut c, &outline, dip);
        }
        draw_erasers(&mut c, &self.touches.erasers());
        self.model.draw_chrome(&mut c, |id, r| {
            if let Some(f) = self.thumbnails.get(&id) {
                unsafe {
                    gdi_thumbnail(hdc, f, r);
                }
            }
        });
        draw_overlay(
            &mut c,
            &self.model,
            &self.session,
            self.drag,
            self.countdown,
        );
        if let (Some((id, _, _)), Some((_, point))) = (self.drag, self.dragging)
            && let Some(cell) = self.session.cells().iter().find(|cell| cell.id() == id)
        {
            let frame = match cell.instance.source {
                Source::Live => self.current.as_deref(),
                Source::Photo(id) => self.images.get(&id),
            };
            if let Some(frame) = frame {
                let r = drag_thumbnail_rect(point);
                unsafe {
                    gdi_thumbnail(hdc, frame, r);
                }
                c.stroke_round_rect(r, 3.0, Color(0xFFFFFFFF), 2.0);
            }
        }
        self.model.draw_info_dialog(&mut c);
    }
    fn device_change(&mut self, event: u32, name: &str, class: GUID) {
        let open = self.shared.link.lock().unwrap().clone();
        let removed = event == DBT_DEVICEREMOVECOMPLETE;
        let active_removed = removed
            && open.as_ref().is_some_and(|active| {
                layout::device_instance(name) == layout::device_instance(&active.path)
            });
        if active_removed {
            self.exit_scan(HWND(self.handle.0 as *mut _));
            self.current = None;
            self.frozen = false;
        }
        if (active_removed
            || matches!(
                class,
                KSCATEGORY_VIDEO_CAMERA | KSCATEGORY_VIDEO | KSCATEGORY_CAPTURE
            ))
            && let Some(tx) = self.shared.controls.lock().unwrap().as_ref()
        {
            let _ = tx.send((
                0,
                DeviceCommand::RefreshDevices(removed.then(|| name.to_owned())),
            ));
        }
    }
}
enum Renderer {
    /// Direct2D 的状态比 GDI 大得多，放在堆上。
    D2d(Box<D2d>),
    Gdi {
        retry_at: Option<Instant>,
    },
}
impl Renderer {
    fn retrying() -> Self {
        Self::Gdi {
            retry_at: Some(Instant::now() + RENDER_RETRY),
        }
    }

    fn create(hwnd: HWND, store: &Store) -> Self {
        let forced = std::env::var("EASICAM_RENDERER")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if forced == "gdi" {
            return Self::Gdi { retry_at: None };
        }
        let drivers: &[(D3D_DRIVER_TYPE, &'static str)] = if forced == "warp" {
            &[(D3D_DRIVER_TYPE_WARP, "d2d/warp")]
        } else {
            &[
                (D3D_DRIVER_TYPE_HARDWARE, "d2d/hardware"),
                (D3D_DRIVER_TYPE_WARP, "d2d/warp"),
            ]
        };
        for &(driver, name) in drivers {
            if let Ok(d) = unsafe { D2d::new(hwnd, driver, name, store) } {
                return Self::D2d(Box::new(d));
            }
        }
        Self::Gdi { retry_at: None }
    }
    fn name(&self) -> &'static str {
        match self {
            Self::D2d(d) => d.name,
            Self::Gdi { .. } => "gdi",
        }
    }
}
// 位图可能是缩小过的预览，宽高仍是原图坐标。
type AssetBitmap = (Option<ID2D1Bitmap1>, u32, u32);

struct D2d {
    name: &'static str,
    ctx: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    target: Option<ID2D1Bitmap1>,
    bitmap: Option<(ID2D1Bitmap1, u32, u32)>,
    photos: HashMap<u64, AssetBitmap>,
    thumbnails: HashMap<u64, AssetBitmap>,
    max_bitmap_size: u32,
    write: IDWriteFactory,
    formats: TextFormats,
    brushes: crate::render_canvas::Brushes,
    /// Signalled when the swap chain can take a frame without queueing it behind
    /// others; waiting on it keeps ink one frame behind the pointer at most.
    waitable: Option<HANDLE>,
    swap_flags: u32,
    /// `waitable` was already waited on for the next frame.
    ready: bool,
    ink: InkLayers,
    active_ink: ActiveInk,
    /// How long the last scene took to copy the live frame into its bitmap.
    upload_time: Duration,
    device: ID3D11Device,
    /// The two places a live frame can go; `self.bitmap` is the one in use.
    live: Option<LiveTexture>,
    copied: Option<(ID2D1Bitmap1, u32, u32)>,
    /// Which of the two `self.bitmap` is, if any.
    shown_way: Option<Upload>,
    upload_choice: UploadChoice,
    upload_adapter: Option<AdapterId>,
    pending_upload_cache: Option<CachedUpload>,
}
impl Drop for D2d {
    fn drop(&mut self) {
        if let Some(h) = self.waitable.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}
const BGRA_IGNORE: D2D1_PIXEL_FORMAT = D2D1_PIXEL_FORMAT {
    format: DXGI_FORMAT_B8G8R8A8_UNORM,
    alphaMode: D2D1_ALPHA_MODE_IGNORE,
};
impl D2d {
    /// 只统计程序持有的 BGRA 像素字节，不包含对齐、驱动驻留和系统合成。
    fn bitmap_payload(&self) -> String {
        let bytes = |bitmap: &ID2D1Bitmap1| {
            let size = unsafe { bitmap.GetPixelSize() };
            u64::from(size.width) * u64::from(size.height) * 4
        };
        let assets = |items: &HashMap<u64, AssetBitmap>| {
            items
                .values()
                .filter_map(|(bitmap, _, _)| bitmap.as_ref())
                .map(bytes)
                .sum::<u64>()
        };
        let swap = self.target.as_ref().map_or(0, bytes) * 2;
        let live = self
            .live
            .as_ref()
            .map_or(0, |texture| bytes(texture.bitmap()))
            + self
                .copied
                .as_ref()
                .map_or(0, |(bitmap, _, _)| bytes(bitmap));
        let photos = assets(&self.photos);
        let thumbnails = assets(&self.thumbnails);
        let ink: u64 = self.ink.0.values().map(|layer| bytes(&layer.bitmap)).sum();
        format!(
            "bitmap payload bytes swap={swap} live={live} photos={photos} thumbnails={thumbnails} ink={ink}"
        )
    }

    unsafe fn new(
        hwnd: HWND,
        driver: D3D_DRIVER_TYPE,
        name: &'static str,
        store: &Store,
    ) -> Result<Self> {
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let ctx = factory
                .CreateDevice(&dxgi)?
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let adapter = dxgi.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = adapter.GetParent()?;
            let forced = UploadChoice::forced();
            let upload_adapter = if forced.is_none() && driver == D3D_DRIVER_TYPE_HARDWARE {
                adapter
                    .GetDesc()
                    .ok()
                    .map(|desc| [desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision])
            } else {
                None
            };
            let cached =
                upload_adapter.and_then(|id| store.cached_upload()?.matches(id, SystemTime::now()));
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            // Prefer a waitable flip-discard chain; older systems get the plainer ones.
            let mut created = None;
            for (effect, flags) in [
                (DXGI_SWAP_EFFECT_FLIP_DISCARD, desc.Flags),
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, desc.Flags),
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 0),
            ] {
                desc.SwapEffect = effect;
                desc.Flags = flags;
                match dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) {
                    Ok(s) => {
                        created = Some(Ok(s));
                        break;
                    }
                    Err(e) => created = Some(Err(e)),
                }
            }
            let swap = created.expect("swap chain attempted")?;
            // The default queue of three frames puts ink 30-50 ms behind the pen
            // while camera frames keep it full. Hold it to one.
            let waitable = if desc.Flags != 0 {
                swap.cast::<IDXGISwapChain2>().ok().and_then(|s2| {
                    s2.SetMaximumFrameLatency(1).ok()?;
                    let h = s2.GetFrameLatencyWaitableObject();
                    (!h.is_invalid()).then_some(h)
                })
            } else {
                None
            };
            if waitable.is_none()
                && let Ok(d1) = dxgi.cast::<IDXGIDevice1>()
            {
                let _ = d1.SetMaximumFrameLatency(1);
            }
            let _ = dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let write = DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)?;
            let max_bitmap_size = ctx.GetMaximumBitmapSize();
            let mut r = Self {
                name,
                ctx,
                swap,
                target: None,
                bitmap: None,
                photos: HashMap::new(),
                thumbnails: HashMap::new(),
                max_bitmap_size,
                write,
                formats: HashMap::new(),
                brushes: Default::default(),
                waitable,
                swap_flags: desc.Flags,
                ready: false,
                ink: InkLayers::default(),
                active_ink: ActiveInk::default(),
                upload_time: Duration::ZERO,
                device,
                live: None,
                copied: None,
                shown_way: None,
                upload_choice: UploadChoice::new(forced.or(cached)),
                upload_adapter,
                pending_upload_cache: None,
            };
            r.bind_target()?;
            Ok(r)
        }
    }
    /// Block until the swap chain can take a frame without queueing it, once per
    /// frame. Bounded so a stalled compositor cannot freeze the window.
    fn wait_ready(&mut self) {
        if let (false, Some(h)) = (self.ready, self.waitable) {
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObjectEx(
                    h.0,
                    SWAP_WAIT_MAX.as_millis() as u32,
                    1,
                );
            }
        }
        self.ready = true;
    }
    unsafe fn bind_target(&mut self) -> Result<()> {
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: BGRA_IGNORE,
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let target = self
                .ctx
                .CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.ctx.SetTarget(&target);
            self.target = Some(target);
            Ok(())
        }
    }
    unsafe fn resize(&mut self) -> Result<()> {
        unsafe {
            self.ctx.SetTarget(None::<&ID2D1Image>);
            self.target = None;
            self.swap.ResizeBuffers(
                0,
                0,
                0,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(self.swap_flags as i32),
            )?;
            self.bind_target()
        }
    }
    fn bitmap_for(ctx: &ID2D1DeviceContext, f: &Frame) -> Result<ID2D1Bitmap1> {
        let (pitch, data) = f.bgra()?;
        // 此格式每个像素占四字节。创建时直接复制已校验的全部行。
        unsafe {
            let p = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: BGRA_IGNORE,
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            ctx.CreateBitmap(
                D2D_SIZE_U {
                    width: f.width,
                    height: f.height,
                },
                Some(data.as_ptr().cast()),
                pitch,
                &p,
            )
        }
    }

    fn update_bitmap(bitmap: &ID2D1Bitmap1, frame: &Frame) -> Result<()> {
        let (pitch, data) = frame.bgra()?;
        // 目标矩形为空时 D2D 按目标位图的实际尺寸读取，不能只依赖缓存的尺寸。
        let size = unsafe { bitmap.GetPixelSize() };
        if (size.width, size.height) != (frame.width, frame.height) {
            return Err(E_INVALIDARG.into());
        }
        // 缓存位图均由 bitmap_for 创建，像素格式固定为 BGRA。
        unsafe { bitmap.CopyFromMemory(None, data.as_ptr().cast(), pitch) }
    }

    fn upload_asset(
        &self,
        id: u64,
        frame: &Frame,
        previous: Option<&ID2D1Bitmap1>,
    ) -> Result<AssetBitmap> {
        let preview = bitmap_preview(frame, self.max_bitmap_size);
        let pixels = preview.as_ref().unwrap_or(frame);
        let result = if let Some(bitmap) = previous {
            Self::update_bitmap(bitmap, pixels).map(|()| bitmap.clone())
        } else {
            Self::bitmap_for(&self.ctx, pixels)
        };
        let bitmap = match result {
            Ok(bitmap) => Some(bitmap),
            Err(e) => {
                if e.code() == D2DERR_RECREATE_TARGET {
                    return Err(e);
                }
                unsafe { self.device.GetDeviceRemovedReason() }?;
                // 记住失败的单张素材，防止每次绘制反复上传。
                crate::diagnostic!("image {id} bitmap unavailable: {e}");
                None
            }
        };
        Ok((bitmap, frame.width, frame.height))
    }

    fn clear_live(&mut self) {
        self.bitmap = None;
        self.live = None;
        self.copied = None;
        self.shown_way = None;
    }

    /// 更新指定的上传资源。新建资源的耗时不计入测速。
    fn upload_live(&mut self, f: &Frame, way: Upload, stale: bool) -> Result<bool> {
        let fresh;
        match way {
            Upload::Texture => {
                fresh = self
                    .live
                    .as_ref()
                    .is_none_or(|live| live.dimensions() != (f.width, f.height));
                if fresh {
                    self.live = Some(LiveTexture::new(
                        &self.device,
                        &self.ctx,
                        f.width,
                        f.height,
                    )?);
                }
                let live = self.live.as_ref().unwrap();
                if fresh || stale {
                    live.upload(&f.data)?;
                }
                self.bitmap = Some((live.bitmap().clone(), f.width, f.height));
            }
            Upload::Copy => {
                fresh = self
                    .copied
                    .as_ref()
                    .is_none_or(|(_, w, h)| (*w, *h) != (f.width, f.height));
                if fresh {
                    self.copied = Some((Self::bitmap_for(&self.ctx, f)?, f.width, f.height));
                } else if stale {
                    Self::update_bitmap(&self.copied.as_ref().unwrap().0, f)?;
                }
                self.bitmap = self.copied.clone();
            }
        }
        self.shown_way = Some(way);
        Ok(fresh)
    }

    fn show_live(&mut self, f: &Frame, upload: bool) -> Result<()> {
        // 坏帧不能被当作显卡故障，不能污染测速结果或触发另一条上传路径。
        if f.bgra().is_err() {
            self.clear_live();
            return Ok(());
        }
        if self
            .bitmap
            .as_ref()
            .is_some_and(|(_, w, h)| (*w, *h) != (f.width, f.height))
        {
            self.clear_live();
        }
        if !upload && self.bitmap.is_some() {
            return Ok(());
        }
        let mut save_choice = false;
        loop {
            let way = self.upload_choice.next();
            let stale = upload || self.shown_way != Some(way);
            let started = (upload && self.upload_choice.chosen().is_none()).then(Instant::now);
            let fresh = match self.upload_live(f, way, stale) {
                Ok(fresh) => fresh,
                Err(e) if way == Upload::Texture => {
                    if e.code() == D2DERR_RECREATE_TARGET {
                        return Err(e);
                    }
                    unsafe { self.device.GetDeviceRemovedReason() }?;
                    crate::diagnostic!("live texture unavailable, copying frames instead: {e}");
                    self.upload_choice.refuse(way);
                    save_choice = true;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if !fresh
                && let Some(started) = started
                && let Some(report) = self.upload_choice.record(way, started.elapsed())
            {
                crate::diagnostic!("{report}");
                save_choice = true;
            }
            if let Some(chosen) = self.upload_choice.chosen() {
                // 最后一轮测速可能上传到了落选资源，先切回胜出的路径再释放。
                if chosen != way {
                    continue;
                }
                match chosen {
                    Upload::Texture => self.copied = None,
                    Upload::Copy => self.live = None,
                }
                if save_choice && let Some(adapter) = self.upload_adapter {
                    self.pending_upload_cache =
                        Some(CachedUpload::new(adapter, chosen, SystemTime::now()));
                }
            }
            return Ok(());
        }
    }
    /// Draw `shown`; `upload` the live frame first when it is new.
    unsafe fn scene(&mut self, shown: Shown, upload: bool, measure: bool) -> Result<()> {
        let Shown {
            live,
            outline,
            inkless,
            images,
            failed_images,
            fresh,
            thumbnails,
            session,
            model,
            drag,
            drag_point,
            countdown,
            tips,
            moving,
            erasers,
        } = shown;
        unsafe {
            let uploading = measure.then(Instant::now);
            if let Some(f) = live {
                self.show_live(f, upload)?;
            } else {
                self.clear_live();
            }
            if let Some(uploading) = uploading {
                self.upload_time = uploading.elapsed();
            }
            let vr = model.video_rect();
            let cells = regions(session, vr);
            let on_screen = |id| cells.iter().any(|(i, _)| i.source == Source::Photo(id));
            self.photos.retain(|id, _| on_screen(*id));
            for (id, f) in images.iter().filter(|(id, _)| on_screen(**id)) {
                let mut previous = None;
                if let Some((bitmap, w, h)) = self.photos.get(id) {
                    if !fresh.contains(id) {
                        continue;
                    }
                    if (*w, *h) == (f.width, f.height) {
                        let Some(bitmap) = bitmap else {
                            continue;
                        };
                        previous = Some(bitmap);
                    }
                }
                let bitmap = self.upload_asset(*id, f, previous)?;
                self.photos.insert(*id, bitmap);
            }
            self.thumbnails.retain(|id, _| thumbnails.contains_key(id));
            for (id, f) in thumbnails {
                if !self.thumbnails.contains_key(id) {
                    let bitmap = self.upload_asset(*id, f, None)?;
                    self.thumbnails.insert(*id, bitmap);
                }
            }
            self.wait_ready();
            let preview = countdown.map(|_| countdown_preview(session));
            let cells = if let Some(preview) = &preview {
                regions(preview, vr)
            } else {
                cells
            };
            let session = preview.as_ref().unwrap_or(session);
            let texture = |source| match source {
                Source::Live => self.bitmap.as_ref().map(|(bmp, w, h)| (bmp, *w, *h)),
                Source::Photo(id) => self
                    .photos
                    .get(&id)
                    .and_then(|(bmp, w, h)| bmp.as_ref().map(|bmp| (bmp, *w, *h))),
            };
            let mut c = D2dCanvas {
                ctx: &self.ctx,
                write: &self.write,
                formats: &mut self.formats,
                brushes: self.brushes.clone(),
            };
            for (i, r) in &cells {
                if countdown.is_some() || inkless == Some(i.id) {
                    continue;
                }
                if let Some((_, w, h)) = texture(i.source) {
                    let moving = moving.contains(&i.id);
                    self.ink.update(
                        &mut c,
                        self.target.as_ref(),
                        i,
                        *r,
                        (w as f32, h as f32),
                        moving,
                    )?;
                }
            }
            self.ink
                .retain(|id| inkless != Some(id) && cells.iter().any(|(i, _)| i.id == id));
            self.active_ink.0.retain(|id, _| {
                countdown.is_none()
                    && cells.iter().any(|(i, _)| {
                        inkless != Some(i.id) && i.pending().any(|(_, s)| s.id == *id)
                    })
            });
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&identity());
            let bg = model.appearance.video_bg();
            self.ctx.Clear(Some(&D2D1_COLOR_F {
                r: bg.r() as f32 / 255.0,
                g: bg.g() as f32 / 255.0,
                b: bg.b() as f32 / 255.0,
                a: 1.0,
            }));
            for (i, r) in cells {
                self.ctx.PushAxisAlignedClip(
                    &crate::render_canvas::rect(r),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                if let Some((bmp, w, h)) = texture(i.source) {
                    let matrix = transform_matrix(i, r, w as f32, h as f32);
                    self.ctx.SetTransform(&matrix);
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&D2D_RECT_F {
                            left: 0.0,
                            top: 0.0,
                            right: w as f32,
                            bottom: h as f32,
                        }),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                    self.ctx.SetTransform(&identity());
                    if countdown.is_none() && inkless != Some(i.id) {
                        self.ink.draw(&self.ctx, i.id);
                        let v = InkView::new(i, r, w as f32, h as f32);
                        for (pointer, s) in i.pending() {
                            self.active_ink.draw(&mut c, &v, s, tip_of(tips, pointer));
                        }
                    }
                } else {
                    if i.source == Source::Live {
                        model.draw_live_placeholder(&mut c, r);
                    } else if let Source::Photo(id) = i.source {
                        let failed = self.photos.contains_key(&id) || failed_images.contains(&id);
                        // 高清页就绪前先用已上传的同页缩略图，不按缩略图尺寸绘制批注。
                        if !failed
                            && model.is_pdf_page(id)
                            && let Some((Some(bitmap), w, h)) = self.thumbnails.get(&id)
                        {
                            self.ctx
                                .SetTransform(&transform_matrix(i, r, *w as f32, *h as f32));
                            self.ctx.DrawBitmap(
                                bitmap,
                                None,
                                1.,
                                D2D1_INTERPOLATION_MODE_LINEAR,
                                None,
                                None,
                            );
                            self.ctx.SetTransform(&identity());
                        } else {
                            c.text(model.image_status(id, failed), r, 20.0, Color(0xFFAAAAAA));
                        }
                    }
                }
                self.ctx.PopAxisAlignedClip();
            }
            let mut canvas = c;
            if let Some(countdown) = countdown {
                draw_countdown(&mut canvas, vr, countdown);
                self.ctx.EndDraw(None, None)?;
                self.ready = false;
                return self.swap.Present(1, DXGI_PRESENT(0)).ok();
            }
            if let Some(outline) = outline {
                let dip = model.metrics.radius / crate::theme::Metrics::BASE.radius;
                scan::draw_scan_outline(&mut canvas, outline, dip);
            }
            draw_erasers(&mut canvas, erasers);
            model.draw_chrome(&mut canvas, |id, r| {
                if let Some((Some(bmp), w, h)) = self.thumbnails.get(&id) {
                    let dest = fit_rect(*w, *h, r);
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&crate::render_canvas::rect(dest)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
            });
            draw_overlay(&mut canvas, model, session, drag, countdown);
            if let (Some((id, _, _)), Some(point)) = (drag, drag_point)
                && let Some(cell) = session.cells().iter().find(|cell| cell.id() == id)
                && let Some((bmp, w, h)) = texture(cell.instance.source)
            {
                let r = drag_thumbnail_rect(point);
                let dest = fit_rect(w, h, r);
                self.ctx.DrawBitmap(
                    bmp,
                    Some(&crate::render_canvas::rect(dest)),
                    0.9,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
                canvas.stroke_round_rect(r, 3.0, Color(0xFFFFFFFF), 2.0);
            }
            model.draw_info_dialog(&mut canvas);
            self.ctx.EndDraw(None, None)?;
            self.ready = false;
            self.swap.Present(1, DXGI_PRESENT(0)).ok()
        }
    }
}
fn bitmap_preview(frame: &Frame, max_bitmap_size: u32) -> Option<Frame> {
    let longest = frame.width.max(frame.height);
    if longest <= max_bitmap_size {
        return None;
    }
    let (pitch, pixels) = frame.bgra().ok()?;
    // 超过纹理上限才缩放，预览最长边最多 4096 像素。
    let limit = u64::from(max_bitmap_size.clamp(1, 4096));
    let scaled = |edge| (u64::from(edge) * limit / u64::from(longest)).max(1) as u32;
    let (width, height) = (scaled(frame.width), scaled(frame.height));
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    // 按预览像素取样，工作量只随输出尺寸增加。
    let sample = |pos: u32, from: u32, to: u32| {
        ((2 * u64::from(pos) + 1) * u64::from(from) / (2 * u64::from(to))) as usize
    };
    for y in 0..height {
        let row = sample(y, frame.height, height) * pitch as usize;
        for x in 0..width {
            let at = row + sample(x, frame.width, width) * 4;
            data.extend_from_slice(&pixels[at..at + 4]);
        }
    }
    Some(Frame {
        data,
        width,
        height,
    })
}
fn identity() -> Matrix3x2 {
    Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: 0.0,
        M32: 0.0,
    }
}
fn fit_rect(width: u32, height: u32, bounds: Rect) -> Rect {
    let (x, y, w, h) = layout::letterbox(
        width,
        height,
        bounds.w.max(0.0) as u32,
        bounds.h.max(0.0) as u32,
    );
    Rect::new(bounds.x + x as f32, bounds.y + y as f32, w as f32, h as f32)
}
fn drag_thumbnail_rect(point: Point) -> Rect {
    Rect::new(point.x - 90.0, point.y - 112.0, 180.0, 120.0)
}
unsafe fn gdi_thumbnail(hdc: HDC, frame: &Frame, bounds: Rect) {
    let Some((bmi, pixels)) = frame.dib() else {
        return;
    };
    unsafe {
        let r = fit_rect(frame.width, frame.height, bounds);
        StretchDIBits(
            hdc,
            r.x as i32,
            r.y as i32,
            r.w as i32,
            r.h as i32,
            0,
            0,
            frame.width as i32,
            frame.height as i32,
            Some(pixels.as_ptr().cast()),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}
fn transform_matrix(i: &Instance, r: Rect, w: f32, h: f32) -> Matrix3x2 {
    let map = i.transform.projection(w, h, r.w, r.h);
    let o = map.project(Point::default());
    let x = map.vector(1., 0.);
    let y = map.vector(0., 1.);
    Matrix3x2 {
        M11: x.x,
        M12: x.y,
        M21: y.x,
        M22: y.y,
        M31: r.x + o.x,
        M32: r.y + o.y,
    }
}
fn visible_cells(session: &Session) -> impl Iterator<Item = &crate::session::Cell> {
    let full = session.fullscreen_cell_id();
    session
        .cells()
        .iter()
        .filter(move |c| full.is_none() || full == Some(c.id()))
}

fn shows_live(session: &Session) -> bool {
    if session.comparison_active {
        visible_cells(session).any(|c| c.instance.source == Source::Live)
    } else {
        session.current().source == Source::Live
    }
}

fn regions(session: &Session, vr: Rect) -> Vec<(&Instance, Rect)> {
    if session.comparison_active {
        visible_cells(session)
            .map(|c| {
                (
                    &c.instance,
                    Rect::new(
                        vr.x + c.area.x * vr.w,
                        vr.y + c.area.y * vr.h,
                        c.area.w * vr.w,
                        c.area.h * vr.h,
                    ),
                )
            })
            .collect()
    } else {
        vec![(session.current(), vr)]
    }
}
thread_local! {
    /// Last mouse sample handed on, as GetMouseMovePointsEx reports it.
    static LAST_MOUSE: std::cell::Cell<Option<(i32, i32, u32)>> =
        const { std::cell::Cell::new(None) };
}

/// The mouse positions since the previous call with their times (ms), oldest
/// first, ending with the one in `lp`. WM_MOUSEMOVE is coalesced while the window is busy drawing; the
/// mouse history still holds every sample. With `replay` false this only marks
/// the current position as seen (a button press).
fn mouse_trail(hwnd: HWND, lp: LPARAM, replay: bool) -> Vec<(Point, f64)> {
    let here = Point {
        x: lp.0 as i16 as f32,
        y: (lp.0 >> 16) as i16 as f32,
    };
    let mut screen = POINT {
        x: here.x as i32,
        y: here.y as i32,
    };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut screen);
    }
    let time = unsafe { GetMessageTime() } as u32;
    // Display points are 16-bit; negative monitor coordinates wrap.
    let input = MOUSEMOVEPOINT {
        x: screen.x & 0xFFFF,
        y: screen.y & 0xFFFF,
        time,
        dwExtraInfo: 0,
    };
    let last = LAST_MOUSE.with(|l| l.replace(Some((input.x, input.y, time))));
    let mut trail = Vec::new();
    if let (true, Some((lx, ly, lt))) = (replay, last) {
        let mut buf = [MOUSEMOVEPOINT::default(); 64];
        let n = unsafe {
            GetMouseMovePointsEx(
                std::mem::size_of::<MOUSEMOVEPOINT>() as u32,
                &input,
                &mut buf,
                GMMP_USE_DISPLAY_POINTS,
            )
        };
        // Newest first, starting with `input` itself.
        for mp in buf.iter().take(n.max(0) as usize).skip(1) {
            if mp.time.wrapping_sub(lt) as i32 <= 0 && (mp.time != lt || (mp.x, mp.y) == (lx, ly)) {
                break;
            }
            let wrap = |v: i32| if v > 32767 { v - 65536 } else { v };
            let mut pt = POINT {
                x: wrap(mp.x),
                y: wrap(mp.y),
            };
            unsafe {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            trail.push((
                Point {
                    x: pt.x as f32,
                    y: pt.y as f32,
                },
                mp.time as f64,
            ));
        }
        trail.reverse();
    }
    trail.push((here, time as f64));
    trail
}

/// The least time a frame is reckoned to take to draw, and how much sooner
/// than a refresh it must be presented for the compositor to take it then.
/// Measured with examples/ink_latency on a 60 Hz screen: 3 ms often missed
/// the refresh and showed a frame a whole refresh late; 9 ms was later all
/// the time.
const FRAME_COST: Duration = Duration::from_millis(2);
const FRAME_MARGIN: Duration = Duration::from_millis(6);
const SWAP_WAIT_MAX: Duration = Duration::from_millis(100);
const INPUT_QUEUE: QUEUE_STATUS_FLAGS =
    QUEUE_STATUS_FLAGS(QS_POINTER | QS_MOUSEMOVE.0 | QS_MOUSEBUTTON.0 | QS_SENDMESSAGE.0);

/// 交换链未空出时也唤醒窗口线程处理输入。回调可能替换渲染器，
/// 因而每次派发后重新取等待句柄，且整个等待共享同一截止时间。
fn wait_for_swap(hwnd: HWND, deadline: Instant) {
    let mut measured = None;
    loop {
        let mut waitable = None;
        with_ui(|ui| {
            // ShowWindow 在输入回调中最小化时可能重入并错过 WM_SIZE。
            if ui.visible && !ui.minimized && unsafe { IsIconic(hwnd) }.as_bool() {
                ui.minimize();
            }
            if ui.visible
                && !ui.minimized
                && let Renderer::D2d(r) = &mut ui.renderer
                && !r.ready
            {
                waitable = r.waitable;
                r.ready = waitable.is_none();
            }
            if waitable.is_some() && measured.is_none() {
                ui.perf.set_enabled(ui.shared.logging_enabled());
                measured = ui.perf.start_timing();
            }
        });
        let Some(waitable) = waitable else {
            break;
        };
        if swap_woke_for_input(waitable, deadline) {
            pump_input(hwnd, Some(deadline));
            continue;
        }
        with_ui(|ui| {
            if let Renderer::D2d(r) = &mut ui.renderer
                && r.waitable == Some(waitable)
            {
                r.ready = true;
            }
        });
        break;
    }
    if let Some(measured) = measured {
        with_ui(|ui| ui.perf.add("swap-chain wait", measured.elapsed()));
    }
}

fn swap_woke_for_input(waitable: HANDLE, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return false;
    }
    let ms = left.as_nanos().div_ceil(1_000_000).min(u32::MAX as u128) as u32;
    let woke = unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&[waitable]),
            ms,
            INPUT_QUEUE,
            MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS(0),
        )
    };
    // 一个内核对象之后的返回值表示窗口消息；超时沿用原有呈现回退。
    woke.0 == WAIT_OBJECT_0.0 + 1
}

/// When the screen next refreshes, from the compositor's clock.
struct Refresh {
    until: Duration,
    period: Duration,
}

/// The compositor keeps the primary screen's time; on a screen refreshing
/// `hz` times a second, a clock that does not match it is none.
fn next_refresh(hz: Option<f32>) -> Option<Refresh> {
    let mut t = DWM_TIMING_INFO {
        cbSize: size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    let (mut now, mut freq) = (0i64, 0i64);
    unsafe {
        DwmGetCompositionTimingInfo(HWND::default(), &mut t).ok()?;
        QueryPerformanceCounter(&mut now).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
    }
    let period = t.qpcRefreshPeriod as i64;
    // Up to 50 ms a refresh; anything else is no clock to go by.
    if period <= 0 || freq <= 0 || period > freq / 20 {
        return None;
    }
    let ticks = period - (now - t.qpcVBlank as i64).rem_euclid(period);
    let secs = |ticks: i64| Duration::from_secs_f64(ticks as f64 / freq as f64);
    if let Some(hz) = hz
        && (secs(period).as_secs_f32() * hz - 1.0).abs() > 0.05
    {
        return None;
    }
    Some(Refresh {
        until: secs(ticks),
        period: secs(period),
    })
}

thread_local! {
    /// A high-resolution timer to wait on together with the message queue.
    static FRAME_TIMER: Option<HANDLE> = unsafe {
        use windows_sys::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
        };
        let h = CreateWaitableTimerExW(
            std::ptr::null(),
            std::ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        );
        (!h.is_null()).then_some(HANDLE(h))
    };
}

/// Until `at`, handle pointer input as it comes rather than all at once at
/// the end: each contact then knows when its last sample came, and a pen
/// that went quiet loses its guess on time.
fn wait_handling_input(hwnd: HWND, at: Instant) {
    use windows_sys::Win32::System::Threading::SetWaitableTimer;
    FRAME_TIMER.with(|timer| {
        // New input wakes the wait; input left in the queue does not, so a
        // message the pump leaves behind cannot keep it from sleeping.
        for _ in 0..64 {
            let Some(left) = at
                .checked_duration_since(Instant::now())
                .filter(|d| *d > Duration::from_micros(100))
            else {
                return;
            };
            let Some(timer) = timer else {
                break;
            };
            let due = -((left.as_nanos() / 100) as i64);
            unsafe {
                if SetWaitableTimer(timer.0, &due, 0, None, std::ptr::null(), 0) == 0 {
                    break;
                }
                let woke = MsgWaitForMultipleObjectsEx(
                    Some(&[*timer]),
                    u32::MAX,
                    INPUT_QUEUE,
                    MSG_WAIT_FOR_MULTIPLE_OBJECTS_EX_FLAGS(0),
                );
                if woke == WAIT_OBJECT_0 {
                    return;
                }
            }
            pump_input(hwnd, Some(at));
        }
        if let Some(left) = at.checked_duration_since(Instant::now()) {
            thread::sleep(left);
        }
    });
}

/// Window messages carrying pointer input, handled before a frame is drawn.
fn pump_input(hwnd: HWND, deadline: Option<Instant>) {
    let mut msg = MSG::default();
    for (first, last) in [
        (WM_MOUSEFIRST, WM_MOUSELAST),
        (WM_POINTERUPDATE, WM_POINTERUP),
    ] {
        for _ in 0..256 {
            if deadline.is_some_and(|at| Instant::now() >= at) {
                return;
            }
            if !unsafe { PeekMessageW(&mut msg, Some(hwnd), first, last, PM_REMOVE) }.as_bool() {
                break;
            }
            unsafe {
                DispatchMessageW(&msg);
            }
        }
    }
}

/// 将画面中的墨迹坐标转换为窗口像素。
struct InkView {
    map: Projection,
    r: Rect,
}
impl InkView {
    fn new(i: &Instance, r: Rect, w: f32, h: f32) -> Self {
        Self {
            map: i.transform.projection(w, h, r.w, r.h),
            r,
        }
    }
    /// 以窗口像素保守包围整笔轮廓，含平滑、压感、连接处和抗锯齿。
    fn coverage(&self, bounds: StrokeBounds) -> Option<Rect> {
        let r = self.r;
        let (a, b) = (self.map.project(bounds.min), self.map.project(bounds.max));
        let (dx, dy) = ((a.x - b.x).abs(), (a.y - b.y).abs());
        // Catmull-Rom 对应的贝塞尔控制点最多超出采样范围的 1/6。
        // 半径也随曲线插值，轮廓法线最长再放大 1.25 倍，合计用 1.5 倍覆盖。
        let pad = bounds.radius * self.map.scale() * 1.5 + 2.0;
        let (px, py) = (dx / 6.0 + pad, dy / 6.0 + pad);
        let x = (r.x + a.x.min(b.x) - px).floor();
        let y = (r.y + a.y.min(b.y) - py).floor();
        let right = (r.x + a.x.max(b.x) + px).ceil();
        let bottom = (r.y + a.y.max(b.y) + py).ceil();
        // 极端坐标的浮点误差可能超过抗锯齿边距，回退到完整绘制。
        [x, y, right, bottom]
            .iter()
            .all(|v| v.abs() < 1.0e6)
            .then(|| Rect::new(x, y, right - x, bottom - y))
    }

    fn touches_clip(&self, i: &Instance, index: usize, clip: Rect) -> bool {
        i.strokes
            .bounds_at(index)
            .and_then(|b| self.coverage(b))
            .is_none_or(|cover| overlap(clip, cover).is_some())
    }

    /// 绘制随压感变化的笔画，从尖起笔过渡到正常笔宽。
    fn stroke(&self, c: &mut dyn Canvas, s: &Stroke, tip: Option<Point>) {
        let points: Vec<_> = (0..s.points.len()).map(|i| self.sample(s, i)).collect();
        let mut ink = crate::canvas::smooth_with(&points, INK_TOLERANCE);
        c.fill_union(&self.finish_outline(&mut ink, s, tip), Color(s.color));
    }

    fn sample(&self, s: &Stroke, i: usize) -> (f32, f32, f32) {
        let r = self.r;
        let q = self.map.project(s.points[i]);
        let pressure = s.pressure.get(i).or_else(|| s.pressure.last()).copied();
        let radius =
            s.width * self.map.scale() * 0.5 * pressure.map_or(1.0, crate::session::pressure_scale);
        (q.x + r.x, q.y + r.y, radius)
    }

    fn finish_outline(
        &self,
        ink: &mut Vec<(f32, f32, f32)>,
        s: &Stroke,
        tip: Option<Point>,
    ) -> Vec<Vec<(f32, f32)>> {
        taper_ink_start(
            ink,
            s.width * self.map.scale(),
            s.start_distance * self.map.scale(),
        );
        extend_ink_tip(ink, tip);
        crate::canvas::stroke_outline(ink, INK_TOLERANCE)
    }
}

fn extend_ink_tip(ink: &mut Vec<(f32, f32, f32)>, tip: Option<Point>) {
    // 预测点只延长当前轮廓，末端收细。
    if let (Some(t), Some(&(x, y, radius))) = (tip, ink.last())
        && ink.len() > 1
        && (t.x - x).hypot(t.y - y) > INK_TOLERANCE
    {
        ink.push((t.x, t.y, radius * 0.2));
    }
}

/// 在视图和压感前缀未变时，复用已稳定的中心线及重复帧的 D2D 路径。
#[derive(Default)]
struct ActiveInk(HashMap<u64, ActiveStroke>);

struct ActiveStroke {
    view: (Projection, Rect, bool),
    samples: usize,
    curve: crate::canvas::LiveSmoothing,
    scratch: Vec<(f32, f32, f32)>,
    tip: Option<Point>,
    sections: Vec<Option<ID2D1Geometry>>,
    cut: usize,
    geometry_groups: Option<bool>,
    geometry: Option<ID2D1Geometry>,
    too_complex: bool,
}

impl ActiveInk {
    fn draw(&mut self, c: &mut D2dCanvas<'_>, view: &InkView, s: &Stroke, tip: Option<Point>) {
        const CONTACTS: usize = 8;
        const POINTS: usize = 16_384;
        const PREFIX_VERTICES: usize = 32_768;
        let count = s.points.len();
        if count > POINTS || (self.0.len() >= CONTACTS && !self.0.contains_key(&s.id)) {
            self.0.remove(&s.id);
            view.stroke(c, s, tip);
            return;
        }
        let key = (view.map, view.r, !s.pressure.is_empty());
        let new = || ActiveStroke {
            view: key,
            samples: 0,
            curve: crate::canvas::LiveSmoothing::new(INK_TOLERANCE),
            scratch: Vec::new(),
            tip: None,
            sections: Vec::new(),
            cut: 0,
            geometry_groups: None,
            geometry: None,
            too_complex: false,
        };
        let cached = self.0.entry(s.id).or_insert_with(new);
        if cached.view != key || cached.samples > count {
            *cached = new();
        }
        if cached.too_complex {
            view.stroke(c, s, tip);
            return;
        }
        if cached.samples == count
            && cached.tip == tip
            && let Some(geometry) = &cached.geometry
        {
            c.fill_geometry(geometry, Color(s.color));
            return;
        }
        cached
            .curve
            .extend((cached.samples..count).map(|i| view.sample(s, i)));
        cached.samples = count;
        cached.tip = tip;
        cached.geometry = cached.build_geometry(
            c,
            s.width * view.map.scale(),
            s.start_distance * view.map.scale(),
        );
        if let Some(geometry) = &cached.geometry {
            c.fill_geometry(geometry, Color(s.color));
        } else {
            view.stroke(c, s, tip);
        }
        if cached.curve.stable().len() > PREFIX_VERTICES {
            // 极端的密集转折仍按原算法绘制，长时间保留的几何数据有上限。
            *cached = new();
            cached.too_complex = true;
        }
    }
}

impl ActiveStroke {
    fn build_geometry(
        &mut self,
        canvas: &D2dCanvas<'_>,
        width: f32,
        start_distance: f32,
    ) -> Option<ID2D1Geometry> {
        if self.geometry_groups == Some(false) {
            return self.whole_geometry(canvas, width, start_distance);
        }
        use crate::canvas::stroke_outline_chunk;
        const CHUNK_POINTS: usize = 64;
        let xy = |p: [f32; 3]| (p[0], p[1]);
        let gap = |a: [f32; 3], b: [f32; 3]| (a[0] - b[0]).hypot(a[1] - b[1]);
        let stable = self.curve.stable();
        let mut end = self.cut + CHUNK_POINTS;
        while end + 1 < stable.len() {
            // 不在重合点组内切开。两侧各保留一个稳定点用于计算接缝法线。
            if gap(stable[end - 1], stable[end]) < 1e-3 || gap(stable[end], stable[end + 1]) < 1e-3
            {
                end += 1;
                continue;
            }
            self.scratch.clear();
            self.scratch
                .extend(stable[self.cut..=end].iter().map(|&[x, y, r]| (x, y, r)));
            if self.sections.is_empty()
                && !taper_ink_start(&mut self.scratch, width, start_distance)
            {
                end += CHUNK_POINTS;
                continue;
            }
            let before = self.cut.checked_sub(1).map(|i| xy(stable[i]));
            let outline = stroke_outline_chunk(
                &self.scratch,
                INK_TOLERANCE,
                before,
                Some(xy(stable[end + 1])),
            );
            let path = canvas.path_geometry(&outline, D2D1_FILL_MODE_WINDING)?;
            self.sections.push(Some(path.into()));
            self.cut = end;
            end += CHUNK_POINTS;
        }

        let before = self.cut.checked_sub(1).map(|i| xy(stable[i]));
        self.curve.write_from(self.cut, &mut self.scratch);
        if self.sections.is_empty() {
            taper_ink_start(&mut self.scratch, width, start_distance);
        }
        extend_ink_tip(&mut self.scratch, self.tip);
        let outline = stroke_outline_chunk(&self.scratch, INK_TOLERANCE, before, None);
        let tail = canvas.path_geometry(&outline, D2D1_FILL_MODE_WINDING)?;
        if self.sections.is_empty() {
            return Some(tail.into());
        }
        // 同一次填充合成全部片段，避免半透明笔迹在接缝或折返时叠色。
        self.sections.push(Some(tail.into()));
        let group = unsafe {
            canvas.ctx.GetFactory().and_then(|factory| {
                factory.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &self.sections)
            })
        };
        self.sections.pop();
        if self.geometry_groups.is_none() {
            // 部分兼容层能创建组，却没有实现组的填充。只在首组检查其面积。
            self.geometry_groups = Some(group.as_ref().is_ok_and(|group| unsafe {
                group
                    .ComputeArea(None, INK_TOLERANCE)
                    .is_ok_and(|area| area > 0.0)
            }));
            if self.geometry_groups == Some(false) {
                self.sections.clear();
                self.cut = 0;
                return self.whole_geometry(canvas, width, start_distance);
            }
        }
        group.ok().map(Into::into)
    }

    fn whole_geometry(
        &mut self,
        canvas: &D2dCanvas<'_>,
        width: f32,
        start_distance: f32,
    ) -> Option<ID2D1Geometry> {
        self.curve.write_from(0, &mut self.scratch);
        taper_ink_start(&mut self.scratch, width, start_distance);
        extend_ink_tip(&mut self.scratch, self.tip);
        let outline = crate::canvas::stroke_outline(&self.scratch, INK_TOLERANCE);
        canvas
            .path_geometry(&outline, D2D1_FILL_MODE_WINDING)
            .map(Into::into)
    }
}

fn taper_ink_start(ink: &mut Vec<(f32, f32, f32)>, width: f32, start_distance: f32) -> bool {
    let taper = ink_taper_width(width, INK_TOLERANCE);
    if start_distance >= taper {
        return true;
    }
    let Some(&first) = ink.first() else {
        return false;
    };
    if !ink
        .iter()
        .skip(1)
        .any(|&(x, y, _)| (x - first.0).hypot(y - first.1) > INK_TOLERANCE)
    {
        // 轻点保留完整的圆点。
        return false;
    }

    let mut previous = first;
    let mut distance = start_distance;
    let mut full_width = None;
    let mut complete = false;
    for (index, point) in ink.iter_mut().enumerate() {
        let original = *point;
        let segment = (point.0 - previous.0).hypot(point.1 - previous.1);
        let next = distance + segment;
        if next >= taper {
            complete = true;
            // 快笔的首段可能跨过整个渐粗范围，在到达正常线宽处插入采样点。
            if next > taper {
                let t = (taper - distance) / segment;
                full_width = Some((
                    index,
                    (
                        previous.0 + (point.0 - previous.0) * t,
                        previous.1 + (point.1 - previous.1) * t,
                        previous.2 + (point.2 - previous.2) * t,
                    ),
                ));
            }
            break;
        }
        point.2 *= ink_taper_factor(next, taper);
        distance = next;
        previous = original;
    }
    if let Some((index, point)) = full_width {
        ink.insert(index, point);
    }
    complete
}

/// Everything a frame shows.
struct Shown<'a> {
    /// The live camera frame, if any, or what a scan shows in its place.
    live: Option<&'a Frame>,
    /// The sheet a scan follows, in window pixels.
    outline: Option<&'a [(f32, f32)]>,
    /// The picture whose ink a scan hides.
    inkless: Option<u64>,
    images: &'a BTreeMap<u64, Frame>,
    failed_images: &'a BTreeSet<u64>,
    /// Pictures whose pixels changed since the last render (video frames).
    fresh: &'a BTreeSet<u64>,
    thumbnails: &'a BTreeMap<u64, Frame>,
    session: &'a Session,
    model: &'a Model,
    /// A thumbnail being dragged, and where to.
    drag: Option<(u64, Area, bool)>,
    drag_point: Option<Point>,
    countdown: Option<(Instant, u8)>,
    /// Where each pen tip writing will be (see `ink_predict`).
    tips: &'a [(u32, Point)],
    /// The pictures a gesture is moving.
    moving: &'a [u64],
    /// Each eraser, where it is and how wide and high.
    erasers: &'a [(Point, (f32, f32))],
}

/// The original's eraser (CornerRadiusRectangleEraserViewBuilder): a pale
/// rounded block with a soft edge, a bright rim and two grip slots, drawn 30
/// by 45 and stretched to the eraser, centred on where it is.
fn draw_erasers(c: &mut dyn Canvas, erasers: &[(Point, (f32, f32))]) {
    for &(p, (w, h)) in erasers {
        let (sx, sy) = (w / 30.0, h / 45.0);
        let k = sx.min(sy);
        let at = |x: f32, y: f32, rw: f32, rh: f32| {
            Rect::new(
                p.x - w * 0.5 + x * sx,
                p.y - h * 0.5 + y * sy,
                rw * sx,
                rh * sy,
            )
        };
        c.fill_round_rect(at(0.0, 0.0, 30.0, 45.0), 5.0 * k, Color(0x3300_0000));
        c.fill_round_rect(at(1.0, 1.0, 28.0, 43.0), 4.0 * k, Color(0xFFF2_EEEB));
        c.stroke_round_rect(
            at(1.333, 1.333, 27.333, 42.333),
            3.75 * k,
            Color(0x4CFF_FFFF),
            0.667 * k,
        );
        for x in [9.0, 16.0] {
            c.fill_round_rect(at(x, 13.667, 5.0, 18.0), 2.5 * k, Color(0x4CFF_FFFF));
            c.fill_round_rect(at(x + 1.0, 14.667, 3.0, 16.0), 1.5 * k, Color(0x2600_0000));
        }
    }
}

/// The predicted tip of the stroke `pointer` draws.
fn tip_of(tips: &[(u32, Point)], pointer: u32) -> Option<Point> {
    tips.iter().find(|(p, _)| *p == pointer).map(|(_, t)| *t)
}

/// Every stroke of one picture, drawn afresh. `tips` extend the strokes being
/// drawn to where their pens are predicted to be.
fn draw_ink(c: &mut dyn Canvas, i: &Instance, r: Rect, w: f32, h: f32, tips: &[(u32, Point)]) {
    let v = InkView::new(i, r, w, h);
    for s in &i.strokes {
        v.stroke(c, s, None);
    }
    for (pointer, s) in i.pending() {
        v.stroke(c, s, tip_of(tips, pointer));
    }
}

/// The finished strokes of each picture on screen, drawn once into a bitmap
/// over its region and reused while the strokes and the view stay the same.
/// Tessellating a full board takes 10 ms or more; this way a frame only
/// tessellates the stroke being drawn. While a gesture pans or zooms the
/// picture, the bitmap is moved and scaled along with it instead, and drawn
/// afresh only when ink it does not hold comes into sight.
#[derive(Default)]
struct InkLayers(HashMap<u64, InkLayer>);
struct InkLayer {
    bitmap: ID2D1Bitmap1,
    /// Window pixel of the top-left corner, whole so that drawing the bitmap
    /// back does not resample it.
    origin: (f32, f32),
    size: (u32, u32),
    /// What it was drawn for: the view, the region and the picture size.
    view: (ViewTransform, Rect, (f32, f32)),
    /// Picture to window pixels as it was drawn.
    matrix: Matrix3x2,
    /// 已绘制笔画的数量及用于校验该前缀的标记。
    drawn: usize,
    prefix: Option<(u64, u64)>,
    /// Picture pixels its strokes cover, their width included.
    ink: Option<Rect>,
    /// Where a gesture moved it since: old window pixels to new ones.
    moved: Option<Matrix3x2>,
}
/// Room the layer keeps on each side while a gesture moves it, as a fraction
/// of its region: pans this far, and zooming out to two thirds, need no
/// redraw.
const MOVING_MARGIN: f32 = 0.25;

/// The box `m` takes `r` to.
fn map_rect(m: &Matrix3x2, r: Rect) -> Rect {
    let corners = [
        (r.x, r.y),
        (r.right(), r.y),
        (r.x, r.bottom()),
        (r.right(), r.bottom()),
    ]
    .map(|(x, y)| (x * m.M11 + y * m.M21 + m.M31, x * m.M12 + y * m.M22 + m.M32));
    let (mut lo, mut hi) = (corners[0], corners[0]);
    for (x, y) in corners {
        lo = (lo.0.min(x), lo.1.min(y));
        hi = (hi.0.max(x), hi.1.max(y));
    }
    Rect::new(lo.0, lo.1, hi.0 - lo.0, hi.1 - lo.1)
}
fn overlap(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let (right, bottom) = (a.right().min(b.right()), a.bottom().min(b.bottom()));
    (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
}
fn holds(outer: Rect, inner: Rect) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && outer.right() >= inner.right()
        && outer.bottom() >= inner.bottom()
}
fn invert(m: &Matrix3x2) -> Option<Matrix3x2> {
    let det = m.M11 * m.M22 - m.M12 * m.M21;
    if det.abs() < 1e-12 {
        return None;
    }
    let (a, b, c, d) = (m.M22 / det, -m.M12 / det, -m.M21 / det, m.M11 / det);
    Some(Matrix3x2 {
        M11: a,
        M12: b,
        M21: c,
        M22: d,
        M31: -(m.M31 * a + m.M32 * c),
        M32: -(m.M31 * b + m.M32 * d),
    })
}
/// Picture pixels `strokes` cover, their width included.
fn ink_box(strokes: &[Stroke]) -> Option<Rect> {
    let mut b: Option<(f32, f32, f32, f32)> = None;
    for s in strokes {
        let half = if s.pressure.is_empty() {
            s.width * 0.5
        } else {
            s.width * crate::session::pressure_scale(1.0) * 0.5
        };
        for p in &s.points {
            let e = b.get_or_insert((p.x, p.y, p.x, p.y));
            *e = (
                e.0.min(p.x - half),
                e.1.min(p.y - half),
                e.2.max(p.x + half),
                e.3.max(p.y + half),
            );
        }
    }
    b.map(|(x0, y0, x1, y1)| Rect::new(x0, y0, x1 - x0, y1 - y0))
}
fn union(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Some(Rect::new(
                x,
                y,
                a.right().max(b.right()) - x,
                a.bottom().max(b.bottom()) - y,
            ))
        }
        (a, None) => a,
        (None, b) => b,
    }
}

/// 计算离屏笔迹层在窗口中的区域。静止时只保留可见笔迹加抗锯齿边距，
/// 拖动时扩大到手势预留区，让连续平移不必每帧重建。
fn ink_layer_area(
    region: Rect,
    transform: &Matrix3x2,
    ink: Option<Rect>,
    moving: bool,
    max_bitmap_size: f32,
) -> Rect {
    let Some(ink) = ink else {
        return Rect::new(region.x, region.y, 1.0, 1.0);
    };
    let bounds = map_rect(transform, ink).inflate(2.0);
    let area = if moving {
        let near = Rect::new(
            region.x - region.w * MOVING_MARGIN,
            region.y - region.h * MOVING_MARGIN,
            region.w * (1.0 + 2.0 * MOVING_MARGIN),
            region.h * (1.0 + 2.0 * MOVING_MARGIN),
        );
        overlap(bounds, near)
    } else {
        overlap(bounds, region)
    };
    match area {
        None => Rect::new(region.x, region.y, 1.0, 1.0),
        Some(area) if area.w < max_bitmap_size && area.h < max_bitmap_size => area,
        Some(_) => region,
    }
}

#[derive(Clone, Copy)]
enum InkUpdate {
    Full,
    Append(usize),
    Erase(Rect),
}

impl InkLayer {
    fn area(&self) -> Rect {
        Rect::new(
            self.origin.0,
            self.origin.1,
            self.size.0 as f32,
            self.size.1 as f32,
        )
    }
    /// 擦除时按整数像素裁剪、清空，再按原叠放次序重画与该区相交的所有笔画。
    /// 已完成笔画之外的临时墨迹仍由主场景独立绘制。
    unsafe fn paint(
        &self,
        c: &mut D2dCanvas,
        target: Option<&ID2D1Bitmap1>,
        i: &Instance,
        update: InkUpdate,
    ) -> Result<()> {
        let (_, region, (w, h)) = self.view;
        let view = InkView::new(i, region, w, h);
        let start = if let InkUpdate::Append(n) = update {
            n
        } else {
            0
        };
        unsafe {
            c.ctx.SetTarget(&self.bitmap);
            c.ctx.BeginDraw();
            c.ctx
                .SetTransform(&Matrix3x2::translation(-self.origin.0, -self.origin.1));
            if let InkUpdate::Erase(clip) = update {
                c.ctx.PushAxisAlignedClip(
                    &crate::render_canvas::rect(clip),
                    D2D1_ANTIALIAS_MODE_ALIASED,
                );
            }
            if !matches!(update, InkUpdate::Append(_)) {
                c.ctx.Clear(Some(&D2D1_COLOR_F::default()));
            }
            for (k, stroke) in i.strokes.iter().enumerate().skip(start) {
                if let InkUpdate::Erase(clip) = update
                    && !view.touches_clip(i, k, clip)
                {
                    continue;
                }
                view.stroke(c, stroke, None);
            }
            if matches!(update, InkUpdate::Erase(_)) {
                c.ctx.PopAxisAlignedClip();
            }
            let done = c.ctx.EndDraw(None, None);
            c.ctx.SetTransform(&identity());
            match target {
                Some(t) => c.ctx.SetTarget(t),
                None => c.ctx.SetTarget(None::<&ID2D1Image>),
            }
            done
        }
    }

    /// How to draw this layer now that a gesture moved `i`, if it still holds
    /// all the ink in sight: `Some(None)` when it has not moved.
    fn follow(
        &self,
        i: &Instance,
        r: Rect,
        image: (f32, f32),
        now: &Matrix3x2,
    ) -> Option<Option<Matrix3x2>> {
        let (was, region, size) = self.view;
        let t = &i.transform;
        if region != r
            || size != image
            || (was.quarter_turns, was.mirror) != (t.quarter_turns, t.mirror)
            || i.strokes.len() != self.drawn
            || i.ink_prefix(self.drawn) != self.prefix
        {
            return None;
        }
        if was == *t {
            return Some(None);
        }
        let m = invert(&self.matrix)? * *now;
        let sight = self
            .ink
            .and_then(|b| overlap(map_rect(now, b).inflate(2.0), r));
        sight
            .is_none_or(|sight| holds(map_rect(&m, self.area()).inflate(0.5), sight))
            .then_some(Some(m))
    }
}
impl InkLayers {
    /// 更新已完成笔画的位图。视图不变时追加新笔画或局部重画擦除区域；
    /// 平移缩放期间尽量沿用原位图，无法验证缓存时重新绘制。须在帧外调用。
    unsafe fn update(
        &mut self,
        c: &mut D2dCanvas,
        target: Option<&ID2D1Bitmap1>,
        i: &Instance,
        r: Rect,
        image: (f32, f32),
        moving: bool,
    ) -> Result<()> {
        let view = (i.transform, r, image);
        if i.strokes.is_empty() {
            self.0.remove(&i.id);
            return Ok(());
        }
        let now = transform_matrix(i, r, image.0, image.1);
        let mut prefix = None;
        if let Some(l) = self.0.get_mut(&i.id) {
            if moving && let Some(moved) = l.follow(i, r, image, &now) {
                l.moved = moved;
                return Ok(());
            }
            if l.view == view && l.moved.is_none() {
                if i.ink_prefix(l.drawn) == l.prefix {
                    if l.drawn == i.strokes.len() {
                        return Ok(());
                    }
                    prefix = Some(l.drawn);
                } else if !moving
                    && let Some(bounds) = l.prefix.and_then(|key| i.strokes.erased_since(key))
                    && let Some(area) = InkView::new(i, r, image.0, image.1).coverage(bounds)
                {
                    // 只有擦除时旧位图仍足够大，保留其原点和大小。视口外的改动只更新标记。
                    if let Some(clip) = overlap(l.area(), area) {
                        unsafe {
                            l.paint(c, target, i, InkUpdate::Erase(clip))?;
                        }
                    }
                    l.drawn = i.strokes.len();
                    l.prefix = i.ink_prefix(l.drawn);
                    return Ok(());
                }
            }
        }
        let old = self.0.get(&i.id);
        let ink = match (old, prefix) {
            (Some(l), Some(n)) => union(l.ink, ink_box(&i.strokes[n..])),
            _ => ink_box(&i.strokes),
        };
        let max = unsafe { c.ctx.GetMaximumBitmapSize() } as f32 - 2.0;
        let area = ink_layer_area(r, &now, ink, moving, max);
        let origin = (area.x.floor(), area.y.floor());
        let size = (
            (area.right().ceil() - origin.0).max(1.0) as u32,
            (area.bottom().ceil() - origin.1).max(1.0) as u32,
        );
        let kept = prefix.filter(|&n| {
            let Some(l) = old else {
                return false;
            };
            let Some(new_ink) = ink_box(&i.strokes[n..]) else {
                return false;
            };
            l.origin == origin
                && l.size == size
                && holds(l.area(), map_rect(&now, new_ink).inflate(2.0))
        });
        unsafe {
            let bitmap = match old {
                Some(l) if l.size == size => l.bitmap.clone(),
                _ => c.ctx.CreateBitmap(
                    D2D_SIZE_U {
                        width: size.0,
                        height: size.1,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                        ..Default::default()
                    },
                )?,
            };
            let layer = InkLayer {
                bitmap,
                origin,
                size,
                view,
                matrix: now,
                drawn: i.strokes.len(),
                prefix: i.ink_prefix(i.strokes.len()),
                ink,
                moved: None,
            };
            layer.paint(
                c,
                target,
                i,
                kept.map_or(InkUpdate::Full, InkUpdate::Append),
            )?;
            self.0.insert(i.id, layer);
        }
        Ok(())
    }
    /// Draw the layer of picture `id`, if it has any ink, during a frame.
    unsafe fn draw(&self, ctx: &ID2D1DeviceContext, id: u64) {
        let Some(l) = self.0.get(&id) else {
            return;
        };
        let (x, y) = l.origin;
        let rect = D2D_RECT_F {
            left: x,
            top: y,
            right: x + l.size.0 as f32,
            bottom: y + l.size.1 as f32,
        };
        unsafe {
            match l.moved {
                None => ctx.DrawBitmap(
                    &l.bitmap,
                    Some(&rect),
                    1.0,
                    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    None,
                    None,
                ),
                Some(m) => {
                    let mut was = Matrix3x2::default();
                    ctx.GetTransform(&mut was);
                    ctx.SetTransform(&(m * was));
                    ctx.DrawBitmap(
                        &l.bitmap,
                        Some(&rect),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                    ctx.SetTransform(&was);
                }
            }
        }
    }
    /// Let go of layers of pictures no longer on screen.
    fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.0.retain(|id, _| keep(*id));
    }
}
fn countdown_preview(session: &Session) -> Session {
    let mut preview = Session::new();
    let transform = session.current().transform;
    preview.current_mut().transform.quarter_turns = transform.quarter_turns;
    preview.current_mut().transform.mirror = transform.mirror;
    preview
}

fn draw_countdown(c: &mut dyn Canvas, rect: Rect, (at, seconds): (Instant, u8)) {
    let elapsed = at.elapsed().as_secs();
    if elapsed < u64::from(seconds) {
        let remain = u64::from(seconds) - elapsed;
        c.text(&remain.to_string(), rect, 88.0, Color(0xFFFFFFFF));
    }
}

fn draw_overlay(
    c: &mut dyn Canvas,
    model: &Model,
    session: &Session,
    drag: Option<(u64, Area, bool)>,
    countdown: Option<(Instant, u8)>,
) {
    if session.comparison_active {
        let vr = model.video_rect();
        let preview = drag.and_then(|(id, area, valid)| {
            if !valid {
                return None;
            }
            let mut candidate = session.clone();
            candidate.apply_drop(id, area).ok()?;
            Some(candidate)
        });
        for (instance, r) in regions(preview.as_ref().unwrap_or(session), vr) {
            c.stroke_round_rect(
                r,
                0.0,
                if Some(instance.id) == session.active_cell_id() {
                    Color(0xFF2F7BF5)
                } else {
                    Color(0xFF777777)
                },
                2.0,
            );
        }
        if let Some((id, area, valid)) = drag {
            let r = Rect::new(
                vr.x + area.x * vr.w,
                vr.y + area.y * vr.h,
                area.w * vr.w,
                area.h * vr.h,
            );
            c.fill_round_rect(
                r,
                0.0,
                if valid {
                    Color(0x552F7BF5)
                } else {
                    Color(0x55D93434)
                },
            );
            if let Some(cell) = session.cells().iter().find(|x| x.id() == id) {
                c.text("拖动中", r, 22.0, Color(0xFFFFFFFF));
                let _ = &cell.instance;
            }
        }
    }
    if let Some((at, s)) = countdown {
        draw_countdown(c, model.video_rect(), (at, s));
    }
}
/// The application icon at the system size `metric`; none if it is missing.
unsafe fn app_icon(instance: HINSTANCE, metric: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let size = GetSystemMetrics(metric);
        LoadImageW(
            Some(instance),
            // MAKEINTRESOURCE(1): the icon resource build.rs embeds.
            windows::core::PCWSTR(std::ptr::without_provenance(1)),
            IMAGE_ICON,
            size,
            size,
            LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    }
}
fn gdi_color(c: Color) -> COLORREF {
    COLORREF(c.r() as u32 | (c.g() as u32) << 8 | (c.b() as u32) << 16)
}
/// `ink`: draw the picture's strokes too.
unsafe fn gdi_region(
    hdc: HDC,
    frame: Option<&Frame>,
    i: &Instance,
    r: Rect,
    model: &Model,
    ink: bool,
    failed: bool,
) {
    unsafe {
        let save = SaveDC(hdc);
        IntersectClipRect(
            hdc,
            r.x as i32,
            r.y as i32,
            r.right() as i32,
            r.bottom() as i32,
        );
        if let Some(f) = frame
            && let Some((bmi, pixels)) = f.dib()
        {
            let m = transform_matrix(i, r, f.width as f32, f.height as f32);
            SetGraphicsMode(hdc, GM_ADVANCED);
            let _ = SetWorldTransform(
                hdc,
                &XFORM {
                    eM11: m.M11,
                    eM12: m.M12,
                    eM21: m.M21,
                    eM22: m.M22,
                    eDx: m.M31,
                    eDy: m.M32,
                },
            );
            SetStretchBltMode(hdc, COLORONCOLOR);
            StretchDIBits(
                hdc,
                0,
                0,
                f.width as i32,
                f.height as i32,
                0,
                0,
                f.width as i32,
                f.height as i32,
                Some(pixels.as_ptr().cast()),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            let _ = SetWorldTransform(
                hdc,
                &XFORM {
                    eM11: 1.0,
                    eM12: 0.0,
                    eM21: 0.0,
                    eM22: 1.0,
                    eDx: 0.0,
                    eDy: 0.0,
                },
            );
            if ink {
                draw_ink(
                    &mut GdiCanvas(hdc),
                    i,
                    r,
                    f.width as f32,
                    f.height as f32,
                    &[],
                );
            }
        } else if i.source == Source::Live {
            model.draw_live_placeholder(&mut GdiCanvas(hdc), r);
        } else if let Source::Photo(id) = i.source {
            GdiCanvas(hdc).text(model.image_status(id, failed), r, 20.0, Color(0xFFAAAAAA));
        }
        let _ = RestoreDC(hdc, save);
    }
}

type ReadPointer<T> = unsafe extern "system" fn(u32, *mut T) -> BOOL;
type ReadPointerHistory<T> = unsafe extern "system" fn(u32, *mut u32, *mut T) -> BOOL;

struct PointerApi {
    kind: ReadPointer<POINTER_INPUT_TYPE>,
    info: ReadPointer<POINTER_INFO>,
    info_history: ReadPointerHistory<POINTER_INFO>,
    pen_info: ReadPointer<POINTER_PEN_INFO>,
    pen_history: ReadPointerHistory<POINTER_PEN_INFO>,
    touch_info: ReadPointer<POINTER_TOUCH_INFO>,
    touch_history: ReadPointerHistory<POINTER_TOUCH_INFO>,
    device_rects: unsafe extern "system" fn(HANDLE, *mut RECT, *mut RECT) -> BOOL,
}

impl PointerApi {
    fn get() -> Option<&'static Self> {
        static API: OnceLock<Option<PointerApi>> = OnceLock::new();
        // 这些入口从 Win8 开始提供，运行时查找以免 Win7 在加载 EXE 时失败。
        macro_rules! load {
            ($name:literal) => {{
                let proc = crate::win_compat::user32_proc(windows::core::s!($name));
                // 各字段的函数签名与 user32 对应导出一致。
                unsafe { std::mem::transmute::<FARPROC, Option<_>>(proc) }?
            }};
        }
        API.get_or_init(|| {
            Some(Self {
                kind: load!("GetPointerType"),
                info: load!("GetPointerInfo"),
                info_history: load!("GetPointerInfoHistory"),
                pen_info: load!("GetPointerPenInfo"),
                pen_history: load!("GetPointerPenInfoHistory"),
                touch_info: load!("GetPointerTouchInfo"),
                touch_history: load!("GetPointerTouchInfoHistory"),
                device_rects: load!("GetPointerDeviceRects"),
            })
        })
        .as_ref()
    }
}

thread_local! {
    /// Each pointer device's HIMETRIC rectangle and the screen pixels it maps to.
    static DEVICE_RECTS: RefCell<HashMap<isize, Option<(RECT, RECT)>>> =
        RefCell::new(HashMap::new());
}

/// Where a pointer sample is in the window, to a fraction of a pixel where the
/// digitizer is finer than the screen: its HIMETRIC position mapped through
/// the device's rectangles. The whole pixel stands where the two disagree.
fn pointer_point(api: &PointerApi, origin: POINT, info: &POINTER_INFO) -> Point {
    let pixel = info.ptPixelLocation;
    let (mut x, mut y) = (pixel.x as f64, pixel.y as f64);
    let rects = DEVICE_RECTS.with(|d| {
        *d.borrow_mut()
            .entry(info.sourceDevice.0 as isize)
            .or_insert_with(|| {
                let (mut device, mut display) = (RECT::default(), RECT::default());
                unsafe { (api.device_rects)(info.sourceDevice, &mut device, &mut display) }
                    .as_bool()
                    .then_some((device, display))
            })
    });
    if let Some((device, display)) = rects {
        let span = |a: i32, b: i32| (b - a) as f64;
        let (dw, dh) = (
            span(device.left, device.right),
            span(device.top, device.bottom),
        );
        if dw > 0.0 && dh > 0.0 {
            let him = info.ptHimetricLocation;
            let fx = display.left as f64
                + (him.x - device.left) as f64 * span(display.left, display.right) / dw;
            let fy = display.top as f64
                + (him.y - device.top) as f64 * span(display.top, display.bottom) / dh;
            if (fx - x).abs() <= 1.5 && (fy - y).abs() <= 1.5 {
                (x, y) = (fx, fy);
            }
        }
    }
    Point {
        x: (x - origin.x as f64) as f32,
        y: (y - origin.y as f64) as f32,
    }
}

/// The samples of pointer `id` in its current message, oldest first; with
/// `history`, those Windows merged into it come before it. Also its device
/// and flags.
fn pointer_samples(
    api: &PointerApi,
    hwnd: HWND,
    id: u32,
    history: bool,
) -> Option<(Device, Vec<Sample>, POINTER_FLAGS)> {
    let mut kind = POINTER_INPUT_TYPE::default();
    if !unsafe { (api.kind)(id, &mut kind) }.as_bool() {
        return None;
    }

    /// All of `first`'s merged entries when asked for, newest first.
    fn entries<T: Copy + Default>(
        first: T,
        count: u32,
        history: bool,
        read: impl FnOnce(&mut u32, *mut T) -> bool,
    ) -> Vec<T> {
        if history && count > 1 {
            let mut n = count.min(256);
            let mut all = vec![T::default(); n as usize];
            if read(&mut n, all.as_mut_ptr()) && n != 0 {
                all.truncate(n as usize);
                return all;
            }
        }
        vec![first]
    }
    let now = qpc_ms();
    let mut origin = POINT::default();
    unsafe {
        let _ = ClientToScreen(hwnd, &mut origin);
    }
    let sample = |info: &POINTER_INFO, newest: &POINTER_INFO| Sample {
        point: pointer_point(api, origin, info),
        time: pointer_ms(info, newest, now),
        ..Default::default()
    };
    let (device, mut samples, flags) = if kind == PT_PEN {
        let mut pen = POINTER_PEN_INFO::default();
        if !unsafe { (api.pen_info)(id, &mut pen) }.as_bool() {
            return None;
        }
        let all = entries(
            pen,
            pen.pointerInfo.historyCount,
            history,
            |n, out| unsafe { (api.pen_history)(id, n, out).as_bool() },
        );
        let samples = all.iter().map(|p| Sample {
            pressure: (p.penMask & PEN_MASK_PRESSURE != 0)
                .then(|| (p.pressure as f32 / 1024.0).min(1.0)),
            eraser: p.penFlags & (PEN_FLAG_INVERTED | PEN_FLAG_ERASER) != 0,
            ..sample(&p.pointerInfo, &all[0].pointerInfo)
        });
        (
            Device::Pen,
            samples.collect::<Vec<_>>(),
            pen.pointerInfo.pointerFlags,
        )
    } else if kind == PT_TOUCH {
        let mut touch = POINTER_TOUCH_INFO::default();
        if !unsafe { (api.touch_info)(id, &mut touch) }.as_bool() {
            return None;
        }
        let all = entries(
            touch,
            touch.pointerInfo.historyCount,
            history,
            |n, out| unsafe { (api.touch_history)(id, n, out).as_bool() },
        );
        let samples = all.iter().map(|t| {
            let c = t.rcContact;
            Sample {
                // Touch digitizers' pressure is rarely real; the original
                // ignores it on some boards. Pens draw with pressure.
                contact: (t.touchMask & TOUCH_MASK_CONTACTAREA != 0)
                    .then(|| ((c.right - c.left) as f32, (c.bottom - c.top) as f32)),
                ..sample(&t.pointerInfo, &all[0].pointerInfo)
            }
        });
        (
            Device::Touch,
            samples.collect::<Vec<_>>(),
            touch.pointerInfo.pointerFlags,
        )
    } else {
        let mut info = POINTER_INFO::default();
        if !unsafe { (api.info)(id, &mut info) }.as_bool() {
            return None;
        }
        let all = entries(info, info.historyCount, history, |n, out| unsafe {
            (api.info_history)(id, n, out).as_bool()
        });
        let samples = all.iter().map(|i| sample(i, &all[0]));
        (
            Device::Mouse,
            samples.collect::<Vec<_>>(),
            info.pointerFlags,
        )
    };
    samples.reverse();
    Some((device, samples, flags))
}

/// A pointer sample's device time in ms: the high-resolution counter when the
/// driver fills it. Otherwise the newest of a message's samples came `now`
/// and the others as much earlier as their message ticks say: ticks alone
/// are often 15.6 ms apart, and samples a pen sends 8 ms apart would share
/// one, which the pen tip's predictor drops.
fn pointer_ms(info: &POINTER_INFO, newest: &POINTER_INFO, now: f64) -> f64 {
    let freq = qpc_frequency();
    if info.PerformanceCount != 0 && freq > 0 {
        return info.PerformanceCount as f64 * 1000.0 / freq as f64;
    }
    now - newest.dwTime.wrapping_sub(info.dwTime) as f64
}

/// The high-resolution counter in ms, the clock drivers stamp samples with.
fn qpc_ms() -> f64 {
    let mut t = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    t as f64 * 1000.0 / qpc_frequency().max(1) as f64
}

fn qpc_frequency() -> i64 {
    static QPC_FREQUENCY: OnceLock<i64> = OnceLock::new();
    *QPC_FREQUENCY.get_or_init(|| {
        let mut freq = 0;
        let _ = unsafe { QueryPerformanceFrequency(&mut freq) };
        freq
    })
}

#[cfg(test)]
mod import_tests {
    use super::*;

    fn failed(names: &[&str]) -> Vec<(PathBuf, io::Error)> {
        names
            .iter()
            .map(|n| (PathBuf::from(r"C:\图片").join(n), io::Error::other("坏图")))
            .collect()
    }

    #[test]
    fn notice_sums_up_what_went_in_and_what_did_not() {
        assert_eq!(import_notice(0, &[]), None);
        assert_eq!(import_notice(1, &[]), None);
        assert_eq!(import_notice(3, &[]).unwrap(), "已导入 3 张照片");
        assert_eq!(
            import_notice(0, &failed(&["a.jpg"])).unwrap(),
            "导入失败：a.jpg（坏图）"
        );
        assert_eq!(
            import_notice(0, &failed(&["a.jpg", "b.png"])).unwrap(),
            "2 张照片都未能导入，如 a.jpg（坏图）"
        );
        assert_eq!(
            import_notice(2, &failed(&["a.jpg"])).unwrap(),
            "已导入 2 张，a.jpg 未能导入（坏图）"
        );
        assert_eq!(
            import_notice(1, &failed(&["a.jpg", "b.png"])).unwrap(),
            "已导入 1 张，2 张未能导入，如 a.jpg（坏图）"
        );
    }

    #[test]
    fn save_job_returns_the_saved_photo_with_oriented_dimensions() {
        let root = std::env::temp_dir().join(format!(
            "easicam-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::at(
            root.join("config"),
            crate::storage::Settings {
                photo_dir: root.join("photos"),
                ..Default::default()
            },
        )
        .unwrap();
        let worker = Worker::spawn(store, ViewHandle(0));
        let pixels = Pixels {
            width: 2,
            height: 1,
            data: vec![0, 0, 255, 255, 0, 255, 0, 255],
        };
        assert!(worker.submit(Job::Save(7, PhotoOrigin::Capture, pixels, 1, true)));

        let WorkResult::Photo(7, PhotoOrigin::Capture, Ok(photo)) = worker.next_result() else {
            panic!("未收到保存的照片");
        };
        assert_eq!((photo.width, photo.height), (1, 2));
        let decoded = Store::load_pixels(&photo.path).unwrap();
        assert_eq!((decoded.width, decoded.height), (1, 2));

        let corners = [(35., 20.), (317., 20.), (355., 250.), (18., 250.)];
        for (mode, expected) in [
            (Correction::Apply(corners), (300, 400)),
            (Correction::Apply([(0., 0.); 4]), (2, 1)),
        ] {
            let large = Pixels {
                width: 400,
                height: 300,
                data: vec![220; 400 * 300 * 4],
            };
            assert!(worker.submit(Job::Still(
                8,
                PhotoOrigin::Capture,
                large,
                mode,
                decoded.clone(),
                1,
                true
            )));
            let WorkResult::Photo(8, PhotoOrigin::Capture, Ok(p)) = worker.next_result() else {
                panic!("高清照片未保存")
            };
            let saved = Store::load_pixels(&p.path).unwrap();
            assert_eq!((saved.width, saved.height), expected);
            if saved.width == 300 {
                assert!(saved.data[0].abs_diff(51) < 12);
                assert!(saved.data[4 * (200 * 300 + 150)].abs_diff(220) < 12);
            }
        }
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_video_of_unknown_length_shows_no_length() {
        let at = jiff::ZonedDateTime::now();
        let photo = |id: u64, name: &str, duration_ms| SavedPhoto {
            id,
            path: PathBuf::from(name),
            width: 1280,
            height: 720,
            created: at.clone(),
            duration_ms,
            pdf: None,
        };
        let photos = [
            photo(1, "a.jpg", None),
            photo(2, "b.mp4", Some(83_000)),
            photo(3, "c.avi", None),
            photo(4, "d.avi", Some(0)),
        ];
        let lengths: BTreeMap<_, _> = photos.iter().filter_map(video_length).collect();
        assert_eq!(lengths.keys().copied().collect::<Vec<_>>(), [2]);
        assert_eq!(lengths[&2], Duration::from_secs(83));
    }

    #[test]
    fn import_takes_pictures_and_videos_in_order_and_skips_sound() {
        let root = std::env::temp_dir().join(format!("easicam-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sources = root.join("来源");
        std::fs::create_dir_all(&sources).unwrap();
        let store = Store::at(
            root.join("config"),
            crate::storage::Settings {
                photo_dir: root.join("照片"),
                ..Default::default()
            },
        )
        .unwrap();
        let video = sources.join("实验.avi");
        crate::video::fixture::write_avi(&video, 64, 48, 10, 30);
        let broken = sources.join("坏.mp4");
        std::fs::write(&broken, b"not a video").unwrap();
        let sound = sources.join("歌.mp3");
        std::fs::write(&sound, b"not imported").unwrap();
        let picture = sources.join("图.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([9, 9, 9, 255]))
            .save(&picture)
            .unwrap();
        // Posting to no window lands in the worker's own queue.
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        assert!(worker.submit(Job::Import(1, vec![video, broken, sound, picture])));
        let WorkResult::Imported(1, videos) = worker.next_result() else {
            panic!("the video first");
        };
        let [saved]: [SavedPhoto; 1] = videos.try_into().unwrap();
        assert!(saved.is_video());
        assert_eq!((saved.width, saved.height), (64, 48));
        let length = saved.duration_ms.unwrap();
        assert!((2_900..=3_100).contains(&length), "{length}");
        let WorkResult::Notice(1, text) = worker.next_result() else {
            panic!("then the broken one");
        };
        assert_eq!(text, "文件 坏.mp4 已损坏，导入失败");
        let WorkResult::Imported(1, photos) = worker.next_result() else {
            panic!("then the picture");
        };
        let [photo]: [SavedPhoto; 1] = photos.try_into().unwrap();
        assert!(!photo.is_video());
        assert_eq!((photo.width, photo.height), (4, 2));
        assert_eq!(store.list_photos(), [saved.clone(), photo]);

        assert!(worker.submit(Job::Thumbnail(1, PhotoRequest::new(&saved, saved.id))));
        let WorkResult::Thumbnail(1, id, Ok(thumbnail)) = worker.next_result() else {
            panic!("a thumbnail of the video");
        };
        assert_eq!(id, saved.id);
        assert_eq!(
            (thumbnail.width, thumbnail.height),
            crate::video::THUMBNAIL_PAGE
        );
        assert!(worker.submit(Job::Load(1, PhotoRequest::new(&saved, saved.id))));
        let result = worker.rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!worker.submit(Job::Load(1, PhotoRequest::new(&saved, saved.id))));
        let WorkResult::Loaded(1, id, Ok(page)) = worker.receive(result) else {
            panic!("the video's page");
        };
        assert_eq!(id, saved.id);
        assert_eq!((page.width, page.height), crate::video::PAGE);
        assert!(worker.submit(Job::Load(1, PhotoRequest::new(&saved, saved.id))));
        drop(worker);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(not(target_vendor = "win7"))]
    #[test]
    fn pdf_import_keeps_one_copy_renders_each_page_and_continues_after_an_error() {
        let root = std::env::temp_dir().join(format!(
            "easicam-pdf-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let settings = Settings {
            photo_dir: root.join("photos"),
            ..Default::default()
        };
        let store = Store::at(root.join("config"), settings.clone()).unwrap();
        let source = root.join("课件.PDF");
        let broken = root.join("坏文件.pdf");
        let picture = root.join("练习.png");
        crate::pdf::fixture(&source);
        std::fs::write(&broken, b"broken").unwrap();
        image::RgbaImage::new(8, 2).save(&picture).unwrap();
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        assert!(worker.submit(Job::Import(8, vec![broken, source.clone(), picture])));
        let WorkResult::Notice(8, message) = worker.next_result() else {
            panic!("应提示文件损坏")
        };
        assert!(message.contains("坏文件.pdf"), "{message}");
        let WorkResult::Imported(8, docs) = worker.next_result() else {
            panic!("应导入文档")
        };
        let [doc]: [SavedPhoto; 1] = docs.try_into().unwrap();
        assert_eq!(doc.page_count(), 2);
        assert_eq!(photo_row(&doc).1, "课件.PDF");
        assert_ne!(source, doc.path);
        assert_eq!(
            std::fs::read(&doc.path).unwrap(),
            std::fs::read(&source).unwrap()
        );
        let WorkResult::Imported(8, photos) = worker.next_result() else {
            panic!("应继续导入图片")
        };
        assert_eq!(photos.len(), 1);
        assert!(photos[0].id > doc.id + 1);
        let reopened = Store::at(root.join("config"), settings).unwrap();
        let listed = reopened.list_photos();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0], doc);
        assert_eq!(
            std::fs::read_dir(doc.path.parent().unwrap())
                .unwrap()
                .count(),
            2
        );
        let second = || PhotoRequest::new(&doc, doc.id + 1);
        assert!(worker.submit(Job::Thumbnail(8, second())));
        let WorkResult::Thumbnail(8, id, Ok(thumb)) = worker.next_result() else {
            panic!("应加载缩略图")
        };
        assert_eq!(id, doc.id + 1);
        assert_eq!(thumb.width, thumb.height * 2);
        assert!(worker.submit(Job::Load(8, second())));
        let WorkResult::Loaded(8, id, Ok(page)) = worker.next_result() else {
            panic!("应加载清晰页面")
        };
        assert_eq!(id, doc.id + 1);
        assert_eq!(
            (page.width, page.height),
            (crate::pdf::PAGE_SIDE, crate::pdf::PAGE_SIDE / 2)
        );
        let exported = root.join(second().export_name(&doc));
        assert!(exported.ends_with("课件-第2页.png"));
        assert!(worker.submit(Job::Export(8, second(), exported.clone())));
        let WorkResult::Notice(8, message) = worker.next_result() else {
            panic!("应导出当前页")
        };
        assert_eq!(message, "当前页已导出");
        assert_eq!(
            image::image_dimensions(exported).unwrap(),
            (page.width, page.height)
        );
        assert!(worker.submit(Job::Delete(8, doc.id)));
        assert!(matches!(
            worker.next_result(),
            WorkResult::Deleted(8, _, Ok(true))
        ));
        assert!(source.exists() && !doc.path.exists());
        assert_eq!(store.list_photos(), photos);
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_video_is_named_in_the_notice() {
        assert_eq!(
            video_failed(std::path::Path::new(r"D:\课件\第一课.MP4")),
            "文件 第一课.MP4 已损坏，导入失败"
        );
    }

    #[test]
    fn import_reports_the_first_photo_then_committed_batches_in_order() {
        let root = std::env::temp_dir().join(format!(
            "easicam-batches-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::at(
            root.join("config"),
            Settings {
                photo_dir: root.join("photos"),
                ..Default::default()
            },
        )
        .unwrap();
        let mut sources = Vec::new();
        for width in 1..=35 {
            let path = root.join(format!("{width}.png"));
            image::RgbaImage::new(width, 2).save(&path).unwrap();
            sources.push(path);
        }
        sources.insert(6, root.join("不存在.png"));
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        assert!(worker.submit(Job::Import(8, sources)));
        let mut widths = vec![];
        loop {
            match worker.next_result() {
                WorkResult::Imported(8, batch) => {
                    if widths.is_empty() {
                        assert_eq!(batch.len(), 1);
                    }
                    assert!((1..=16).contains(&batch.len()));
                    widths.extend(batch.into_iter().map(|photo| photo.width));
                }
                WorkResult::Notice(8, notice) => {
                    assert!(
                        notice.starts_with("已导入 35 张，不存在.png 未能导入"),
                        "{notice}"
                    );
                    break;
                }
                _ => panic!("意外的导入结果"),
            }
        }
        assert!(widths.into_iter().eq(1..=35));
        let photos = store.list_photos();
        assert_eq!(photos.len(), 35);
        let deleted = &photos[0];
        std::fs::remove_file(&deleted.path).unwrap();
        let removed = Store::confirmed_removals(vec![deleted.path.clone(), photos[1].path.clone()]);
        let ids = store.removed_photo_ids(&removed);
        std::fs::write(&deleted.path, b"other").unwrap();
        assert!(worker.submit(Job::ForgetRemoved(8, ids)));
        let WorkResult::Forgotten(8, ids, Ok(1)) = worker.next_result() else {
            panic!("未收到解除登记的结果");
        };
        assert_eq!(ids, HashSet::from([deleted.id]));
        assert_eq!(std::fs::read(&deleted.path).unwrap(), b"other");
        assert_eq!(store.list_photos(), &photos[1..]);
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    /// Recovery snapshots serialized the whole session every 500 ms however
    /// long that took: a large board kept the worker and disk busy. Now the
    /// wait grows with the cost, within bounds.
    #[test]
    fn snapshots_are_spaced_by_what_they_cost_to_write() {
        let ms = Duration::from_millis;
        assert_eq!(snapshot_interval(Duration::ZERO), SNAPSHOT_MIN);
        assert_eq!(snapshot_interval(ms(10)), SNAPSHOT_MIN);
        assert_eq!(snapshot_interval(ms(100)), ms(2000));
        assert_eq!(snapshot_interval(ms(2000)), SNAPSHOT_MAX);
        assert_eq!(snapshot_interval(Duration::MAX), SNAPSHOT_MAX);
    }

    fn with_photo(id: u64) -> SavedSession {
        SavedSession {
            session: Session::new(),
            photos: vec![SavedPhoto {
                id,
                path: PathBuf::from(format!(r"C:\照片\{id}.jpg")),
                width: 1,
                height: 1,
                created: jiff::ZonedDateTime::now(),
                duration_ms: None,
                pdf: None,
            }],
        }
    }

    /// With snapshots further apart, the latest changes may not be on disk
    /// when Windows ends the session: the flush writes them after whatever
    /// was queued (so an older snapshot cannot overwrite them) and returns
    /// once they are written.
    #[test]
    fn a_flush_writes_the_latest_snapshot_last() {
        let (root, store) = test_store("ordering");
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        for id in 1..=3 {
            assert!(worker.queue_snapshot(with_photo(id), 1, id));
        }
        flush_snapshot(&worker.recovery_tx, with_photo(9), Duration::from_secs(5)).unwrap();
        let saved = store.load_recovery::<SavedSession>().unwrap().unwrap();
        assert_eq!(saved.photos[0].id, 9);

        assert!(worker.queue_snapshot(with_photo(10), 1, 10));
        worker.finish_session();
        drop(worker);
        assert!(store.load_recovery::<SavedSession>().unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn test_store(name: &str) -> (PathBuf, Store) {
        let root = std::env::temp_dir().join(format!(
            "easicam-snapshot-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let settings = crate::storage::Settings {
            photo_dir: root.join("photos"),
            ..Default::default()
        };
        let store = Store::at(root.join("config"), settings).unwrap();
        (root, store)
    }

    #[test]
    fn focus_worker_persists_verified_samples_and_ignores_late_results_after_clear() {
        use crate::storage::{FocusChange::*, FocusCurve};
        let (root, store) = test_store("focus-learning");
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        let submit = |change| {
            assert!(worker.submit(Job::SaveSettings(1, SettingChange::Focus(change))));
            assert!(matches!(
                worker.next_result(),
                WorkResult::SettingsWritten(1, Ok(()))
            ));
        };
        let disk = || {
            let file = std::fs::read(root.join("config/settings.json")).unwrap();
            serde_json::from_slice::<Settings>(&file)
                .unwrap()
                .software_focus
        };
        for change in [Enabled(true), Learning(true), Predictive(true)] {
            submit(change);
        }
        let key = "test@1920x1080";
        let observed = Observed {
            key: key.into(),
            epoch: store.settings().software_focus.learning_epoch,
            curve: FocusCurve {
                value: 50,
                step: 5,
                spread: [900, 850],
            },
        };
        submit(observed.clone());
        assert_eq!(disk().progress(key), (0, 1));
        submit(observed.clone());
        assert_eq!(disk().prior(key, 60, 5).unwrap().value, 50);
        submit(ClearLearned(key.into()));
        submit(observed);
        assert_eq!(disk().progress(key), (0, 0));
        assert_eq!(store.settings().software_focus.progress(key), (0, 0));
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detailed_logging_and_temporary_debug_are_independent() {
        let shared = Shared::default();
        assert!(!shared.logging_enabled());
        shared.perf_logging.store(true, Ordering::Relaxed);
        assert!(shared.logging_enabled());
        shared.detailed_logging.store(true, Ordering::Relaxed);
        shared.perf_logging.store(false, Ordering::Relaxed);
        assert!(shared.logging_enabled());
        shared.detailed_logging.store(false, Ordering::Relaxed);
        assert!(!shared.logging_enabled());
    }

    #[test]
    fn background_settings_preserve_order_and_capture_uses_the_new_folder() {
        let (root, store) = test_store("settings");
        let worker = Worker::spawn(store.clone(), ViewHandle(0));
        let photo_dir = root.join("new-photos");
        for change in [
            SettingChange::PhotoFolder(PathBuf::from("relative")),
            SettingChange::Video(
                "camera".into(),
                crate::storage::VideoPreference {
                    resolution: None,
                    high: false,
                },
            ),
            SettingChange::PhotoFolder(photo_dir.clone()),
        ] {
            assert!(worker.submit(Job::SaveSettings(1, change)));
        }
        assert!(worker.submit(Job::Save(
            1,
            PhotoOrigin::Capture,
            Pixels {
                data: vec![255; 4],
                width: 1,
                height: 1
            },
            0,
            false,
        )));
        let receive = || worker.next_result();
        assert!(matches!(receive(), WorkResult::SettingsWritten(1, Err(_))));
        assert!(matches!(receive(), WorkResult::SettingsWritten(1, Ok(()))));
        assert!(matches!(receive(), WorkResult::SettingsWritten(1, Ok(()))));
        let WorkResult::Photo(1, PhotoOrigin::Capture, Ok(photo)) = receive() else {
            panic!("拍照应在设置写入之后成功");
        };
        assert!(photo.path.starts_with(&photo_dir));
        assert_eq!(store.settings().photo_dir, photo_dir);
        assert!(!store.settings().video_for("camera").high);
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_write_is_retried_and_an_old_receipt_preserves_new_edits() {
        let (root, store) = test_store("retry");
        let blocked = root.join("config").join("recovery.json");
        std::fs::create_dir(&blocked).unwrap();
        let worker = Worker::spawn(store, ViewHandle(0));

        assert!(
            flush_snapshot(&worker.recovery_tx, with_photo(1), Duration::from_secs(5)).is_err()
        );
        let mut snapshot = SnapshotState::new();
        snapshot.changed();
        assert!(worker.queue_snapshot(with_photo(1), 1, snapshot.revision));
        snapshot.queued();
        let receive = || match worker.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            WorkResult::SnapshotWritten(1, revision, written) => (revision, written),
            _ => panic!("expected a snapshot receipt"),
        };
        let (revision, written) = receive();
        assert!(!written);
        snapshot.completed(revision, written);
        assert!(snapshot.due(Duration::ZERO));

        std::fs::remove_dir(&blocked).unwrap();
        assert!(worker.queue_snapshot(with_photo(1), 1, snapshot.revision));
        snapshot.queued();
        snapshot.changed();
        let (revision, written) = receive();
        assert!(written);
        snapshot.completed(revision, written);
        assert!(snapshot.due(Duration::ZERO));
        drop(worker);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod worker_queue_tests {
    use super::*;

    #[test]
    fn interactive_work_can_interrupt_imports_and_saves_respect_queued_settings() {
        let capture = |generation| {
            Job::Save(
                generation,
                PhotoOrigin::Capture,
                Pixels {
                    data: vec![255; 4],
                    width: 1,
                    height: 1,
                },
                0,
                false,
            )
        };
        let mut queue = VecDeque::from([
            Job::Import(1, vec![]),
            capture(2),
            Job::SaveSettings(3, SettingChange::PhotoFolder("相册".into())),
            capture(4),
            Job::ForgetRemoved(5, HashSet::new()),
        ]);
        assert!(matches!(
            between_imports(&mut queue),
            Some(Job::Save(2, ..))
        ));
        assert!(matches!(
            between_imports(&mut queue),
            Some(Job::ForgetRemoved(5, ..))
        ));
        assert!(between_imports(&mut queue).is_none());
        assert!(matches!(queue.pop_front(), Some(Job::Import(1, ..))));
        assert!(matches!(queue.pop_front(), Some(Job::SaveSettings(3, ..))));
        assert!(matches!(queue.pop_front(), Some(Job::Save(4, ..))));
    }

    #[test]
    fn thumbnail_and_foreground_backlogs_leave_room_for_a_scan_save() {
        // 不启动消费者，确保提交时已经入队的任务都还占着各自的名额。
        let (tx, queued) = channel();
        let (_out, rx) = channel();
        let (recovery_tx, _recovery_rx) = channel();
        let worker = Worker {
            loads: None,
            _pdf: crate::pdf::cache(),
            progress: Arc::default(),
            tx,
            rx,
            pending: Arc::default(),
            closing: Arc::default(),
            recovery_tx,
            snapshot_cost: Arc::default(),
            thread: None,
            recovery_thread: None,
        };
        let photo = SavedPhoto {
            id: 1,
            path: PathBuf::from("1.jpg"),
            width: 1,
            height: 1,
            created: jiff::ZonedDateTime::now(),
            duration_ms: None,
            pdf: None,
        };
        let save = |origin| {
            Job::Save(
                1,
                origin,
                Pixels {
                    data: vec![0; 4],
                    width: 1,
                    height: 1,
                },
                0,
                false,
            )
        };

        assert!(worker.submit(Job::Thumbnail(1, PhotoRequest::new(&photo, photo.id))));
        assert!(worker.submit(Job::Thumbnail(1, PhotoRequest::new(&photo, photo.id))));
        assert!(!worker.submit(Job::Thumbnail(1, PhotoRequest::new(&photo, photo.id))));
        assert!(worker.submit(Job::Load(1, PhotoRequest::new(&photo, photo.id))));
        for _ in 0..3 {
            assert!(worker.submit(Job::Import(1, vec![])));
        }
        assert!(!worker.submit(Job::Import(1, vec![])));
        for _ in 0..3 {
            assert!(worker.submit(save(PhotoOrigin::Capture)));
        }
        assert!(!worker.submit(save(PhotoOrigin::Capture)));
        assert!(worker.submit(save(PhotoOrigin::Scan(9))));
        assert!(!worker.submit(save(PhotoOrigin::Scan(10))));
        assert!(worker.submit(Job::ForgetRemoved(1, HashSet::new())));
        assert_eq!(queued.try_iter().count(), 11);
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::*;

    #[test]
    fn swap_wait_yields_to_window_messages_before_the_chain_is_ready() {
        use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent};
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                32,
                32,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let event = HANDLE(CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()));
            assert!(!event.is_invalid());
            let (window_id, event_id) = (hwnd.0 as isize, event.0 as isize);
            let send = thread::spawn(move || {
                let sent = SendMessageTimeoutW(
                    HWND(window_id as *mut _),
                    WM_NULL,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    1500,
                    None,
                )
                .0 != 0;
                assert_ne!(SetEvent(event_id as *mut _), 0);
                sent
            });
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut pumped = false;
            while swap_woke_for_input(event, deadline) {
                pumped = true;
                pump_input(hwnd, Some(deadline));
            }
            let sent = send.join().unwrap();
            CloseHandle(event).unwrap();
            DestroyWindow(hwnd).unwrap();
            assert!(pumped && sent);
        }
    }

    #[test]
    fn pen_and_eraser_latency_are_independent_and_consumed_once() {
        let mut pending = PendingSamples::default();
        let eraser = Some(Role::Erase((96.0, 144.0)));
        pending.note(eraser, 15.0);
        pending.note(Some(Role::Ink), 16.0);
        pending.note(Some(Role::Resting), 8.0);
        pending.note(eraser, 13.0);
        pending.note(eraser, 17.0);
        assert_eq!(
            pending.presented(|| 20.0),
            (
                Some(Duration::from_millis(4)),
                Some(Duration::from_millis(7))
            )
        );
        assert_eq!(pending.presented(|| unreachable!()), (None, None));
        pending.note(eraser, 20.0);
        assert_eq!(pending.presented(|| 19.0), (None, None));
    }

    #[test]
    fn samples_without_the_counter_are_timed_by_arrival_and_ticks() {
        let at = |tick: u32, count: u64| POINTER_INFO {
            dwTime: tick,
            PerformanceCount: count,
            ..Default::default()
        };
        // The newest came now, the others as much earlier as their ticks say.
        let newest = at(1000, 0);
        assert_eq!(pointer_ms(&newest, &newest, 5000.0), 5000.0);
        assert_eq!(pointer_ms(&at(992, 0), &newest, 5000.0), 4992.0);
        assert_eq!(pointer_ms(&at(u32::MAX - 4, 0), &at(3, 0), 100.0), 92.0);
        // A driver's counter is the time.
        let mut freq = 0i64;
        unsafe { QueryPerformanceFrequency(&mut freq) }.unwrap();
        let t = pointer_ms(&at(0, freq as u64 * 2), &newest, 5000.0);
        assert!((t - 2000.0).abs() < 1e-6, "{t}");
    }
}

/// Direct2D drawn offscreen: ink checks and the frame cost benchmark.
#[cfg(test)]
mod d2d_tests {
    use super::*;
    use crate::theme::Metrics;

    #[test]
    fn camera_matrix_matches_ink_projection_in_every_orientation() {
        let mut session = Session::new();
        let i = session.current_mut();
        let r = Rect::new(71., 33., 731., 419.);
        let (w, h) = (1920., 1080.);
        for quarter_turns in 0..4 {
            for mirror in [false, true] {
                i.transform = ViewTransform {
                    zoom: 1.7,
                    pan_x: -420.,
                    pan_y: 69.,
                    quarter_turns,
                    mirror,
                };
                let matrix = transform_matrix(i, r, w, h);
                let ink = InkView::new(i, r, w, h);
                for p in [
                    Point::default(),
                    Point { x: w, y: h },
                    Point { x: 261.5, y: 98.25 },
                ] {
                    let screen = ink.map.project(p);
                    let x = matrix.M11 * p.x + matrix.M21 * p.y + matrix.M31;
                    let y = matrix.M12 * p.x + matrix.M22 * p.y + matrix.M32;
                    assert!((screen.x + r.x - x).abs() < 0.001);
                    assert!((screen.y + r.y - y).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn active_ink_reuses_geometry_and_matches_full_outline_as_prediction_changes() {
        let w = 320;
        let h = 240;
        let r = Rect::new(0.0, 0.0, w as f32, h as f32);
        let mut session = Session::new();
        let mut active = ActiveInk::default();
        let p = |x: f32| Point {
            x,
            y: 90.0 + (x / 13.0).sin() * 25.0,
        };
        let i = session.current_mut();
        i.pen_begin(1, p(15.0), 0x803432EA, 12.0, None);
        unsafe {
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, w, h);
            let draw = |o: &mut Offscreen, cache: Option<&mut ActiveInk>, i: &Instance, tip| {
                let mut c = D2dCanvas {
                    ctx: &o.ctx,
                    write: &o.write,
                    formats: &mut o.formats,
                    brushes: Default::default(),
                };
                let v = InkView::new(i, r, w as f32, h as f32);
                let (_, stroke) = i.pending().next().unwrap();
                o.ctx.BeginDraw();
                o.ctx.Clear(None);
                if let Some(active) = cache {
                    active.draw(&mut c, &v, stroke, tip);
                } else {
                    v.stroke(&mut c, stroke, tip);
                }
                o.ctx.EndDraw(None, None).unwrap();
                pixels(o, w, h)
            };
            for x in (20..150).step_by(5) {
                i.pen_append(1, p(x as f32), None);
            }
            let first = Some(p(152.0));
            let id = i.pending().next().unwrap().1.id;
            assert_eq!(
                draw(&mut o, Some(&mut active), i, first),
                draw(&mut o, None, i, first)
            );
            let geometry = active.0[&id].geometry.clone();
            draw(&mut o, Some(&mut active), i, first);
            assert!(geometry.is_some() && active.0[&id].geometry == geometry);
            assert_eq!(
                draw(&mut o, Some(&mut active), i, None),
                draw(&mut o, None, i, None)
            );
            // 首次有效压感会补齐前面的起笔点，先前的中心线也必须重建。
            i.pen_append(1, p(153.0), Some(0.7));
            assert_eq!(
                draw(&mut o, Some(&mut active), i, None),
                draw(&mut o, None, i, None)
            );
            // 半透明笔迹折返并穿过自身。分块后的重叠区域仍只填充一次。
            for n in 0..360 {
                let angle = n as f32 * 0.045;
                i.pen_append(
                    1,
                    Point {
                        x: 158.0 + 72.0 * angle.sin(),
                        y: 120.0 + 45.0 * (2.0 * angle).sin(),
                    },
                    Some((1.0 + angle.cos()) * 0.5),
                );
            }
            let before = draw(&mut o, Some(&mut active), i, None);
            let full = draw(&mut o, None, i, None);
            let same_ink = |actual: &[u8], expected: &[u8]| {
                let mut differing = Vec::new();
                let mut covered = 0;
                for (idx, (actual, expected)) in actual
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(expected.as_chunks::<4>().0)
                    .enumerate()
                {
                    covered += usize::from(expected[0] != 0);
                    assert!(actual[0] <= 117, "半透明笔迹的覆盖处出现了重复混色");
                    if actual.iter().zip(expected).any(|(a, b)| a.abs_diff(*b) > 3) {
                        differing.push((idx % w as usize, idx / w as usize, *actual, *expected));
                    }
                }
                assert!(
                    differing.len() <= covered / 200 + 8,
                    "{} pixels differ, first: {:?}",
                    differing.len(),
                    &differing[..differing.len().min(12)]
                );
            };
            same_ink(&before, &full);
            let sections = active.0[&id].sections.clone();
            assert_eq!(
                sections.len() >= 3,
                active.0[&id].geometry_groups == Some(true)
            );
            let tip = Some(p(136.0));
            let predicted = draw(&mut o, Some(&mut active), i, tip);
            let reference = draw(&mut o, None, i, tip);
            same_ink(&predicted, &reference);
            assert_eq!(active.0[&id].sections, sections);
            assert_eq!(before, draw(&mut o, Some(&mut active), i, None));
        }
    }

    #[test]
    fn visible_sources_include_the_single_photo_and_only_the_fullscreen_cell() {
        let mut session = Session::new();
        let bounds = Rect::new(0.0, 0.0, 1280.0, 760.0);
        assert!(shows_live(&session));
        session.set_source(Source::Photo(17));
        assert!(!shows_live(&session));
        assert_eq!(regions(&session, bounds)[0].0.source, Source::Photo(17));
        session.enter_compare();
        let live = session.add_comparison(Source::Live).unwrap();
        assert!(shows_live(&session));
        let photo = regions(&session, bounds)[0].0.id;
        assert_ne!(photo, live);
        session.enter_fullscreen(photo).unwrap();
        assert!(!shows_live(&session));
        let visible = regions(&session, bounds);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].0.source, Source::Photo(17));
        assert!(session.exit_fullscreen());
        assert!(shows_live(&session));
    }

    #[test]
    fn repeated_photo_and_resolution_switches_keep_only_visible_bitmaps() {
        let root =
            std::env::temp_dir().join(format!("easicam-bitmap-cache-{}", std::process::id()));
        let store = Store::at(&root, Default::default()).unwrap();
        let mut session = Session::new();
        let mut model = Model::new(Metrics::BASE);
        model.resize(640.0, 480.0);
        let frame = |width, height| Frame {
            data: vec![255; (width * height * 4) as usize],
            width,
            height,
        };
        let live_frames = [frame(16, 12), frame(32, 24)];
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                640,
                480,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let mut renderer = D2d::new(hwnd, D3D_DRIVER_TYPE_WARP, "d2d/warp", &store).unwrap();
            renderer.upload_choice = UploadChoice::new(Some(Upload::Copy));
            let paint = |r: &mut D2d,
                         session: &Session,
                         live: Option<&Frame>,
                         images: &BTreeMap<u64, Frame>| {
                r.scene(
                    Shown {
                        live,
                        outline: None,
                        inkless: None,
                        images,
                        failed_images: &BTreeSet::new(),
                        fresh: &BTreeSet::new(),
                        thumbnails: &BTreeMap::new(),
                        session,
                        model: &model,
                        drag: None,
                        drag_point: None,
                        countdown: None,
                        tips: &[],
                        moving: &[],
                        erasers: &[],
                    },
                    live.is_some(),
                    false,
                )
                .unwrap();
            };
            let empty = BTreeMap::new();
            for id in 17..29 {
                session.set_source(Source::Photo(id));
                let images = BTreeMap::from([(id, frame(16, 12))]);
                paint(&mut renderer, &session, None, &images);
                let bitmap = renderer.photos[&id].0.clone().unwrap();
                assert!(renderer.bitmap_payload().contains("live=0 photos=768"));
                paint(&mut renderer, &session, None, &empty);
                assert_eq!(renderer.photos[&id].0.as_ref(), Some(&bitmap));
                session.set_source(Source::Live);
                for live in &live_frames {
                    paint(&mut renderer, &session, Some(live), &empty);
                    let bytes = live.width * live.height * 4;
                    assert!(
                        renderer
                            .bitmap_payload()
                            .contains(&format!("live={bytes} photos=0"))
                    );
                }
                assert!(renderer.photos.is_empty());
            }
            drop(renderer);
            DestroyWindow(hwnd).unwrap();
        }
        if root.exists() {
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn ink_layers_use_visible_ink_bounds_when_static() {
        let region = Rect::new(0.0, 0.0, 1200.0, 800.0);
        let ink = Some(Rect::new(500.0, 300.0, 12.0, 20.0));
        let area = ink_layer_area(region, &identity(), ink, false, 16_384.0);
        assert!(area.w < 32.0 && area.h < 40.0, "{area:?}");
        assert!(area.x >= 498.0 && area.y >= 298.0, "{area:?}");
        let empty = ink_layer_area(region, &identity(), None, false, 16_384.0);
        assert_eq!(empty.w, 1.0);
        assert_eq!(empty.h, 1.0);
    }

    struct Offscreen {
        ctx: ID2D1DeviceContext,
        target: ID2D1Bitmap1,
        write: IDWriteFactory,
        formats: TextFormats,
    }

    #[test]
    fn native_text_respects_alignment_at_the_same_size() {
        use crate::canvas::Align;

        let (width, height) = (120, 96);
        unsafe {
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, width, height);
            o.ctx.BeginDraw();
            o.ctx.Clear(None);
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
                brushes: Default::default(),
            };
            for (i, align) in [Align::Left, Align::Center, Align::Right]
                .into_iter()
                .enumerate()
            {
                let row = Rect::new(0.0, i as f32 * 32.0, width as f32, 32.0);
                c.text_in("A", row, 18.0, Color(0xFFFFFFFF), align);
            }
            o.ctx.EndDraw(None, None).unwrap();
            let data = pixels(&o, width, height);
            for (i, expected) in [0..20, 50..70, 100..120].into_iter().enumerate() {
                let row = 32 * width as usize * 4;
                let text_x: Vec<_> = data[i * row..(i + 1) * row]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p[0] > 20)
                    .map(|(index, _)| index % width as usize)
                    .collect();
                assert!(!text_x.is_empty() && text_x.iter().all(|x| expected.contains(x)));
            }
        }
    }

    #[test]
    fn direct2d_and_gdi_reject_incomplete_or_mismatched_frames() {
        let o = unsafe { offscreen(D3D_DRIVER_TYPE_WARP, 4, 2) };
        let mut frame = Frame {
            width: 4,
            height: 2,
            data: vec![42; 32],
        };
        let bitmap = D2d::bitmap_for(&o.ctx, &frame).unwrap();
        D2d::update_bitmap(&bitmap, &frame).unwrap();
        let (info, pixels) = frame.dib().unwrap();
        assert_eq!((info.bmiHeader.biWidth, info.bmiHeader.biHeight), (4, -2));
        assert_eq!(pixels.len(), 32);
        frame.data.pop();
        assert!(frame.dib().is_none());
        assert!(bitmap_preview(&frame, 2).is_none());
        assert_eq!(
            D2d::bitmap_for(&o.ctx, &frame).unwrap_err().code(),
            E_INVALIDARG
        );
        assert_eq!(
            D2d::update_bitmap(&bitmap, &frame).unwrap_err().code(),
            E_INVALIDARG
        );
        // 源自身完整，但高度与旧缓存不符，不能按整个目标位图的尺寸复制。
        frame.height = 1;
        assert!(frame.dib().is_some());
        assert_eq!(
            D2d::update_bitmap(&bitmap, &frame).unwrap_err().code(),
            E_INVALIDARG
        );
    }

    #[test]
    fn oversized_bitmap_preview_keeps_full_picture_extent() {
        // 细长的原图超过宽度上限，绘制时仍映射到完整的原图区域。
        let row: Vec<u8> = (0..8)
            .flat_map(|x| {
                if x < 4 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
            })
            .collect();
        let frame = Frame {
            data: row,
            width: 8,
            height: 1,
        };
        assert!(bitmap_preview(&frame, 8).is_none());
        let preview = bitmap_preview(&frame, 4).unwrap();
        assert_eq!((preview.width, preview.height), (4, 1));
        unsafe {
            let o = offscreen(D3D_DRIVER_TYPE_WARP, frame.width, frame.height);
            let bitmap = D2d::bitmap_for(&o.ctx, &preview).unwrap();
            o.ctx.BeginDraw();
            o.ctx.DrawBitmap(
                &bitmap,
                Some(&D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: frame.width as f32,
                    bottom: frame.height as f32,
                }),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
            o.ctx.EndDraw(None, None).unwrap();
            let data = pixels(&o, frame.width, frame.height);
            assert_eq!(&data[..3], &[255, 0, 0]);
            assert_eq!(&data[28..31], &[0, 0, 255]);
        }
    }

    unsafe fn offscreen(driver: D3D_DRIVER_TYPE, w: u32, h: u32) -> Offscreen {
        unsafe {
            let mut device = None;
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let dxgi: IDXGIDevice = device.unwrap().cast().unwrap();
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
            let ctx = factory
                .CreateDevice(&dxgi)
                .unwrap()
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .unwrap();
            let target = ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                        ..Default::default()
                    },
                )
                .unwrap();
            ctx.SetTarget(&target);
            Offscreen {
                ctx,
                target,
                write: DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).unwrap(),
                formats: HashMap::new(),
            }
        }
    }

    /// The target's pixels, top-down BGRA rows.
    unsafe fn pixels(o: &Offscreen, w: u32, h: u32) -> Vec<u8> {
        unsafe {
            let read = o
                .ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ
                            | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                        ..Default::default()
                    },
                )
                .unwrap();
            read.CopyFromBitmap(None, &o.target, None).unwrap();
            let map = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
            for y in 0..h as usize {
                out.extend_from_slice(std::slice::from_raw_parts(
                    map.bits.add(y * map.pitch as usize),
                    w as usize * 4,
                ));
            }
            read.Unmap().unwrap();
            out
        }
    }

    /// A frame of the ink of `i` shown in `r` over grey, from `layers` when
    /// given and drawn directly otherwise.
    unsafe fn ink_frame(
        o: &mut Offscreen,
        layers: Option<&mut InkLayers>,
        i: &Instance,
        r: Rect,
        size: (u32, u32),
    ) -> Vec<u8> {
        unsafe { gesture_frame(o, layers, i, r, size, false) }
    }

    /// The same while a gesture is `moving` the picture.
    unsafe fn gesture_frame(
        o: &mut Offscreen,
        mut layers: Option<&mut InkLayers>,
        i: &Instance,
        r: Rect,
        size: (u32, u32),
        moving: bool,
    ) -> Vec<u8> {
        const IMAGE: (f32, f32) = (640.0, 480.0);
        unsafe {
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
                brushes: Default::default(),
            };
            if let Some(l) = layers.as_deref_mut() {
                l.update(&mut c, Some(&o.target), i, r, IMAGE, moving)
                    .unwrap();
            }
            o.ctx.BeginDraw();
            o.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.3,
                g: 0.4,
                b: 0.5,
                a: 1.0,
            }));
            o.ctx.PushAxisAlignedClip(
                &crate::render_canvas::rect(r),
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
            match layers {
                Some(l) => l.draw(&o.ctx, i.id),
                None => draw_ink(&mut c, i, r, IMAGE.0, IMAGE.1, &[]),
            }
            o.ctx.PopAxisAlignedClip();
            o.ctx.EndDraw(None, None).unwrap();
            pixels(o, size.0, size.1)
        }
    }

    fn max_difference(a: &[u8], b: &[u8]) -> u8 {
        a.iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    }

    /// An eraser shows as the original's: a pale block as big as the eraser,
    /// centred where it is, with two darker grip slots.
    #[test]
    fn an_eraser_shows_where_it_is_as_big_as_it_is() {
        unsafe {
            let (w, h) = (160u32, 160u32);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, w, h);
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
                brushes: Default::default(),
            };
            // 1152 像素宽屏上是 48×72，按它 30×45 的 1.6 倍画。
            let size = eraser_px(1152.0);
            assert_eq!(size, (48.0, 72.0));
            o.ctx.BeginDraw();
            o.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.2,
                g: 0.2,
                b: 0.2,
                a: 1.0,
            }));
            draw_erasers(&mut c, &[(Point { x: 60.0, y: 80.0 }, size)]);
            o.ctx.EndDraw(None, None).unwrap();
            let px = pixels(&o, w, h);
            let rgb = |x: u32, y: u32| {
                let k = ((y * w + x) * 4) as usize;
                [px[k + 2], px[k + 1], px[k]]
            };
            let pale = |x: u32, y: u32| rgb(x, y)[0] > 200;
            assert_eq!(rgb(44, 108), [0xF2, 0xEE, 0xEB]);
            let slot = rgb(54, 80);
            assert!(slot.iter().all(|c| *c < 0xD8), "{slot:?}");
            assert_eq!(rgb(60, 40), [0x33; 3], "nothing above it");
            assert_eq!(rgb(110, 80), [0x33; 3], "nor beside it");
            // The block is 28 by 43 of its 30 by 45, the rest its soft edge.
            let across = (0..w).filter(|&x| pale(x, 108)).count();
            let down = (0..h).filter(|&y| pale(44, y)).count();
            assert!((44..=46).contains(&across), "{across}");
            assert!((68..=70).contains(&down), "{down}");
            assert!(
                rgb(36, 80)[0] < 0x33,
                "the soft edge darkens what is under it"
            );
        }
    }

    /// Ink from its layer looks the same as ink drawn afresh while strokes are
    /// added, undone, erased and cleared and the view changes, in a region
    /// that does not start on a whole pixel.
    #[test]
    fn layered_ink_matches_ink_drawn_directly() {
        unsafe {
            let size = (360, 260);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let r = Rect::new(10.5, 7.25, 330.0, 240.0);
            let mut s = Session::new();
            s.current_mut().transform.set_zoom(1.3);
            s.current_mut().transform.pan_x = 12.0;
            let blank = ink_frame(&mut o, None, s.current(), r, size);
            let stroke = |s: &mut Session, k: usize, color: u32| {
                let i = s.current_mut();
                let at = |n: usize| Point {
                    x: 40.0 + n as f32 * 9.0,
                    y: 60.0 + k as f32 * 70.0 + 35.0 * (n as f32 * 0.35 + k as f32).sin(),
                };
                i.pen_begin(0, at(0), color, 3.0 + k as f32, None);
                for n in 1..60 {
                    i.pen_append(0, at(n), None);
                }
                i.pen_end(0);
            };
            let mut layers = InkLayers::default();
            let mut check = |s: &Session, what: &str| {
                let direct = ink_frame(&mut o, None, s.current(), r, size);
                let layered = ink_frame(&mut o, Some(&mut layers), s.current(), r, size);
                let off = max_difference(&direct, &layered);
                assert!(off <= 3, "{what}: off by {off}");
                direct
            };
            for (k, color) in [0xFFFF1000, 0xFF326ED9, 0x8066D552].into_iter().enumerate() {
                stroke(&mut s, k, color);
            }
            let three = check(&s, "three strokes");
            assert!(max_difference(&three, &blank) > 100, "ink was drawn");
            stroke(&mut s, 3, 0xFF000000);
            check(&s, "one more, added to the layer");
            assert!(s.current_mut().undo());
            assert_eq!(check(&s, "undone"), three);
            let middle = s.current().strokes[1].points[30];
            assert_eq!(s.current_mut().erase(middle, middle, (6.0, 6.0), false), 1);
            assert_eq!(s.current().strokes.len(), 4);
            check(&s, "cut in two");
            s.current_mut().transform.set_zoom(0.8);
            check(&s, "zoomed out");
            s.current_mut().clear();
            assert_eq!(check(&s, "cleared"), blank);
        }
    }

    #[test]
    fn local_erase_skips_distant_ink_on_a_full_board() {
        let mut session = Session::new();
        let i = session.current_mut();
        for k in 0..2000 {
            let x = 24.0 + (k % 50) as f32 * 38.0;
            let y = 20.0 + (k / 50) as f32 * 26.0;
            i.pen_begin(1, Point { x, y }, 0xFF102030, 4.0, Some(0.1));
            i.pen_append(
                1,
                Point {
                    x: x + 5.0,
                    y: y + 14.0,
                },
                Some(1.0),
            );
            i.pen_append(1, Point { x: x + 20.0, y }, Some(0.2));
            i.pen_end(1);
        }
        let previous = i.ink_prefix(i.strokes.len()).unwrap();
        let center = Point { x: 960.0, y: 540.0 };
        assert!(i.erase(center, center, (48.0, 72.0), false) > 0);
        let bounds = i.strokes.erased_since(previous).unwrap();
        let r = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let view = InkView::new(i, r, r.w, r.h);
        let clip = view.coverage(bounds).unwrap();
        let redraw = (0..i.strokes.len())
            .filter(|&k| view.touches_clip(i, k, clip))
            .count();
        assert!(redraw > 0 && redraw < 100, "重画 {redraw} 笔");
    }

    /// 局部多次清空、叠画后须与整层重画等价，尤其是穿过裁剪边缘的半透明线。
    #[test]
    fn erased_layers_match_full_redraw_with_overlapping_translucent_ink() {
        unsafe {
            let size = (400, 300);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let r = Rect::new(13.5, 7.25, 360.0, 270.0);
            let mut layers = InkLayers::default();
            let mut s = Session::new();
            let i = s.current_mut();
            for k in 0..10 {
                let y = 60.0 + k as f32 * 40.0;
                i.pen_begin(1, Point { x: 60.0, y }, 0x904498C3, 12.0, None);
                i.pen_append(1, Point { x: 520.0, y }, None);
                i.pen_end(1);
            }
            // 短线交叠、压感和急弯。长线穿过局部重画区，但不一定被切断。
            for k in 0..16 {
                let x = 100.0 + (k % 4) as f32 * 110.0;
                let y = 100.0 + (k / 4) as f32 * 80.0;
                i.pen_begin(1, Point { x, y }, 0x9FE12838, 11.0, Some(0.2));
                for (dx, dy, p) in [(5.0, 24.0, 1.0), (24.0, 25.0, 0.8), (34.0, -10.0, 0.2)] {
                    i.pen_append(
                        1,
                        Point {
                            x: x + dx,
                            y: y + dy,
                        },
                        Some(p),
                    );
                }
                i.pen_end(1);
            }
            let edge = Point { x: 600.0, y: 240.0 };
            i.pen_begin(1, edge, 0xFF102030, 8.0, None);
            i.pen_end(1);

            for turn in 0..4 {
                i.transform.quarter_turns = turn;
                i.transform.mirror = turn >= 2;
                i.transform.set_zoom(1.05);
                let before = ink_frame(&mut o, Some(&mut layers), i, r, size);
                let bitmap = layers.0[&i.id].bitmap.clone();
                let hit = Point { x: 234.0, y: 205.0 };
                assert!(i.erase(hit, hit, (4.0, 3.0), false) > 0);
                for k in 1..=4 {
                    let a = Point {
                        x: hit.x + k as f32 * 2.0,
                        ..hit
                    };
                    i.erase(hit, a, (4.0, 3.0), true);
                    let actual = ink_frame(&mut o, Some(&mut layers), i, r, size);
                    let expected = ink_frame(&mut o, None, i, r, size);
                    assert!(
                        max_difference(&actual, &expected) <= 3,
                        "旋转 {turn}，第 {k} 步"
                    );
                    assert!(max_difference(&actual, &before) > 20);
                }
                // 擦掉决定外框的独立点后，仍复用原位图，外框之外的墨迹不能丢。
                assert_eq!(i.erase(edge, edge, (6.0, 6.0), true), 1);
                let actual = ink_frame(&mut o, Some(&mut layers), i, r, size);
                assert_eq!(layers.0[&i.id].bitmap, bitmap);
                let direct = ink_frame(&mut o, None, i, r, size);
                assert!(max_difference(&actual, &direct) <= 3);
                assert!(i.undo());
                assert_eq!(ink_frame(&mut o, Some(&mut layers), i, r, size), before);
            }
        }
    }

    /// Rows of the frame column `x` covered by ink (red over the grey).
    fn inked_rows(px: &[u8], width: u32, x: u32) -> usize {
        px.chunks_exact(width as usize * 4)
            .filter(|row| {
                let p = &row[x as usize * 4..x as usize * 4 + 4];
                p[2] > 200 && p[1] < 80
            })
            .count()
    }

    #[test]
    fn ink_start_tapers_even_between_sparse_samples_and_keeps_dots() {
        let mut ink = vec![(80.0, 60.0, 5.0), (120.0, 60.0, 5.0)];
        taper_ink_start(&mut ink, 10.0, 0.0);
        assert_eq!(
            ink,
            [(80.0, 60.0, 0.75), (90.0, 60.0, 5.0), (120.0, 60.0, 5.0)]
        );
        let mut dot = vec![(80.0, 60.0, 5.0)];
        taper_ink_start(&mut dot, 10.0, 0.0);
        assert_eq!(dot, [(80.0, 60.0, 5.0)]);
        let mut cut = vec![(100.0, 60.0, 5.0), (120.0, 60.0, 5.0)];
        taper_ink_start(&mut cut, 10.0, 20.0);
        assert_eq!(cut, [(100.0, 60.0, 5.0), (120.0, 60.0, 5.0)]);
    }

    /// A pen pressing harder draws wider, and its layer matches it drawn afresh.
    #[test]
    fn pressure_widens_the_ink() {
        unsafe {
            let size = (400, 120);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let r = Rect::new(0.0, 0.0, 400.0, 120.0);
            let mut s = Session::new();
            // The picture is 640x480 in a 400x120 region: 0.25 window px per
            // image px, centred at window x 120..280, so 40 image px of width
            // are 10 window px and image x 80..560 is window x 140..260.
            let i = s.current_mut();
            i.pen_begin(0, Point { x: 80.0, y: 240.0 }, 0xFFFF0000, 40.0, Some(0.0));
            for n in 1..=40 {
                let p = Point {
                    x: 80.0 + n as f32 * 12.0,
                    y: 240.0,
                };
                i.pen_append(0, p, Some(n as f32 / 40.0));
            }
            let live = ink_frame(&mut o, None, s.current(), r, size);
            s.current_mut().pen_end(0);
            let direct = ink_frame(&mut o, None, s.current(), r, size);
            assert_eq!(live, direct, "drawn the same while drawing and after");
            let mut layers = InkLayers::default();
            let layered = ink_frame(&mut o, Some(&mut layers), s.current(), r, size);
            assert!(max_difference(&direct, &layered) <= 3);
            // Window x 150 is pressed at 1/12, 3.75 px wide; x 250 at 11/12,
            // 16.25 px wide.
            let light = inked_rows(&direct, size.0, 150);
            let heavy = inked_rows(&direct, size.0, 250);
            assert!((3..=4).contains(&light), "light {light}");
            assert!((15..=17).contains(&heavy), "heavy {heavy}");
        }
    }

    /// Pixels where `a` and `b` differ by more than `by` in some channel.
    fn differing(a: &[u8], b: &[u8], by: u8) -> usize {
        a.as_chunks::<4>()
            .0
            .iter()
            .zip(b.as_chunks::<4>().0)
            .filter(|(x, y)| x.iter().zip(y.iter()).any(|(p, q)| p.abs_diff(*q) > by))
            .count()
    }

    /// While a gesture moves a picture, its layer is moved along rather than
    /// drawn again until ink it does not hold comes into sight; once the
    /// gesture ends it is drawn afresh.
    #[test]
    fn a_moving_layer_follows_the_picture() {
        unsafe {
            let size = (400, 300);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let r = Rect::new(0.0, 0.0, 400.0, 300.0);
            let mut s = Session::new();
            // Ink across the whole 640x480 picture, zoomed in twice: 1.25
            // window px per picture px, the middle half in sight.
            for k in 0..6 {
                let i = s.current_mut();
                let y = 40.0 + k as f32 * 80.0;
                i.pen_begin(0, Point { x: 20.0, y }, 0xFFFF0000, 6.0, None);
                for n in 1..=60 {
                    let x = 20.0 + n as f32 * 10.0;
                    i.pen_append(
                        0,
                        Point {
                            x,
                            y: y + 20.0 * (n as f32 * 0.3).sin(),
                        },
                        None,
                    );
                }
                i.pen_end(0);
            }
            s.current_mut().transform.set_zoom(2.0);
            let id = s.current().id;
            let mut layers = InkLayers::default();
            let drawn_for = |l: &InkLayers| l.0[&id].view.0;
            let before = gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, false);
            let start = drawn_for(&layers);
            let empty = Session::new();
            let blank = ink_frame(&mut o, None, empty.current(), r, size);
            let inked = differing(&ink_frame(&mut o, None, s.current(), r, size), &blank, 40);
            // Zooming in further about the centre scales the layer up.
            s.current_mut().transform.set_zoom(2.4);
            let moved = gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, true);
            assert_eq!(drawn_for(&layers), start, "not drawn again");
            assert!(layers.0[&id].moved.is_some());
            let direct = ink_frame(&mut o, None, s.current(), r, size);
            let off = differing(&moved, &direct, 64);
            println!(
                "zoomed: {off} ({} by > 16) of {inked} inked pixels differ; {} from before",
                differing(&moved, &direct, 16),
                differing(&moved, &before, 64)
            );
            assert!(off * 10 < inked, "{off} of {inked} pixels differ");
            assert!(differing(&moved, &before, 64) > inked / 4, "it did move");
            // Panning far brings ink it does not hold into sight: drawn again,
            // holding the ink around the region too.
            s.current_mut().transform.pan_x = 150.0;
            let panned = gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, true);
            let redrawn = drawn_for(&layers);
            assert_eq!(redrawn, s.current().transform);
            assert!(layers.0[&id].size.0 > size.0, "{:?}", layers.0[&id].size);
            assert!(max_difference(&panned, &ink_frame(&mut o, None, s.current(), r, size)) <= 3);
            // A little further is within what it holds.
            s.current_mut().transform.pan_x = 200.0;
            s.current_mut().transform.pan_y = -40.0;
            gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, true);
            assert_eq!(drawn_for(&layers), redrawn);
            // A stroke finished meanwhile is drawn in at once.
            let i = s.current_mut();
            i.pen_begin(0, Point { x: 300.0, y: 250.0 }, 0xFF326ED9, 8.0, None);
            i.pen_append(0, Point { x: 340.0, y: 260.0 }, None);
            i.pen_end(0);
            let added = gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, true);
            assert_eq!(layers.0[&id].drawn, 7);
            assert!(max_difference(&added, &ink_frame(&mut o, None, s.current(), r, size)) <= 3);
            // The gesture over, it is drawn afresh for the region.
            s.current_mut().transform.pan_x = 210.0;
            gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, true);
            let after = gesture_frame(&mut o, Some(&mut layers), s.current(), r, size, false);
            assert_eq!(drawn_for(&layers), s.current().transform);
            assert_eq!(layers.0[&id].size, size);
            assert!(layers.0[&id].moved.is_none());
            assert!(max_difference(&after, &ink_frame(&mut o, None, s.current(), r, size)) <= 3);
        }
    }

    /// 40 strokes of 400 samples each across a 1920x1080 picture: a full board.
    fn busy_session() -> Session {
        let mut s = Session::new();
        for k in 0..40 {
            let i = s.current_mut();
            let y0 = 40.0 + k as f32 * 25.0;
            i.pen_begin(0, Point { x: 50.0, y: y0 }, 0xFFFF1000, 3.0, None);
            for n in 1..400 {
                let x = 50.0 + n as f32 * 4.5;
                let y = y0 + (x / 40.0).sin() * 12.0;
                i.pen_append(0, Point { x, y }, None);
            }
            i.pen_end(0);
        }
        s
    }

    fn time(label: &str, frames: u32, mut frame: impl FnMut()) {
        for _ in 0..10 {
            frame();
        }
        let start = Instant::now();
        for _ in 0..frames {
            frame();
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!("{label:40} {ms:7.3} ms/frame");
    }

    /// cargo test --release --lib render_cost -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore]
    fn render_cost() {
        unsafe {
            let (w, h) = (2560u32, 1440u32);
            let mut o = offscreen(D3D_DRIVER_TYPE_HARDWARE, w, h);
            let mut model = Model::new(Metrics::for_window(120, w));
            model.resize(w as f32, h as f32);
            model.has_frame = true;
            let session = busy_session();
            let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
            let frame = vec![128u8; 1920 * 1080 * 4];
            let video = o
                .ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: 1920,
                        height: 1080,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        ..Default::default()
                    },
                )
                .unwrap();
            // Split the ink cost: smoothing alone, and stroking raw vs smoothed points.
            let screen: Vec<Vec<(f32, f32)>> = session
                .current()
                .visible_strokes()
                .map(|s| {
                    s.points
                        .iter()
                        .map(|p| (p.x * 2560.0 / 1920.0, p.y * 2560.0 / 1920.0))
                        .collect()
                })
                .collect();
            time("smooth() only (CPU)", 120, || {
                for p in &screen {
                    std::hint::black_box(crate::canvas::smooth(p, INK_TOLERANCE));
                }
            });
            let smoothed: Vec<_> = screen
                .iter()
                .map(|p| crate::canvas::smooth(p, INK_TOLERANCE))
                .collect();
            let count = |sets: &[Vec<(f32, f32)>]| sets.iter().map(Vec::len).sum::<usize>();
            println!(
                "points: {} sampled, {} smoothed",
                count(&screen),
                count(&smoothed)
            );
            for (label, sets) in [
                ("stroke raw points", &screen),
                ("stroke smoothed points", &smoothed),
            ] {
                time(label, 120, || {
                    o.ctx.BeginDraw();
                    o.ctx.Clear(None);
                    let mut c = D2dCanvas {
                        ctx: &o.ctx,
                        write: &o.write,
                        formats: &mut o.formats,
                        brushes: Default::default(),
                    };
                    for p in sets.iter() {
                        c.stroke_path(p, Color(0xFFFF1000), 4.0);
                    }
                    o.ctx.EndDraw(None, None).unwrap();
                });
            }
            #[derive(Clone, Copy, PartialEq)]
            enum Ink {
                None,
                /// Every stroke tessellated each frame, as before the layers.
                Direct,
                /// From an up-to-date layer.
                Cached,
                /// The layer redrawn every frame, as while panning before.
                Moving,
                /// The layer moved along by a gesture.
                Gesture,
            }
            let mut layers = InkLayers::default();
            let mut moving = session.clone();
            let mut run = |label: &str, ui: bool, ink: Ink, upload: bool| {
                time(label, 120, || {
                    if upload {
                        video
                            .CopyFromMemory(None, frame.as_ptr() as *const _, 1920 * 4)
                            .unwrap();
                    }
                    let shown = if matches!(ink, Ink::Moving | Ink::Gesture) {
                        let t = &mut moving.current_mut().transform;
                        t.pan_x = 1.0 - t.pan_x;
                        moving.current()
                    } else {
                        session.current()
                    };
                    if matches!(ink, Ink::Cached | Ink::Moving | Ink::Gesture) {
                        let mut c = D2dCanvas {
                            ctx: &o.ctx,
                            write: &o.write,
                            formats: &mut o.formats,
                            brushes: Default::default(),
                        };
                        let moving = ink == Ink::Gesture;
                        layers
                            .update(
                                &mut c,
                                Some(&o.target),
                                shown,
                                rect,
                                (1920.0, 1080.0),
                                moving,
                            )
                            .unwrap();
                    }
                    o.ctx.BeginDraw();
                    o.ctx.Clear(None);
                    if upload {
                        o.ctx.DrawBitmap(
                            &video,
                            Some(&crate::render_canvas::rect(rect)),
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            None,
                            None,
                        );
                    }
                    let mut c = D2dCanvas {
                        ctx: &o.ctx,
                        write: &o.write,
                        formats: &mut o.formats,
                        brushes: Default::default(),
                    };
                    match ink {
                        Ink::Direct => draw_ink(&mut c, shown, rect, 1920.0, 1080.0, &[]),
                        Ink::Cached | Ink::Moving | Ink::Gesture => layers.draw(&o.ctx, shown.id),
                        Ink::None => {}
                    }
                    if ui {
                        model.draw(&mut c);
                    }
                    o.ctx.EndDraw(None, None).unwrap();
                });
            };
            run("clear only", false, Ink::None, false);
            run("toolbar", true, Ink::None, false);
            run("ink: every stroke each frame", false, Ink::Direct, false);
            run("ink: from its layer", false, Ink::Cached, false);
            run(
                "ink: layer redrawn (panning before)",
                false,
                Ink::Moving,
                false,
            );
            run(
                "ink: layer moved along (panning)",
                false,
                Ink::Gesture,
                false,
            );
            run("video upload + draw (1080p)", false, Ink::None, true);
            run("all, ink from its layer", true, Ink::Cached, true);
        }
    }

    // --- README screenshots --------------------------------------------------

    /// Size of the made-up presenter picture: 4:3, like the SC06's sensor.
    const DOC: (u32, u32) = (1920, 1440);

    /// A worksheet on a desk, drawn as the presenter would see it. `kind`
    /// picks the page, so photos in the sidebar differ.
    unsafe fn document(o: &mut Offscreen, kind: usize) -> ID2D1Bitmap1 {
        let (w, h) = DOC;
        unsafe {
            let bmp = o
                .ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                        ..Default::default()
                    },
                )
                .unwrap();
            o.ctx.SetTarget(&bmp);
            o.ctx.BeginDraw();
            o.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.42,
                g: 0.34,
                b: 0.27,
                a: 1.0,
            }));
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
                brushes: Default::default(),
            };
            let ink = Color(0xFF2B2B2B);
            let soft = Color(0xFF7A7A7A);
            let paper = Rect::new(300.0, 70.0, 1320.0, 1300.0);
            c.fill_round_rect(
                Rect::new(paper.x + 14.0, paper.y + 18.0, paper.w, paper.h),
                6.0,
                Color(0x55000000),
            );
            c.fill_round_rect(paper, 6.0, Color(0xFFFBFAF6));
            let line = |c: &mut D2dCanvas, s: &str, y: f32, size: f32, color: Color| {
                c.text_in(
                    s,
                    Rect::new(paper.x + 90.0, y, paper.w - 180.0, size * 1.6),
                    size,
                    color,
                    crate::canvas::Align::Left,
                );
            };
            let (title, sub, lines): (&str, &str, &[&str]) = match kind {
                0 => (
                    "第三章  二次函数",
                    "3.2  二次函数 y = ax² + bx + c 的图像和性质",
                    &[
                        "例 1  画出函数 y = x² − 2x − 3 的图像，并回答：",
                        "（1）抛物线的开口方向和对称轴；",
                        "（2）顶点坐标；",
                        "（3）抛物线与 x 轴的交点坐标。",
                    ],
                ),
                1 => (
                    "实验记录：探究凸透镜成像规律",
                    "实验器材：光具座、凸透镜（f = 10 cm）、蜡烛、光屏",
                    &[
                        "物距 u = 30 cm，像距 v = 15 cm：倒立、缩小的实像",
                        "物距 u = 20 cm，像距 v = 20 cm：倒立、等大的实像",
                        "物距 u = 15 cm，像距 v = 30 cm：倒立、放大的实像",
                        "结论：物距大于二倍焦距时，成倒立、缩小的实像。",
                    ],
                ),
                2 => (
                    "古诗词默写",
                    "《登鹳雀楼》  王之涣",
                    &[
                        "白日依山尽，黄河入海流。",
                        "欲穷千里目，更上一层楼。",
                        "",
                        "赏析：后两句寓理于景，表达积极向上的进取精神。",
                    ],
                ),
                _ => (
                    "Unit 3  单词听写",
                    "Look, listen and write.",
                    &[
                        "1. library  图书馆        2. museum  博物馆",
                        "3. hospital  医院          4. station  车站",
                        "5. cinema  电影院          6. bookstore  书店",
                        "7. turn left  向左转      8. go straight  直走",
                    ],
                ),
            };
            line(&mut c, title, paper.y + 80.0, 64.0, ink);
            line(&mut c, sub, paper.y + 200.0, 38.0, soft);
            for (k, s) in lines.iter().enumerate() {
                line(&mut c, s, paper.y + 320.0 + k as f32 * 78.0, 40.0, ink);
            }
            if kind == 0 {
                // Axes and y = x² − 2x − 3 for x in −1.8..3.8.
                let (ox, oy, u) = (paper.x + 660.0, paper.y + 900.0, 62.0);
                let grid = Color(0xFFE2E2E2);
                for k in -4..=5 {
                    let x = ox + k as f32 * u;
                    c.polyline(&[(x, oy - 4.0 * u), (x, oy + 4.6 * u)], grid, 2.0);
                }
                for k in -4..=4 {
                    let y = oy + k as f32 * u;
                    c.polyline(&[(ox - 4.6 * u, y), (ox + 5.6 * u, y)], grid, 2.0);
                }
                c.polyline(&[(ox - 4.8 * u, oy), (ox + 5.8 * u, oy)], ink, 3.0);
                c.polyline(&[(ox, oy + 4.8 * u), (ox, oy - 4.4 * u)], ink, 3.0);
                let curve: Vec<(f32, f32)> = (0..=120)
                    .map(|n| {
                        let x = -1.8 + n as f32 * 5.6 / 120.0;
                        (ox + x * u, oy - (x * x - 2.0 * x - 3.0) * u)
                    })
                    .collect();
                c.polyline(&curve, Color(0xFF1F4E8C), 4.0);
                let small = |c: &mut D2dCanvas, s: &str, x: f32, y: f32| {
                    c.text(s, Rect::new(x - 40.0, y - 22.0, 80.0, 44.0), 30.0, soft);
                };
                small(&mut c, "O", ox - 24.0, oy + 26.0);
                small(&mut c, "x", ox + 5.6 * u, oy + 30.0);
                small(&mut c, "y", ox + 26.0, oy - 4.3 * u);
            } else {
                for k in 0..5 {
                    let y = paper.y + 760.0 + k as f32 * 92.0;
                    c.polyline(
                        &[(paper.x + 90.0, y), (paper.x + paper.w - 90.0, y)],
                        Color(0xFFD8D8D8),
                        2.0,
                    );
                }
            }
            o.ctx.EndDraw(None, None).unwrap();
            o.ctx.SetTarget(&o.target);
            bmp
        }
    }

    /// The teacher's marks on the worksheet: the vertex circled, the
    /// question underlined, an arrow and a tick.
    fn mark_up(i: &mut Instance) {
        let red = 0xFFE53935;
        let blue = 0xFF1E88E5;
        let stroke = |i: &mut Instance, pts: &[(f32, f32)], color: u32, width: f32| {
            let (x, y) = pts[0];
            i.pen_begin(0, Point { x, y }, color, width, None);
            for &(x, y) in &pts[1..] {
                i.pen_append(0, Point { x, y }, None);
            }
            i.pen_end(0);
        };
        // The vertex (1, −4) sits at (1022, 1218) in the picture.
        let ring: Vec<(f32, f32)> = (0..=64)
            .map(|n| {
                let a = n as f32 / 64.0 * std::f32::consts::TAU * 1.08 - 0.6;
                (1022.0 + 58.0 * a.cos(), 1214.0 + 46.0 * a.sin())
            })
            .collect();
        stroke(i, &ring, red, 6.0);
        let under: Vec<(f32, f32)> = (0..=40)
            .map(|n| {
                (
                    672.0 + n as f32 * 14.4,
                    532.0 + (n as f32 * 0.7).sin() * 3.0,
                )
            })
            .collect();
        stroke(i, &under, red, 5.0);
        // An arrow to the vertex.
        stroke(
            i,
            &[(1360.0, 1050.0), (1240.0, 1110.0), (1112.0, 1196.0)],
            blue,
            5.0,
        );
        stroke(
            i,
            &[(1128.0, 1150.0), (1112.0, 1196.0), (1160.0, 1192.0)],
            blue,
            5.0,
        );
        stroke(
            i,
            &[(1260.0, 560.0), (1290.0, 600.0), (1360.0, 500.0)],
            blue,
            7.0,
        );
    }

    /// One whole frame of the window, as `scene` draws it. The live picture
    /// is page 0; a photo shows the page of its id.
    unsafe fn frame(
        o: &mut Offscreen,
        model: &Model,
        session: &Session,
        pictures: &HashMap<u64, ID2D1Bitmap1>,
        size: (u32, u32),
    ) -> Vec<u8> {
        let picture = |source: Source| match source {
            Source::Live => &pictures[&0],
            Source::Photo(id) => &pictures[&id],
        };
        unsafe {
            o.ctx.BeginDraw();
            o.ctx.SetTransform(&identity());
            let bg = model.appearance.video_bg();
            o.ctx.Clear(Some(&D2D1_COLOR_F {
                r: bg.r() as f32 / 255.0,
                g: bg.g() as f32 / 255.0,
                b: bg.b() as f32 / 255.0,
                a: 1.0,
            }));
            for (i, r) in regions(session, model.video_rect()) {
                o.ctx.PushAxisAlignedClip(
                    &crate::render_canvas::rect(r),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                let bitmap = picture(i.source);
                let pixels = bitmap.GetPixelSize();
                let (dw, dh) = (pixels.width as f32, pixels.height as f32);
                o.ctx.SetTransform(&transform_matrix(i, r, dw, dh));
                o.ctx.DrawBitmap(
                    bitmap,
                    None,
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
                o.ctx.SetTransform(&identity());
                let mut c = D2dCanvas {
                    ctx: &o.ctx,
                    write: &o.write,
                    formats: &mut o.formats,
                    brushes: Default::default(),
                };
                draw_ink(&mut c, i, r, dw, dh, &[]);
                o.ctx.PopAxisAlignedClip();
            }
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
                brushes: Default::default(),
            };
            model.draw_base(&mut c);
            for (id, r) in model.thumbnail_rects() {
                if let Some(bmp) = pictures.get(&id) {
                    let pixels = bmp.GetPixelSize();
                    let dest = fit_rect(pixels.width, pixels.height, r);
                    o.ctx.DrawBitmap(
                        bmp,
                        Some(&crate::render_canvas::rect(dest)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
            }
            model.draw_thumbnail_overlays(&mut c);
            model.draw_top(&mut c);
            draw_overlay(&mut c, model, session, None, None);
            o.ctx.EndDraw(None, None).unwrap();
            pixels(o, size.0, size.1)
        }
    }

    fn save_png(path: &std::path::Path, bgra: &[u8], (w, h): (u32, u32)) {
        let rgba: Vec<u8> = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], 255])
            .collect();
        image::save_buffer(path, &rgba, w, h, image::ExtendedColorType::Rgba8).unwrap();
        println!("wrote {}", path.display());
    }

    #[cfg(not(target_vendor = "win7"))]
    #[test]
    #[ignore = "需要 EASICAM_VIDEO_SAMPLE 和 EASICAM_SHOTS"]
    fn video_menu_screenshots() {
        let _mf = crate::mf::MfThread::init().unwrap();
        let path = PathBuf::from(std::env::var_os("EASICAM_VIDEO_SAMPLE").unwrap());
        let dir = PathBuf::from(std::env::var_os("EASICAM_SHOTS").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let size = (1280, 720);
        let mut o = unsafe { offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1) };
        let mut m = Model::new(Metrics::for_window(96, size.0));
        m.resize(size.0 as f32, size.1 as f32);
        m.has_frame = true;
        let mut session = Session::new();
        let (info, poster) = crate::video::probe(&path).unwrap();
        let mut pictures = HashMap::new();
        pictures.insert(1, D2d::bitmap_for(&o.ctx, &frame_of(poster)).unwrap());
        session.set_source(Source::Photo(1));
        m.is_live = false;
        m.media = Some(crate::ui::MediaBar::new(info.duration.as_secs_f64(), 0.5));
        let shot = unsafe { frame(&mut o, &m, &session, &pictures, size) };
        save_png(&dir.join("video-open.png"), &shot, size);
        let (x, y) = m.item_center("menu").unwrap();
        m.pointer_down(x, y);
        m.pointer_up(x, y);
        m.settle();
        let shot = unsafe { frame(&mut o, &m, &session, &pictures, size) };
        save_png(&dir.join("video-menu.png"), &shot, size);
    }

    /// 用实际课件绘制右侧栏。设置 EASICAM_PDF_SAMPLE 和 EASICAM_SHOTS 后手动运行。
    #[cfg(not(target_vendor = "win7"))]
    #[test]
    #[ignore]
    fn pdf_sidebar_screenshots() {
        let path = PathBuf::from(std::env::var_os("EASICAM_PDF_SAMPLE").unwrap());
        let dir = PathBuf::from(std::env::var_os("EASICAM_SHOTS").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let (pages, _, _) = crate::pdf::inspect(&path).unwrap();
        for size in [(1600u32, 900u32), (1024, 768)] {
            let mut o = unsafe { offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1) };
            let mut pictures = HashMap::new();
            pictures.insert(0, unsafe { document(&mut o, 0) });
            pictures.insert(1, unsafe { document(&mut o, 1) });
            let mut m = Model::new(Metrics::for_window(96, size.0));
            m.resize(size.0 as f32, size.1 as f32);
            m.has_frame = true;
            m.photo_rows = vec![
                (1, "课堂作业.jpg".into()),
                (2, path.file_name().unwrap().to_string_lossy().into_owned()),
            ];
            m.add_pdf(1, 2, pages);
            m.pdf_imported();
            m.settle();
            let mut session = Session::new();
            for state in ["collapsed", "expanded", "selected"] {
                for (id, _) in m.thumbnail_rects() {
                    if id >= 2 && !pictures.contains_key(&id) {
                        let thumb = crate::pdf::render(&path, (id - 2) as u32, 384, 240).unwrap();
                        pictures.insert(id, D2d::bitmap_for(&o.ctx, &frame_of(thumb)).unwrap());
                    }
                }
                let shot = unsafe { frame(&mut o, &m, &session, &pictures, size) };
                save_png(
                    &dir.join(format!("pdf-{state}-{}.png", size.0)),
                    &shot,
                    size,
                );
                let target = if state == "collapsed" { 2 } else { 3 };
                let Some((_, r)) = m
                    .thumbnail_rects()
                    .into_iter()
                    .find(|(id, _)| *id == target)
                else {
                    break;
                };
                let (x, y) = (r.x + r.w / 2., r.y + r.h / 2.);
                m.pointer_down(x, y);
                if let Some(Command::Photo(id)) = m.pointer_up(x, y) {
                    session.set_source(Source::Photo(id));
                    m.is_live = false;
                    let page = crate::pdf::render(&path, (id - 2) as u32, 2560, 2560).unwrap();
                    pictures.insert(id, D2d::bitmap_for(&o.ctx, &frame_of(page)).unwrap());
                }
            }
        }
    }

    /// The README's pictures, of a made-up worksheet (no camera is opened):
    /// cargo test --lib readme_screenshots -- --ignored --nocapture
    /// They go to `docs/images`, or to the folder in EASICAM_SHOTS.
    #[test]
    #[ignore]
    fn readme_screenshots() {
        let dir = std::env::var_os("EASICAM_SHOTS")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("docs/images"));
        std::fs::create_dir_all(&dir).unwrap();
        let size = (1600u32, 900u32);
        unsafe {
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let mut pictures = HashMap::new();
            for (id, kind) in [(0u64, 0usize), (1, 1), (2, 2), (3, 3)] {
                pictures.insert(id, document(&mut o, kind));
            }
            let fresh = || {
                let mut m = Model::new(Metrics::for_window(96, size.0));
                m.resize(size.0 as f32, size.1 as f32);
                m.has_frame = true;
                m.cameras = vec![(0, "希沃展台 SC06".into())];
                m.current_camera = Some(0);
                m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
                m.photo_rows = vec![
                    (1, "物理实验.jpg".into()),
                    (2, "语文默写.jpg".into()),
                    (3, "英语听写.jpg".into()),
                ];
                m
            };
            let click = |m: &mut Model, id: &str| {
                let (x, y) = m.item_center(id).expect(id);
                m.pointer_down(x, y);
                m.pointer_up(x, y);
                m.settle();
            };
            let mut live = Session::new();
            mark_up(live.current_mut());

            let m = fresh();
            let shot = frame(&mut o, &m, &live, &pictures, size);
            save_png(&dir.join("live.png"), &shot, size);

            let mut m = fresh();
            click(&mut m, "pen");
            click(&mut m, "pen");
            let shot = frame(&mut o, &m, &live, &pictures, size);
            save_png(&dir.join("pen.png"), &shot, size);

            let mut m = fresh();
            click(&mut m, "adjust");
            let shot = frame(&mut o, &m, &live, &pictures, size);
            save_png(&dir.join("adjust.png"), &shot, size);

            let mut m = fresh();
            click(&mut m, "panel");
            let shot = frame(&mut o, &m, &live, &pictures, size);
            save_png(&dir.join("photos.png"), &shot, size);

            let mut m = fresh();
            // Live last, so it is the active cell and gets the marks.
            let mut compare = Session::new();
            for source in [
                Source::Photo(1),
                Source::Photo(2),
                Source::Photo(3),
                Source::Live,
            ] {
                compare.add_comparison(source).unwrap();
            }
            mark_up(compare.current_mut());
            m.compare = true;
            let shot = frame(&mut o, &m, &compare, &pictures, size);
            save_png(&dir.join("compare.png"), &shot, size);
        }
    }

    /// 自动扫描's dialog and each status's tips over a made-up worksheet, to
    /// look at: EASICAM_SHOTS=<folder> cargo test --lib scan_screenshots --
    /// --ignored --nocapture
    #[test]
    #[ignore]
    fn scan_screenshots() {
        use crate::doc_scan::flow::Status;
        let dir = PathBuf::from(std::env::var_os("EASICAM_SHOTS").expect("EASICAM_SHOTS"));
        std::fs::create_dir_all(&dir).unwrap();
        let size = (1600u32, 900u32);
        unsafe {
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let pictures = HashMap::from([(0u64, document(&mut o, 0))]);
            let fresh = || {
                let mut m = Model::new(Metrics::for_window(96, size.0));
                m.resize(size.0 as f32, size.1 as f32);
                m.has_frame = true;
                m.presenter = crate::camera::presenter("vid_1ff7&pid_0f51");
                m
            };
            let live = Session::new();
            let mut m = fresh();
            let (x, y) = m.item_center("scan").unwrap();
            m.pointer_down(x, y);
            m.pointer_up(x, y);
            let shot = frame(&mut o, &m, &live, &pictures, size);
            save_png(&dir.join("scan-dialog.png"), &shot, size);
            for (name, status, ago) in [
                ("prepare", Status::PrepareSearch, 0),
                ("search", Status::Search, 500),
                ("enhance", Status::Enhance, 400),
                ("finish", Status::FinishEnhance, 300),
                ("first-error", Status::FirstError, 0),
                ("second-error", Status::SecondError, 0),
                ("rescan", Status::Rescan, 0),
            ] {
                let mut m = fresh();
                m.scan = Some(crate::ui::ScanState {
                    status,
                    since: Instant::now() - Duration::from_millis(ago),
                    countdown: (status == Status::Rescan).then_some(3),
                });
                let shot = frame(&mut o, &m, &live, &pictures, size);
                save_png(&dir.join(format!("scan-{name}.png")), &shot, size);
            }
        }
    }
}
