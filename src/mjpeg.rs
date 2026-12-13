//! MJPEG frames from the camera decoded to top-down BGRA by WIC.
//!
//! Media Foundation's own MJPEG decoder took 1.9 s per 3264×2448 frame on the
//! classroom machine (i5-12450H), where the device itself sends 20 fps; WIC takes
//! about 20 ms there and writes BGRA directly. The original does not use that
//! decoder either: it decodes in its own DirectShow graph (LAV). WIC also takes the
//! frames without Huffman tables that UVC cameras may send.

use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Result;

/// WIC's JPEG decoder. One per thread that uses it.
pub struct Wic {
    factory: IWICImagingFactory,
}

impl Wic {
    /// On a thread where COM is initialized.
    pub fn new() -> Result<Self> {
        let factory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        Ok(Self { factory })
    }

    /// 将 JPEG 解码为自顶向下的 BGRA。尺寸不符、超出 WIC 上限或输出过小时
    /// 返回 Ok(false)，不写入输出缓冲区。
    pub fn decode(&self, jpeg: &[u8], width: u32, height: u32, out: &mut [u8]) -> Result<bool> {
        // windows-rs 在两个接口内部都会将切片长度转换为 UINT 并解包。
        if jpeg.is_empty() || u32::try_from(jpeg.len()).is_err() {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        let Some((pitch, len)) = crate::frame_layout::packed_layout(width, height) else {
            return Ok(false);
        };
        if u32::try_from(len).is_err() || len > out.len() {
            return Ok(false);
        }
        unsafe {
            let stream = self.factory.CreateStream()?;
            stream.InitializeFromMemory(jpeg)?;
            let decoder = self.factory.CreateDecoderFromStream(
                &stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let (mut w, mut h) = (0, 0);
            frame.GetSize(&mut w, &mut h)?;
            if (w, h) != (width, height) {
                return Ok(false);
            }
            let converter = self.factory.CreateFormatConverter()?;
            converter.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            converter.CopyPixels(std::ptr::null(), pitch, &mut out[..len])?;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn com() {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    /// A small JPEG made by the `image` crate, with its tables.
    fn sample(width: u32, height: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            if x < width / 2 {
                image::Rgb([200, 30, 40])
            } else if y < height / 2 {
                image::Rgb([20, 180, 60])
            } else {
                image::Rgb([30, 40, 220])
            }
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&img)
            .unwrap();
        out
    }

    /// The same frame without its Huffman tables, as many UVC cameras send it.
    fn without_huffman_tables(jpeg: &[u8]) -> Vec<u8> {
        let mut out = jpeg[..2].to_vec();
        let mut i = 2;
        while i + 4 <= jpeg.len() && jpeg[i] == 0xFF {
            let marker = jpeg[i + 1];
            let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
            if marker == 0xDA {
                break;
            }
            if marker != 0xC4 {
                out.extend_from_slice(&jpeg[i..i + 2 + len]);
            }
            i += 2 + len;
        }
        out.extend_from_slice(&jpeg[i..]);
        assert!(!out.windows(2).any(|m| m == [0xFF, 0xC4]));
        out
    }

    /// Left half red, top right green, bottom right blue, in BGRA and top-down.
    fn assert_quadrants(px: &[u8], width: usize, height: usize) {
        let at = |x: usize, y: usize| {
            let i = (y * width + x) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 3]| {
            a[3] == 255 && a[..3].iter().zip(b).all(|(&p, q)| p.abs_diff(q) <= 12)
        };
        assert!(near(at(width / 4, height / 2), [40, 30, 200]));
        assert!(near(at(width * 3 / 4, height / 4), [60, 180, 20]));
        assert!(near(at(width * 3 / 4, height * 3 / 4), [220, 40, 30]));
    }

    #[test]
    fn decodes_to_bgra_top_down() {
        com();
        let wic = Wic::new().unwrap();
        let mut out = vec![0; 64 * 48 * 4];
        assert!(wic.decode(&sample(64, 48), 64, 48, &mut out).unwrap());
        assert_quadrants(&out, 64, 48);
    }

    #[test]
    fn decodes_frames_without_huffman_tables() {
        com();
        let wic = Wic::new().unwrap();
        let mut out = vec![0; 64 * 48 * 4];
        let bare = without_huffman_tables(&sample(64, 48));
        assert!(wic.decode(&bare, 64, 48, &mut out).unwrap());
        assert_quadrants(&out, 64, 48);
    }

    #[test]
    fn other_sizes_leave_the_buffer_alone_and_garbage_fails() {
        com();
        let wic = Wic::new().unwrap();
        let mut out = vec![7; 64 * 48 * 4];
        for (w, h) in [(0, 1), (u32::MAX, u32::MAX), (65536, 16384)] {
            // 即使输入无效也应先拒绝无法表示的布局，无需调用系统解码器。
            assert!(!wic.decode(&[1], w, h, &mut out).unwrap());
        }
        assert!(!wic.decode(&sample(32, 48), 64, 48, &mut out).unwrap());
        assert!(
            !wic.decode(&sample(64, 48), 64, 48, &mut out[..100])
                .unwrap()
        );
        assert!(out.iter().all(|&b| b == 7));
        assert!(
            wic.decode(&[0xFF, 0xD8, 0, 1, 2], 64, 48, &mut out)
                .is_err()
        );
        assert!(wic.decode(&[], 64, 48, &mut out).is_err());
        // A cut-off frame may decode as far as it goes, but never panics.
        let jpeg = sample(64, 48);
        let _ = wic.decode(&jpeg[..jpeg.len() / 3], 64, 48, &mut out);
    }

    /// EASICAM_JPEG_FIXTURE=<path> cargo test --release --lib mjpeg -- --ignored --nocapture
    #[test]
    #[ignore = "requires EASICAM_JPEG_FIXTURE pointing to a JPEG"]
    fn decode_speed() {
        com();
        let path = std::env::var("EASICAM_JPEG_FIXTURE").expect("JPEG fixture path");
        let jpeg = std::fs::read(path).unwrap();
        let (w, h) = image::load_from_memory(&jpeg)
            .map(|i| (i.width(), i.height()))
            .unwrap();
        let mut out = vec![0; w as usize * h as usize * 4];
        let wic = Wic::new().unwrap();
        let runs = 20;
        let t = std::time::Instant::now();
        for _ in 0..runs {
            assert!(wic.decode(&jpeg, w, h, &mut out).unwrap());
        }
        println!("{w}x{h}: WIC {:?} per frame", t.elapsed() / runs);
    }
}
