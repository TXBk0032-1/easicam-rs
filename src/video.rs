//! Imported videos (4419 behaviour §9): poster frames and playback.
//!
//! 4419 plays through DirectShow with the LAV Filters and ffdshow it ships.
//! We add no codecs and use Windows' own Media Foundation Media Engine (the
//! system's HTML5 `<video>` engine) in frame-server mode: it decodes, keeps
//! sound and picture in step and plays the sound itself; each new picture is
//! copied into a WIC bitmap and on into plain BGRA [`Pixels`] for the
//! window. What plays is what Windows plays: MP4 (H.264/HEVC where the
//! codecs are installed), WMV, AVI, 3GP and MKV; RM, RMVB and FLV only with
//! a codec pack. A file Windows cannot play says so when it is imported.
//!
//! Every page is 1280 x 720 on black (4419's `Video` element), the picture
//! fitted inside with its aspect kept, so the ink on a video page keeps its
//! place on the poster and on every frame.
//!
//! Each engine lives on one thread: the import worker's to probe, a player
//! thread of its own to play.

use crate::storage::Pixels;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(any(not(target_vendor = "win7"), test))]
use std::sync::mpsc::Receiver;
#[cfg(not(target_vendor = "win7"))]
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
#[cfg(any(not(target_vendor = "win7"), test))]
use std::time::Instant;
use windows::Win32::Foundation::RECT;
#[cfg(not(target_vendor = "win7"))]
use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, REGDB_E_CLASSNOTREG};
#[cfg(not(target_vendor = "win7"))]
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
#[cfg(not(target_vendor = "win7"))]
use windows::Win32::Graphics::Imaging::*;
#[cfg(not(target_vendor = "win7"))]
use windows::Win32::Media::MediaFoundation::*;
#[cfg(not(target_vendor = "win7"))]
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
#[cfg(not(target_vendor = "win7"))]
use windows::core::{BSTR, HRESULT, Interface, implement};

mod posters;
#[cfg(any(target_vendor = "win7", test))]
mod win7;
#[cfg(any(target_vendor = "win7", test))]
mod win7_audio;
pub(crate) use posters::{expire_posters, reuse_poster, trim_posters};
mod win7_frames;
mod win7_reader;

pub use crate::storage::{
    VIDEO_EXTENSIONS as EXTENSIONS, VIDEO_PAGE as PAGE, is_video_path as is_video,
};

/// A 16:9 poster page sized for the 160 px video-thumbnail bound.
pub const THUMBNAIL_PAGE: (u32, u32) = (160, 90);

/// 4419's `AudioFilter`: listed under 全部 but never imported.
pub const AUDIO_EXTENSIONS: [&str; 5] = ["mp3", "wav", "wma", "ogg", "aac"];
/// How long a file may take to open or to seek before it counts as broken.
const WAIT: Duration = Duration::from_secs(10);

/// Whether `path` names a sound file, which an import skips.
pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| AUDIO_EXTENSIONS.iter().any(|a| a.eq_ignore_ascii_case(e)))
}

/// Where the poster frame is taken (`Video.InitializeVideoThumbnail`): the
/// second second, or for a shorter video min(1 s, its length).
pub fn poster_time(duration: f64) -> f64 {
    if duration >= 2.0 {
        2.0
    } else {
        duration.clamp(0.0, 1.0)
    }
}

/// What an import learns of a video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub duration: Duration,
}

/// The engine's state changes, from its callback thread, for the thread
/// that owns the engine to read.
#[implement(IMFMediaEngineNotify)]
#[cfg(not(target_vendor = "win7"))]
struct Notify {
    events: Mutex<Sender<u32>>,
}

#[cfg(not(target_vendor = "win7"))]
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, _param2: u32) -> windows::core::Result<()> {
        if let Ok(events) = self.events.lock() {
            let _ = events.send(event);
        }
        Ok(())
    }
}

/// One opened video, in frame-server mode.
#[cfg(not(target_vendor = "win7"))]
struct Engine {
    engine: IMFMediaEngine,
    events: Receiver<u32>,
    target: IWICBitmap,
    width: u32,
    height: u32,
    duration: f64,
    page: (u32, u32),
}

