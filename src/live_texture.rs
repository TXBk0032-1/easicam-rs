//! The live camera picture as a D3D11 dynamic texture that Direct2D draws from.
//!
//! `ID2D1Bitmap1::CopyFromMemory` took 19 ms per 3264×2448 frame on the classroom
//! machine's Intel UHD, about half the window's time at 20 fps. A dynamic texture
//! written with `Map(WRITE_DISCARD)` costs one copy into memory the GPU reads, and
//! never waits for the GPU to finish drawing the previous frame: discarding gives
//! fresh memory while the old contents are still in use. Which is faster depends
//! on the GPU; [`benchmark`] (`easicam probe --upload`) times both.

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER, E_UNEXPECTED, HMODULE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows::core::{Interface, Result};

const BGRA: D2D1_PIXEL_FORMAT = D2D1_PIXEL_FORMAT {
    format: DXGI_FORMAT_B8G8R8A8_UNORM,
    alphaMode: D2D1_ALPHA_MODE_IGNORE,
};

pub struct LiveTexture {
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    pub bitmap: ID2D1Bitmap1,
    pub width: u32,
    pub height: u32,
}

impl LiveTexture {
    /// A `width`×`height` BGRA texture on `device`, drawable through `ctx`, which
    /// must be a Direct2D context on that same device.
    pub fn new(
        device: &ID3D11Device,
        ctx: &ID2D1DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
            };
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let surface: IDXGISurface = texture.cast()?;
            let bitmap = ctx.CreateBitmapFromDxgiSurface(
                &surface,
                Some(&D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: BGRA,
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                    ..Default::default()
                }),
            )?;
            Ok(Self {
                context: device.GetImmediateContext()?,
                texture,
                bitmap,
                width,
                height,
            })
        }
    }

    /// Replace the picture with `bgra`: top-down rows of `width * 4` bytes.
    pub fn upload(&self, bgra: &[u8]) -> Result<()> {
        let row = self.width as usize * 4;
        if bgra.len() < row * self.height as usize {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(
                &self.texture,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )?;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < row {
                self.context.Unmap(&self.texture, 0);
                return Err(E_UNEXPECTED.into());
            }
            let dst = mapped.pData as *mut u8;
            if pitch == row {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), dst, row * self.height as usize);
            } else {
                for (y, src) in bgra
                    .chunks_exact(row)
                    .take(self.height as usize)
                    .enumerate()
                {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(y * pitch), row);
                }
            }
            self.context.Unmap(&self.texture, 0);
        }
        Ok(())
    }
}

/// A way the window gets live frames onto the GPU.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Upload {
    /// `ID2D1Bitmap1::CopyFromMemory`: fastest on the discrete GPU tried.
    Copy,
    /// [`LiveTexture`]: meant for integrated GPUs, whose copies were slow.
    Texture,
}

/// 显卡的硬件标识，可跨重启复用。
pub(crate) type AdapterId = [u32; 4];

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedUpload {
    adapter: AdapterId,
    tested_at: u64,
    way: Upload,
}

impl CachedUpload {
    const MAX_AGE: Duration = Duration::from_hours(24 * 30);

    pub(crate) fn new(adapter: AdapterId, way: Upload, now: SystemTime) -> Self {
        Self {
            adapter,
            tested_at: now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            way,
        }
    }

    pub(crate) fn matches(&self, adapter: AdapterId, now: SystemTime) -> Option<Upload> {
        let age = now
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs()
            .checked_sub(self.tested_at)?;
        (self.adapter == adapter && age < Self::MAX_AGE.as_secs()).then_some(self.way)
    }
}

/// Times both ways on the first new frames and settles on the faster, unless
/// `EASICAM_UPLOAD=copy|texture` names one.
pub struct UploadChoice {
    copy: Vec<Duration>,
    texture: Vec<Duration>,
    chosen: Option<Upload>,
}

impl UploadChoice {
    /// Frames timed each way before choosing.
    pub const TRIALS: usize = 6;

    pub fn new(forced: Option<Upload>) -> Self {
        Self {
            copy: Vec::new(),
            texture: Vec::new(),
            chosen: forced,
        }
    }

    pub fn forced() -> Option<Upload> {
        match std::env::var("EASICAM_UPLOAD").as_deref() {
            Ok("copy") => Some(Upload::Copy),
            Ok("texture") => Some(Upload::Texture),
            _ => None,
        }
    }

