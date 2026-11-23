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
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BSTR, HRESULT, Interface, implement};

pub use crate::storage::{VIDEO_EXTENSIONS as EXTENSIONS, is_video_path as is_video};

/// 4419's `AudioFilter`: listed under 全部 but never imported.
pub const AUDIO_EXTENSIONS: [&str; 5] = ["mp3", "wav", "wma", "ogg", "aac"];
/// The `Video` element: every video page has this size.
pub const PAGE: (u32, u32) = (1280, 720);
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
struct Notify {
    events: Mutex<Sender<u32>>,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, _param2: u32) -> windows::core::Result<()> {
        if let Ok(events) = self.events.lock() {
            let _ = events.send(event);
        }
        Ok(())
    }
}

/// One opened video, in frame-server mode.
struct Engine {
    engine: IMFMediaEngine,
    events: Receiver<u32>,
    target: IWICBitmap,
    width: u32,
    height: u32,
    duration: f64,
}

fn failed(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

impl Engine {
    /// Open `path` and wait for its size and length. The caller's thread has
    /// COM and Media Foundation started.
    fn open(path: &Path) -> io::Result<Self> {
        let (tx, events) = channel();
        let notify: IMFMediaEngineNotify = Notify {
            events: Mutex::new(tx),
        }
        .into();
        let engine = unsafe {
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(failed)?;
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
        let duration = unsafe { engine.GetDuration() };
        let duration = if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            0.0
        };
        let target = unsafe {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(failed)
                    .map_err(shut)?;
            wic.CreateBitmap(
                PAGE.0,
                PAGE.1,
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
        let (pw, ph) = PAGE;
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
            let stride = lock.GetStride().map_err(failed)? as usize;
            let mut size = 0u32;
            let mut data = std::ptr::null_mut();
            lock.GetDataPointer(&mut size, &mut data).map_err(failed)?;
            let row = pw as usize * 4;
            if data.is_null() || stride < row || (size as usize) < stride * (ph as usize - 1) + row
            {
                return Err(failed("画面缓冲区不完整"));
            }
            let src = std::slice::from_raw_parts(data, size as usize);
            let mut out = Vec::with_capacity(row * ph as usize);
            for y in 0..ph as usize {
                out.extend_from_slice(&src[y * stride..y * stride + row]);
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

    /// Seek to `seconds` and wait for the picture there.
    fn frame_at(&self, seconds: f64) -> io::Result<Pixels> {
        unsafe { self.engine.SetCurrentTime(seconds).map_err(failed)? };
        let deadline = Instant::now() + WAIT;
        let mut seeked = false;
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
            if seeked && shown.is_some() {
                return self.frame();
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err(failed("读取画面超时"))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Breaks the engine's hold on its callback.
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}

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
    let engine = Engine::open(path)?;
    let poster = engine.frame_at(poster_time(engine.duration))?;
    Ok((engine.info(), poster))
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
    fn pictures_fit_the_page_centred() {
        let r = fit(640, 480, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (160, 0, 1120, 720));
        let r = fit(1920, 1080, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1280, 720));
        let r = fit(100, 400, 1280, 720);
        assert_eq!((r.left, r.right, r.top, r.bottom), (550, 730, 0, 720));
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