fn failed(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

#[cfg(not(target_vendor = "win7"))]
fn media_duration(engine: &IMFMediaEngine) -> f64 {
    let seconds = unsafe { engine.GetDuration() };
    if Duration::try_from_secs_f64(seconds).is_ok() {
        seconds
    } else {
        0.0
    }
}

#[cfg(not(target_vendor = "win7"))]
impl Engine {
    /// Open `path` and wait for its size and length. The caller's thread has
    /// COM and Media Foundation started.
    fn open(path: &Path, page: (u32, u32)) -> io::Result<Self> {
        let (tx, events) = channel();
        let notify: IMFMediaEngineNotify = Notify {
            events: Mutex::new(tx),
        }
        .into();
        let engine = unsafe {
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| {
                        if matches!(e.code(), REGDB_E_CLASSNOTREG | CLASS_E_CLASSNOTAVAILABLE) {
                            io::Error::new(io::ErrorKind::Unsupported, "系统没有可用的视频播放组件")
                        } else {
                            failed(e)
                        }
                    })?;
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2).map_err(failed)?;
            let attributes = attributes.ok_or_else(|| failed("no attributes"))?;
            attributes
                .SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)
                .map_err(failed)?;
            attributes
                .SetUINT32(
                    &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                    DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
                )
                .map_err(failed)?;
            factory.CreateInstance(0, &attributes).map_err(failed)?
        };
        let shut = |e: io::Error| {
            unsafe {
                let _ = engine.Shutdown();
            }
            e
        };
        let url = BSTR::from(path.as_os_str().to_string_lossy().as_ref());
        unsafe {
            engine.SetAutoPlay(false).map_err(failed).map_err(shut)?;
            engine
                .SetPreload(MF_MEDIA_ENGINE_PRELOAD_AUTOMATIC)
                .map_err(failed)
                .map_err(shut)?;
            engine.SetSource(&url).map_err(failed).map_err(shut)?;
            engine.Load().map_err(failed).map_err(shut)?;
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(e) if e == MF_MEDIA_ENGINE_EVENT_LOADEDDATA.0 as u32 => break,
                Ok(e) if e == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 => {
                    return Err(shut(failed(error_text(&engine))));
                }
                Ok(_) => {}
                Err(_) => return Err(shut(failed("打开超时"))),
            }
        }
        let (mut w, mut h) = (0u32, 0u32);
        let size = unsafe { engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) };
        if size.is_err() || w == 0 || h == 0 {
            return Err(shut(failed("没有视频画面")));
        }
        let duration = media_duration(&engine);
        let target = unsafe {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(failed)
                    .map_err(shut)?;
            wic.CreateBitmap(
                page.0,
                page.1,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapCacheOnLoad,
            )
            .map_err(failed)
            .map_err(shut)?
        };
        Ok(Self {
            engine,
            events,
            target,
            width: w,
            height: h,
            duration,
            page,
        })
    }

    fn info(&self) -> Info {
        Info {
            width: self.width,
            height: self.height,
            duration: Duration::from_secs_f64(self.duration),
        }
    }

    /// The time stamp of the picture the engine has ready, in 100 ns units;
    /// none while it has none (S_FALSE). It stays the same until the next one.
    fn tick(&self) -> Option<i64> {
        let mut pts = 0i64;
        let hr: HRESULT = unsafe {
            (Interface::vtable(&self.engine).OnVideoStreamTick)(
                Interface::as_raw(&self.engine),
                &mut pts,
            )
        };
        (hr.0 == 0).then_some(pts)
    }

    /// The current picture fitted into the page on black.
    fn frame(&self) -> io::Result<Pixels> {
        let (pw, ph) = self.page;
        let dest = fit(self.width, self.height, pw, ph);
        let black = MFARGB {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbAlpha: 255,
        };
        unsafe {
            self.engine
                .TransferVideoFrame(&self.target, None, &dest, Some(&black))
                .map_err(failed)?;
            let whole = WICRect {
                X: 0,
                Y: 0,
                Width: pw as i32,
                Height: ph as i32,
            };
            let lock = self
                .target
                .Lock(&whole, WICBitmapLockRead.0 as u32)
                .map_err(failed)?;
            let stride = i32::try_from(lock.GetStride().map_err(failed)?).map_err(failed)?;
            let mut size = 0u32;
            let mut data = std::ptr::null_mut();
            lock.GetDataPointer(&mut size, &mut data).map_err(failed)?;
            let (row, len) =
                crate::frame_layout::packed_layout(pw, ph).ok_or_else(|| failed("画面尺寸无效"))?;
            // 已锁定整个 BGRA 位图。只读取每行有效像素，不借用可能未初始化的填充。
            let src = crate::frame_layout::PixelRows::from_raw(
                data,
                size as usize,
                0,
                stride,
                row as usize,
                ph as usize,
            )
            .ok_or_else(|| failed("画面缓冲区不完整"))?;
            let mut out = Vec::with_capacity(len);
            for y in 0..src.height() {
                out.extend_from_slice(src.row(y));
            }
            // Opaque, whatever the decoder left in alpha.
            for px in out.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            Ok(Pixels {
                data: out,
                width: pw,
                height: ph,
            })
        }
    }

    /// 定位后等待画面。未知时长时直接等待首个解码帧。
    fn frame_at(&self, seconds: Option<f64>) -> io::Result<Pixels> {
        if let Some(seconds) = seconds {
            unsafe { self.engine.SetCurrentTime(seconds).map_err(failed)? };
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        let mut seeked = seconds.is_none();
        while Instant::now() < deadline {
            while let Ok(e) = self.events.try_recv() {
                if e == MF_MEDIA_ENGINE_EVENT_SEEKED.0 as u32 {
                    seeked = true;
                } else if e == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
                    return Err(failed(error_text(&self.engine)));
                }
            }
            // In frame-server mode a seek only completes while its frames
            // are asked for.
            let shown = self.tick();
            // 解码帧可能早于 SEEKED 到达，目标时间戳已经足以确认定位。
            if let Some(pts) = shown
                && (seeked || seconds.is_some_and(|s| pts == (s * 10_000_000.).round() as i64))
            {
                return self.frame();
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "读取画面超时"))
    }
}