    pub fn chosen(&self) -> Option<Upload> {
        self.chosen
    }

    /// The way to show the current frame; changes only when [`Self::record`] or
    /// [`Self::refuse`] is called.
    pub fn next(&self) -> Upload {
        self.chosen
            .unwrap_or(if self.texture.len() <= self.copy.len() {
                Upload::Texture
            } else {
                Upload::Copy
            })
    }

    /// A frame went up `way` in `took`. The report once the choice is made.
    pub fn record(&mut self, way: Upload, took: Duration) -> Option<String> {
        if self.chosen.is_some() {
            return None;
        }
        match way {
            Upload::Copy => self.copy.push(took),
            Upload::Texture => self.texture.push(took),
        }
        if self.copy.len() < Self::TRIALS || self.texture.len() < Self::TRIALS {
            return None;
        }
        let (copy, texture) = (median(&mut self.copy), median(&mut self.texture));
        let way = if texture <= copy {
            Upload::Texture
        } else {
            Upload::Copy
        };
        self.chosen = Some(way);
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        Some(format!(
            "live upload: texture {:.1} ms, copy {:.1} ms per frame; using {way:?}",
            ms(texture),
            ms(copy)
        ))
    }

    /// `way` cannot be used here.
    pub fn refuse(&mut self, way: Upload) {
        self.chosen = Some(match way {
            Upload::Copy => Upload::Texture,
            Upload::Texture => Upload::Copy,
        });
    }
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort_unstable();
    v[v.len() / 2]
}

/// A D3D11 device with a Direct2D context on it.
fn device(driver: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID2D1DeviceContext)> {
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
        let device = device.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let dxgi: IDXGIDevice = device.cast()?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let ctx = factory
            .CreateDevice(&dxgi)?
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        Ok((device, ctx))
    }
}

fn bitmap(
    ctx: &ID2D1DeviceContext,
    w: u32,
    h: u32,
    options: D2D1_BITMAP_OPTIONS,
) -> Result<ID2D1Bitmap1> {
    unsafe {
        ctx.CreateBitmap(
            D2D_SIZE_U {
                width: w,
                height: h,
            },
            None,
            0,
            &D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: BGRA,
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: options,
                ..Default::default()
            },
        )
    }
}

/// A frame whose every pixel tells where it is.
fn pattern(w: u32, h: u32, seed: u8) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let (x, y) = ((i % w) as u8, (i / w) as u8);
            [x.wrapping_mul(3) ^ seed, y.wrapping_mul(5), seed, 255]
        })
        .collect()
}