#[cfg(not(target_vendor = "win7"))]
impl Drop for Engine {
    fn drop(&mut self) {
        // Breaks the engine's hold on its callback.
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}

#[cfg(not(target_vendor = "win7"))]
fn error_text(engine: &IMFMediaEngine) -> String {
    let code = unsafe { engine.GetError() }.ok().map(|e| unsafe {
        (
            e.GetErrorCode(),
            e.GetExtendedErrorCode().err().map(|e| e.code().0),
        )
    });
    match code {
        Some((4, _)) => "格式不受支持".into(),
        Some((3, _)) => "无法解码".into(),
        Some((c, Some(x))) => format!("播放错误 {c}（{x:#010x}）"),
        Some((c, None)) => format!("播放错误 {c}"),
        None => "播放错误".into(),
    }
}

/// `w` x `h` fitted inside `pw` x `ph`, centred.
fn fit(w: u32, h: u32, pw: u32, ph: u32) -> RECT {
    let scale = (pw as f64 / w as f64).min(ph as f64 / h as f64);
    let dw = ((w as f64 * scale).round() as i32).clamp(1, pw as i32);
    let dh = ((h as f64 * scale).round() as i32).clamp(1, ph as i32);
    let left = (pw as i32 - dw) / 2;
    let top = (ph as i32 - dh) / 2;
    RECT {
        left,
        top,
        right: left + dw,
        bottom: top + dh,
    }
}

/// Open `path`, read its size and length and its poster frame. Fails for a
/// file Windows cannot play. The calling thread has COM and Media
/// Foundation started (`mf::MfThread`).
pub fn probe(path: &Path) -> io::Result<(Info, Pixels)> {
    posters::load(path, PAGE)
}

/// 生成缩略图尺寸的封面，也供导入时验证视频可解码。
pub fn probe_thumbnail(path: &Path) -> io::Result<(Info, Pixels)> {
    posters::load(path, THUMBNAIL_PAGE)
}

#[cfg(not(target_vendor = "win7"))]
fn probe_page(path: &Path, page: (u32, u32)) -> io::Result<(Info, Pixels)> {
    let engine = Engine::open(path, page)?;
    let seconds = (engine.duration > 0.0).then(|| {
        // 片尾的时间戳可能落在最后一个可解码画面之后。
        let before_end = engine.duration - (engine.duration * 0.10).min(0.05);
        poster_time(engine.duration).min(before_end)
    });
    match engine.frame_at(seconds) {
        Ok(poster) => Ok((engine.info(), poster)),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            // 暂停状态下部分解码器不再报告新帧，改用独立的同步视频流读取器。
            drop(engine);
            reader_poster(path, page)
        }
        Err(e) => Err(e),
    }
}

#[cfg(target_vendor = "win7")]
fn probe_page(path: &Path, page: (u32, u32)) -> io::Result<(Info, Pixels)> {
    reader_poster(path, page)
}

fn reader_poster(path: &Path, page: (u32, u32)) -> io::Result<(Info, Pixels)> {
    let mut reader = win7_frames::VideoReader::open(path, page)?;
    let info = reader.info();
    let seconds = info.duration.as_secs_f64();
    if seconds > 0.0 {
        let before_end = seconds - (seconds * 0.10).min(0.05);
        let target = poster_time(seconds).min(before_end);
        reader.seek((target * 10_000_000.).round() as i64)?;
    }
    let (_, frame) = reader.next_frame()?.ok_or_else(|| failed("没有视频画面"))?;
    Ok((info, frame))
}

/// What a player has reached, for the window to show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub ready: bool,
    /// Seconds.
    pub position: f64,
    pub duration: f64,
    /// How many times it played to the end; each time it went back to the
    /// start, paused.
    pub ends: u32,
    /// The video could not be opened or stopped playing (MediaFailed).
    pub failed: Option<String>,
}

enum Control {
    Play,
    Pause,
    Seek(f64),
    Volume(f64),
    Step(bool),
    Rate(f64),
}

#[derive(Default)]
struct Slots {
    frame: Mutex<Option<Pixels>>,
    status: Mutex<Status>,
    warning: Mutex<Option<(&'static str, f64)>>,
}

/// One video playing on a thread of its own, from its start; gone when
/// dropped (4419 stops a video whose page is left).
pub struct Player {
    tx: Option<Sender<Control>>,
    slots: Arc<Slots>,
}

/// How often the player thread looks for a new picture and for orders.
const POLL: Duration = Duration::from_millis(5);

impl Player {
    /// Open `path` at `volume` (0..=1), paused at the start. `wake` runs on
    /// the player's thread whenever a new picture or status is ready.
    pub fn open(path: PathBuf, volume: f64, wake: impl Fn() + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let slots = Arc::new(Slots::default());
        let shared = slots.clone();
        thread::spawn(move || {
            let report = |e: io::Error| {
                shared.status.lock().unwrap().failed = Some(e.to_string());
                wake();
            };
            let _mf = match crate::mf::MfThread::init() {
                Ok(mf) => mf,
                Err(e) => return report(failed(e)),
            };
            let result = play_file(&path, volume, &rx, &shared, &wake);
            if let Err(e) = result {
                report(e);
            }
        });
        Self {
            tx: Some(tx),
            slots,
        }
    }

    fn send(&self, c: Control) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(c);
        }
    }

    pub fn play(&self) {
        self.send(Control::Play);
    }

    pub fn pause(&self) {
        self.send(Control::Pause);
    }

    pub fn seek(&self, seconds: f64) {
        self.send(Control::Seek(seconds));
    }

    pub fn step(&self, forward: bool) {
        self.send(Control::Step(forward));
    }

    pub fn set_rate(&self, rate: f64) {
        if (0.25..=2.).contains(&rate) {
            self.send(Control::Rate(rate));
        }
    }

    pub fn take_warning(&self) -> Option<(&'static str, f64)> {
        self.slots.warning.lock().unwrap().take()
    }

    pub fn set_volume(&self, volume: f64) {
        self.send(Control::Volume(volume));
    }

    /// The newest picture since the last call.
    pub fn take_frame(&self) -> Option<Pixels> {
        self.slots.frame.lock().unwrap().take()
    }

    pub fn status(&self) -> Status {
        self.slots.status.lock().unwrap().clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // Closing the channel ends the thread within a poll, or once a file
        // still opening has opened; the window does not wait for that.
        self.tx = None;
    }
}