/// Time both ways of getting `width`×`height` frames onto this machine's GPU, each
/// also drawn scaled onto a 3840×2160 target as the window does: one line per way.
pub fn benchmark(width: u32, height: u32, runs: u32) -> Result<Vec<String>> {
    let (device, ctx) = device(D3D_DRIVER_TYPE_HARDWARE)?;
    let frames = [pattern(width, height, 1), pattern(width, height, 2)];
    let live = LiveTexture::new(&device, &ctx, width, height)?;
    let copied = bitmap(&ctx, width, height, D2D1_BITMAP_OPTIONS_NONE)?;
    let target = bitmap(&ctx, 3840, 2160, D2D1_BITMAP_OPTIONS_TARGET)?;
    let mut lines = Vec::new();
    for (name, texture) in [("CopyFromMemory", false), ("dynamic texture", true)] {
        let started = Instant::now();
        let mut upload = Duration::ZERO;
        for i in 0..runs as usize {
            let frame = &frames[i % 2];
            let t = Instant::now();
            unsafe {
                if texture {
                    live.upload(frame)?;
                } else {
                    copied.CopyFromMemory(None, frame.as_ptr() as *const _, width * 4)?;
                }
                upload += t.elapsed();
                ctx.SetTarget(&target);
                ctx.BeginDraw();
                ctx.DrawBitmap(
                    if texture { &live.bitmap } else { &copied },
                    Some(&D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: 3840.0,
                        bottom: 2160.0,
                    }),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
                ctx.EndDraw(None, None)?;
            }
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0 / runs as f64;
        lines.push(format!(
            "{name} {width}x{height}: upload {:.1} ms, upload and draw {:.1} ms per frame",
            ms(upload),
            ms(started.elapsed())
        ));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    #[test]
    fn cached_upload_requires_same_adapter_and_recent_measurement() {
        let tested = UNIX_EPOCH + Duration::from_hours(24 * 60);
        let adapter = [0x10de, 2, 3, 4];
        let cache = CachedUpload::new(adapter, Upload::Copy, tested);
        let cache: CachedUpload =
            serde_json::from_slice(&serde_json::to_vec(&cache).unwrap()).unwrap();
        assert_eq!(cache.matches(adapter, tested), Some(Upload::Copy));
        assert_eq!(cache.matches([0x8086, 2, 3, 4], tested), None);
        assert_eq!(cache.matches(adapter, tested + CachedUpload::MAX_AGE), None);
        assert_eq!(
            cache.matches(adapter, tested - Duration::from_secs(1)),
            None
        );
    }

    /// Draw `live` 1:1 onto a target and read the target back.
    fn drawn(ctx: &ID2D1DeviceContext, live: &LiveTexture) -> Vec<u8> {
        let (w, h) = (live.width, live.height);
        unsafe {
            let target = bitmap(ctx, w, h, D2D1_BITMAP_OPTIONS_TARGET).unwrap();
            ctx.SetTarget(&target);
            ctx.BeginDraw();
            ctx.DrawBitmap(
                &live.bitmap,
                None,
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );
            ctx.EndDraw(None, None).unwrap();
            let read = bitmap(
                ctx,
                w,
                h,
                D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            )
            .unwrap();
            read.CopyFromBitmap(None, &target, None).unwrap();
            let map = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut out = Vec::new();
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

    #[test]
    fn choice_alternates_then_keeps_the_faster_way() {
        let ms = Duration::from_millis;
        let mut c = UploadChoice::new(None);
        let mut seen = Vec::new();
        let mut report = None;
        while report.is_none() {
            let way = c.next();
            seen.push(way);
            let took = if way == Upload::Texture {
                ms(5)
            } else {
                ms(19)
            };
            report = c.record(way, took);
        }
        assert_eq!(seen.len(), 2 * UploadChoice::TRIALS);
        assert_eq!(seen[..2], [Upload::Texture, Upload::Copy]);
        assert_eq!(
            report.unwrap(),
            "live upload: texture 5.0 ms, copy 19.0 ms per frame; using Texture"
        );
        for _ in 0..3 {
            assert_eq!(c.next(), Upload::Texture);
            assert_eq!(c.record(Upload::Texture, ms(50)), None);
        }

        // Medians, so one slow first frame does not decide.
        let mut c = UploadChoice::new(None);
        let mut report = None;
        for i in 0.. {
            let way = c.next();
            let took = match (way, i) {
                (Upload::Texture, 0) => ms(90),
                (Upload::Texture, _) => ms(6),
                (Upload::Copy, _) => ms(3),
            };
            report = c.record(way, took);
            if report.is_some() {
                break;
            }
        }
        assert!(report.unwrap().ends_with("using Copy"));
        assert_eq!(c.next(), Upload::Copy);
    }

    #[test]
    fn a_named_or_refused_way_is_kept() {
        let mut c = UploadChoice::new(Some(Upload::Copy));
        assert_eq!(c.next(), Upload::Copy);
        assert_eq!(c.record(Upload::Copy, Duration::from_millis(9)), None);
        assert_eq!(c.next(), Upload::Copy);
        let mut c = UploadChoice::new(None);
        c.refuse(Upload::Texture);
        assert_eq!(c.next(), Upload::Copy);
    }

    #[test]
    fn draws_each_uploaded_frame_top_down() {
        let (device, ctx) = device(D3D_DRIVER_TYPE_WARP).unwrap();
        // An odd width, so the texture's rows are likely padded.
        let (w, h) = (37, 21);
        let live = LiveTexture::new(&device, &ctx, w, h).unwrap();
        for seed in [0, 99] {
            let frame = pattern(w, h, seed);
            live.upload(&frame).unwrap();
            assert_eq!(drawn(&ctx, &live), frame, "seed {seed}");
        }
        assert!(live.upload(&pattern(w, h - 1, 0)).is_err());
    }

    /// cargo test --release --lib live_texture -- --ignored --nocapture
    #[test]
    #[ignore = "times the GPU of this machine"]
    fn upload_speed() {
        for line in benchmark(3264, 2448, 40).unwrap() {
            println!("{line}");
        }
    }
}