/// 只有时长已知时才允许定位。
fn seek_target(seconds: f64, duration: f64) -> Option<f64> {
    (duration.is_finite() && duration > 0.0 && seconds.is_finite())
        .then(|| seconds.clamp(0.0, duration))
}

/// The player thread: carry out orders, hand on each new picture, and go
/// back to the start, paused, at the end.
#[cfg(target_vendor = "win7")]
use win7::play as play_file;

#[cfg(not(target_vendor = "win7"))]
fn play_file(
    path: &Path,
    volume: f64,
    rx: &Receiver<Control>,
    slots: &Slots,
    wake: &(impl Fn() + ?Sized),
) -> io::Result<()> {
    let engine = Engine::open(path, PAGE)?;
    let e = &engine.engine;
    unsafe {
        let _ = e.SetVolume(volume.clamp(0.0, 1.0));
    }
    {
        let mut status = slots.status.lock().unwrap();
        status.duration = engine.duration;
        status.ready = true;
    }
    wake();
    let mut duration = engine.duration;
    let mut last = None;
    let mut steps = None;
    let mut stepped_to: Option<i64> = None;
    loop {
        let mut order = match rx.recv_timeout(POLL) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        // Seeks pile up while the progress is dragged: only the newest counts.
        let mut seek = None;
        while let Some(c) = order.take() {
            unsafe {
                match c {
                    Control::Play => {
                        stepped_to = None;
                        steps = None;
                        if let Some(s) = seek.take() {
                            e.SetCurrentTime(s).map_err(failed)?;
                            last = None;
                        }
                        e.Play().map_err(failed)?;
                    }
                    Control::Pause => {
                        e.Pause().map_err(failed)?;
                    }
                    Control::Seek(s) => {
                        seek = seek_target(s, duration);
                        // SetCurrentTime 会先更新播放时钟，旧帧可能仍在队列中。
                        stepped_to = seek
                            .filter(|_| e.IsPaused().as_bool())
                            .map(|s| (s * 10_000_000.).round() as i64);
                    }
                    Control::Rate(rate) => {
                        if e.SetPlaybackRate(rate).is_err() {
                            *slots.warning.lock().unwrap() =
                                Some(("当前视频不支持此倍速", e.GetPlaybackRate()));
                            wake();
                        }
                    }
                    Control::Step(forward) => {
                        e.Pause().map_err(failed)?;
                        // MediaEngine 某些解码器后退时使用 1/24 秒，改用样本时间戳。
                        let current = seek
                            .map(|s| (s * 10_000_000.).round() as i64)
                            .or(stepped_to)
                            .or(last)
                            .unwrap_or_else(|| (e.GetCurrentTime() * 10_000_000.).round() as i64);
                        let target = (|| -> io::Result<i64> {
                            if steps.is_none() {
                                steps = Some(win7_frames::VideoReader::open(path, PAGE)?);
                            }
                            steps.as_mut().unwrap().adjacent_pts(current, forward)
                        })();
                        match target {
                            Ok(pts) => {
                                stepped_to = Some(pts);
                                seek = Some(pts as f64 / 10_000_000.);
                            }
                            Err(err) => {
                                crate::diagnostic!("逐帧读取失败: {err}");
                                if e.cast::<IMFMediaEngineEx>()
                                    .and_then(|ex| ex.FrameStep(forward))
                                    .is_err()
                                {
                                    *slots.warning.lock().unwrap() =
                                        Some(("当前视频不支持逐帧", e.GetPlaybackRate()));
                                    wake();
                                }
                                last = None;
                            }
                        }
                    }
                    Control::Volume(v) => {
                        let _ = e.SetVolume(v.clamp(0.0, 1.0));
                    }
                }
            }
            order = rx.try_recv().ok();
        }
        if let Some(s) = seek {
            unsafe {
                e.SetCurrentTime(s).map_err(failed)?;
            }
            last = None;
        }
        let mut changed = false;
        while let Ok(event) = engine.events.try_recv() {
            if event == MF_MEDIA_ENGINE_EVENT_ENDED.0 as u32 {
                stepped_to = None;
                last = None;
                steps = None;
                unsafe {
                    let _ = e.Pause();
                    let _ = e.SetCurrentTime(0.0);
                }
                let mut status = slots.status.lock().unwrap();
                status.ends += 1;
                status.position = 0.0;
                changed = true;
            } else if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
                return Err(failed(error_text(e)));
            } else if event == MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE.0 as u32 {
                duration = media_duration(e);
                slots.status.lock().unwrap().duration = duration;
                changed = true;
            }
        }
        if let Some(pts) = engine.tick()
            && last != Some(pts)
        {
            last = Some(pts);
            match engine.frame() {
                Ok(p) => {
                    *slots.frame.lock().unwrap() = Some(p);
                    changed = true;
                }
                Err(err) => crate::diagnostic!("video frame: {err}"),
            }
        }
        let position = unsafe { e.GetCurrentTime() };
        slots.status.lock().unwrap().position = position;
        if changed {
            wake();
        }
    }
}

/// Uncompressed AVIs written for tests: no encoder needed, and Windows plays
/// them without any codec.
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::Path;

    fn chunk(out: &mut Vec<u8>, id: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
    }

    fn list(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
        let mut inner = kind.to_vec();
        inner.extend_from_slice(body);
        chunk(out, b"LIST", &inner);
    }

    fn u32s(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// Frame `n`'s colour as (blue, green, red): every second its own.
    pub fn color(n: u32, fps: u32) -> (u8, u8, u8) {
        let second = n / fps;
        [(200, 40, 40), (40, 200, 40), (40, 40, 200), (200, 200, 40)][second as usize % 4]
    }

    /// Write a `width` x `height` 24-bit AVI of `frames` frames at `fps`.
    pub fn write_avi(path: &Path, width: u32, height: u32, fps: u32, frames: u32) {
        let row = (width * 3).div_ceil(4) * 4;
        let size = row * height;
        let mut avih = u32s(&[
            1_000_000 / fps,
            size * fps,
            0,
            0x10, // AVIF_HASINDEX
            frames,
            0,
            1,
            size,
            width,
            height,
        ]);
        avih.extend_from_slice(&[0; 16]);
        let mut strh = b"vidsDIB ".to_vec();
        strh.extend_from_slice(&u32s(&[0, 0, 0, 1, fps, 0, frames, size, u32::MAX, 0]));
        for v in [0u16, 0, width as u16, height as u16] {
            strh.extend_from_slice(&v.to_le_bytes());
        }
        let mut strf = u32s(&[40, width, height]);
        strf.extend_from_slice(&1u16.to_le_bytes());
        strf.extend_from_slice(&24u16.to_le_bytes());
        strf.extend_from_slice(&u32s(&[0, size, 0, 0, 0, 0]));
        let mut strl = vec![];
        chunk(&mut strl, b"strh", &strh);
        chunk(&mut strl, b"strf", &strf);
        let mut hdrl = vec![];
        chunk(&mut hdrl, b"avih", &avih);
        list(&mut hdrl, b"strl", &strl);

        let mut movi = vec![];
        let mut index = vec![];
        for n in 0..frames {
            let (b, g, r) = color(n, fps);
            let mut data = vec![0u8; size as usize];
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let at = y * row as usize + x * 3;
                    data[at..at + 3].copy_from_slice(&[b, g, r]);
                }
            }
            // Offsets count from the "movi" type.
            index.extend_from_slice(b"00db");
            index.extend_from_slice(&u32s(&[0x10, movi.len() as u32 + 4, size]));
            chunk(&mut movi, b"00db", &data);
        }
        let mut body = b"AVI ".to_vec();
        list(&mut body, b"hdrl", &hdrl);
        list(&mut body, b"movi", &movi);
        chunk(&mut body, b"idx1", &index);
        let mut file = vec![];
        chunk(&mut file, b"RIFF", &body);
        std::fs::write(path, file).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mf::MfThread;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "easicam-video-{name}-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn pixel(p: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let at = (y * p.width + x) as usize * 4;
        p.data[at..at + 4].try_into().unwrap()
    }

    fn near(a: [u8; 4], (b, g, r): (u8, u8, u8)) -> bool {
        let d = |x: u8, y: u8| (x as i32 - y as i32).abs() <= 24;
        d(a[0], b) && d(a[1], g) && d(a[2], r)
    }

    #[test]
    fn videos_are_told_apart_by_extension() {
        for name in [
            "a.MP4", "b.rmvb", "c.3gp", "d.mkv", "e.Flv", "f.wmv", "g.avi", "h.rm",
        ] {
            assert!(is_video(Path::new(name)), "{name}");
        }
        for name in ["a.jpg", "b.mp3", "c", "d.mp4.png", "e.mov"] {
            assert!(!is_video(Path::new(name)), "{name}");
        }
        assert!(is_audio(Path::new("x.WAV")));
        assert!(!is_audio(Path::new("x.mp4")));
    }

    #[test]
    fn poster_is_at_two_seconds_or_one_or_the_end() {
        assert_eq!(poster_time(90.0), 2.0);
        assert_eq!(poster_time(2.0), 2.0);
        assert_eq!(poster_time(1.5), 1.0);
        assert_eq!(poster_time(0.4), 0.4);
        assert_eq!(poster_time(0.0), 0.0);
    }

    #[test]
    fn a_seek_goes_where_asked_within_a_known_length() {
        assert_eq!(seek_target(2.0, 3.0), Some(2.0));
        assert_eq!(seek_target(5.0, 3.0), Some(3.0));
        assert_eq!(seek_target(-1.0, 3.0), Some(0.0));
        assert_eq!(seek_target(5.0, 0.0), None);
        assert_eq!(seek_target(f64::NAN, 3.0), None);
    }

    #[test]
    fn pictures_fit_the_page_centred() {
        let r = fit(640, 480, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (160, 0, 1120, 720));
        let r = fit(640, 480, THUMBNAIL_PAGE.0, THUMBNAIL_PAGE.1);
        assert_eq!((r.left, r.top, r.right, r.bottom), (20, 0, 140, 90));
        let r = fit(1920, 1080, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1280, 720));
        let r = fit(100, 400, 1280, 720);
        assert_eq!((r.left, r.right, r.top, r.bottom), (550, 730, 0, 720));
    }

    #[cfg(not(target_vendor = "win7"))]
    #[test]
    #[ignore = "需要 EASICAM_VIDEO_SAMPLE 指向可播放的 MP4"]
    fn local_mp4_poster() {
        let path = std::env::var_os("EASICAM_VIDEO_SAMPLE").unwrap();
        let _mf = MfThread::init().unwrap();
        for size in [THUMBNAIL_PAGE, PAGE] {
            let start = Instant::now();
            let (_, pixels) = probe_page(Path::new(&path), size).unwrap();
            eprintln!("{size:?} {:?}", start.elapsed());
            assert_eq!((pixels.width, pixels.height), size);
            let (_, fallback) = reader_poster(Path::new(&path), size).unwrap();
            assert_eq!((fallback.width, fallback.height), size);
            assert_eq!(fallback.data.len(), pixels.data.len());
        }
        let (tx, woken) = channel();
        let player = Player::open(path.into(), 0., move || {
            let _ = tx.send(());
        });
        player.play();
        wait(&player, &woken, |p| {
            p.status().position > 0.3 && p.take_frame().is_some()
        });
        assert_eq!(player.status().failed, None);
    }

    #[test]
    fn probe_reads_size_length_and_the_poster_at_two_seconds() {
        let _mf = MfThread::init().unwrap();
        let dir = temp_dir("probe");
        let path = dir.join("课堂.avi");
        fixture::write_avi(&path, 64, 48, 10, 40);
        let (info, poster) = probe(&path).unwrap();
        assert_eq!((info.width, info.height), (64, 48));
        assert!(
            (info.duration.as_secs_f64() - 4.0).abs() < 0.2,
            "{:?}",
            info.duration
        );
        assert_eq!((poster.width, poster.height), PAGE);
        // 4:3 in 16:9: black bars left and right, the third second's colour inside.
        assert!(near(pixel(&poster, 5, 360), (0, 0, 0)));
        assert!(
            near(pixel(&poster, 640, 360), fixture::color(20, 10)),
            "{:?}",
            pixel(&poster, 640, 360)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn thumbnail_probe_uses_a_bounded_page_and_regular_probe_stays_full_size() {
        let _mf = MfThread::init().unwrap();
        let dir = temp_dir("thumbnail-probe");
        let path = dir.join("课堂.avi");
        fixture::write_avi(&path, 64, 48, 10, 40);

        let (info, full) = probe(&path).unwrap();
        let (thumbnail_info, thumbnail) = probe_thumbnail(&path).unwrap();
        assert_eq!((full.width, full.height), PAGE);
        assert_eq!((thumbnail.width, thumbnail.height), THUMBNAIL_PAGE);
        assert_eq!(thumbnail_info, info);
        assert!(near(pixel(&thumbnail, 2, 45), (0, 0, 0)));
        assert!(near(pixel(&thumbnail, 80, 45), fixture::color(20, 10)));

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Wait for `done` to hold of the player, up to 10 s.
    fn wait(player: &Player, woken: &Receiver<()>, mut done: impl FnMut(&Player) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(player) {
            assert!(
                Instant::now() < deadline,
                "timed out: {:?}",
                player.status()
            );
            let _ = woken.recv_timeout(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_player_seeks_plays_to_the_end_and_waits_at_the_start() {
        let dir = temp_dir("player");
        let path = dir.join("短片.avi");
        fixture::write_avi(&path, 32, 24, 10, 15);
        let (tx, woken) = channel();
        let player = Player::open(path, 0.5, move || {
            let _ = tx.send(());
        });
        wait(&player, &woken, |p| p.status().duration > 1.4);
        // Paused, a seek shows the picture there.
        player.seek(1.2);
        let mut shown = None;
        wait(&player, &woken, |p| {
            if let Some(f) = p.take_frame() {
                shown = Some(pixel(&f, 640, 360));
            }
            shown.is_some_and(|px| near(px, fixture::color(12, 10)))
        });
        player.set_volume(0.0);
        player.play();
        wait(&player, &woken, |p| p.status().ends == 1);
        let status = player.status();
        assert_eq!(status.failed, None);
        // Back at the start, paused: it stays there.
        thread::sleep(Duration::from_millis(300));
        assert!(player.status().position < 0.2, "{:?}", player.status());
        drop(player);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn single_frame_steps_pause_and_reverse() {
        let dir = temp_dir("frame-step");
        let path = dir.join("逐帧.avi");
        fixture::write_avi(&path, 64, 48, 10, 40);
        let (tx, woken) = channel();
        let player = Player::open(path, 0., move || {
            let _ = tx.send(());
        });
        wait(&player, &woken, |p| p.status().ready);
        player.set_rate(1.5);
        player.seek(0.9);
        wait(&player, &woken, |p| {
            p.status().position >= 0.89 && p.take_frame().is_some()
        });
        for (forward, n) in [(true, 10), (false, 9)] {
            player.step(forward);
            wait(&player, &woken, |p| {
                assert!(p.take_warning().is_none());
                let position = p.status().position;
                if let Some(frame) = p.take_frame() {
                    let pixel = pixel(&frame, 640, 360);

                    return (position - n as f64 / 10.).abs() < 0.02
                        && near(pixel, fixture::color(n, 10));
                }
                false
            });
        }
        drop(player);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_player_of_a_broken_file_says_so() {
        let dir = temp_dir("broken-player");
        let path = dir.join("坏.mp4");
        std::fs::write(&path, b"not a video").unwrap();
        let (tx, woken) = channel();
        let player = Player::open(path, 0.5, move || {
            let _ = tx.send(());
        });
        wait(&player, &woken, |p| p.status().failed.is_some());
        player.play();
        drop(player);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_file_fails_to_probe() {
        let _mf = MfThread::init().unwrap();
        let dir = temp_dir("broken");
        let path = dir.join("坏.mp4");
        std::fs::write(&path, b"not a video at all").unwrap();
        assert!(probe(&path).is_err());
        assert!(probe(&dir.join("missing.mp4")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
