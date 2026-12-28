//! Windows 7 的视频取帧，调用线程负责初始化 COM 和 Media Foundation。

use super::win7_reader::{read_sample, select_output, set_position};
use super::{Info, WAIT, failed, fit};
use crate::frame_layout::PixelRows;
use crate::mf::buffer::LockedFrame;
use crate::storage::Pixels;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::PCWSTR;

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const TICKS_PER_SECOND: u64 = 10_000_000;

pub(super) struct VideoReader {
    reader: IMFSourceReader,
    layout: FrameLayout,
    page: (u32, u32),
    duration: Duration,
    seek_target: Option<i64>,
    eof: bool,
}

impl VideoReader {
    pub(super) fn open(path: &Path, page: (u32, u32)) -> io::Result<Self> {
        let url: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let reader = unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).map_err(failed)?;
            let attributes = attributes.ok_or_else(|| failed("无法创建视频读取属性"))?;
            // Win7 的基础视频处理可把解码器的 YUV 输出转换为 RGB32。
            attributes
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(failed)?;
            let reader =
                MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), &attributes).map_err(failed)?;
            let output = select_output(&reader, STREAM, &MFMediaType_Video, &MFVideoFormat_RGB32)?;
            if let Err(err) = reader.SetCurrentMediaType(STREAM, None, &output) {
                // 旧版视频处理器不一定会转换 RGB24 AVI，可直接读取其原始像素。
                let native = reader.GetNativeMediaType(STREAM, 0).map_err(failed)?;
                if native.GetGUID(&MF_MT_SUBTYPE).map_err(failed)? != MFVideoFormat_RGB24 {
                    return Err(failed(err));
                }
                reader
                    .SetCurrentMediaType(STREAM, None, &native)
                    .map_err(failed)?;
            }
            reader
        };
        let layout = FrameLayout::read(&reader, page)?;
        let duration = unsafe {
            reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
        }
        .ok()
        .and_then(|value| u64::try_from(&value).ok())
        .filter(|&ticks| ticks <= i64::MAX as u64)
        .map_or(Duration::ZERO, |ticks| {
            Duration::new(
                ticks / TICKS_PER_SECOND,
                ((ticks % TICKS_PER_SECOND) * 100) as u32,
            )
        });
        Ok(Self {
            reader,
            layout,
            page,
            duration,
            seek_target: None,
            eof: false,
        })
    }

    pub(super) fn info(&self) -> Info {
        Info {
            width: self.layout.width as u32,
            height: self.layout.height as u32,
            duration: self.duration,
        }
    }

    pub(super) fn seek(&mut self, ticks: i64) -> io::Result<()> {
        let ticks = ticks.max(0);
        // 容器的精确末尾可能直接返回流结束。让解码器至少有机会读到最后一帧。
        let duration_ticks = (self.duration.as_nanos() / 100) as i64;
        let start = if duration_ticks > 0 {
            ticks.min(duration_ticks - 1)
        } else {
            ticks
        };
        set_position(&self.reader, start)?;
        self.seek_target = Some(ticks);
        self.eof = false;
        Ok(())
    }

    // 可变帧率视频按实际样本时间戳逐帧定位，不能直接加减固定帧间隔。
    pub(super) fn adjacent_pts(&mut self, current: i64, forward: bool) -> io::Result<i64> {
        let deadline = Instant::now() + WAIT;
        let mut distance = if forward { 0 } else { 10_000_000 };
        loop {
            let start = current.saturating_sub(distance).max(0);
            self.seek(start)?;
            let mut previous = None;
            while Instant::now() < deadline {
                let (flags, pts, sample) = read_sample(&self.reader, STREAM, "读取逐帧时间失败")?;
                if sample.is_some() {
                    if forward && pts > current {
                        return Ok(pts);
                    }
                    if !forward && pts >= current {
                        break;
                    }
                    previous = Some(pts);
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                return Err(failed("读取逐帧时间超时"));
            }
            if forward || previous.is_some() || start == 0 {
                return Ok(previous.unwrap_or(current));
            }
            distance = distance.saturating_mul(2);
        }
    }

    pub(super) fn next_frame(&mut self) -> io::Result<Option<(i64, Pixels)>> {
        let deadline = Instant::now() + WAIT;
        let mut before_target = None;
        while !self.eof {
            if Instant::now() >= deadline {
                return Err(failed("读取画面超时"));
            }
            let (flags, pts, sample) = read_sample(&self.reader, STREAM, "读取视频流失败")?;
            self.eof = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            if flags
                & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
                    | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0) as u32
                != 0
            {
                self.layout = FrameLayout::read(&self.reader, self.page)?;
            }
            let Some(sample) = sample else {
                continue;
            };
            // 定位通常落在前一个关键帧。只转换目标处的画面，片尾则用最后一帧。
            if self.seek_target.is_some_and(|target| pts < target) {
                before_target = Some((pts, sample, self.layout));
                continue;
            }
            self.seek_target = None;
            return self.layout.frame(&sample).map(|pixels| Some((pts, pixels)));
        }
        self.seek_target = None;
        before_target
            .map(|(pts, sample, layout)| layout.frame(&sample).map(|pixels| (pts, pixels)))
            .transpose()
    }
}

#[derive(Clone, Copy)]
struct FrameLayout {
    width: usize,
    height: usize,
    bytes_per_pixel: usize,
    stride: i32,
    dest: RECT,
    page: (u32, u32),
}

impl FrameLayout {
    fn read(reader: &IMFSourceReader, page: (u32, u32)) -> io::Result<Self> {
        let (width, height, bytes_per_pixel, stride, par) = unsafe {
            let media = reader.GetCurrentMediaType(STREAM).map_err(failed)?;
            let subtype = media.GetGUID(&MF_MT_SUBTYPE).map_err(failed)?;
            let bytes_per_pixel = if subtype == MFVideoFormat_RGB32 {
                4
            } else if subtype == MFVideoFormat_RGB24 {
                3
            } else {
                return Err(failed("视频解码器未输出 RGB 画面"));
            };
            let size = media.GetUINT64(&MF_MT_FRAME_SIZE).map_err(failed)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if width == 0 || height == 0 || width > (i32::MAX as u32 / bytes_per_pixel) {
                return Err(failed("视频画面尺寸无效"));
            }
            let stride = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|value| value as i32)
                .or_else(|_| MFGetStrideForBitmapInfoHeader(subtype.data1, width))
                .map_err(failed)?;
            let par = media
                .GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)
                .or_else(|_| {
                    reader
                        .GetNativeMediaType(STREAM, MF_SOURCE_READER_CURRENT_TYPE_INDEX.0 as u32)?
                        .GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO)
                })
                .unwrap_or_default();
            (width, height, bytes_per_pixel, stride, par)
        };
        let (par_width, par_height) = ((par >> 32) as u32, par as u32);
        let (mut display_width, mut display_height) = (width as u64, height as u64);
        if par_width != 0 && par_height != 0 {
            display_width *= par_width as u64;
            display_height *= par_height as u64;
        }
        let divisor = display_width.max(display_height).div_ceil(u32::MAX as u64);
        let dest = fit(
            (display_width / divisor).max(1) as u32,
            (display_height / divisor).max(1) as u32,
            page.0,
            page.1,
        );
        Ok(Self {
            width: width as usize,
            height: height as usize,
            bytes_per_pixel: bytes_per_pixel as usize,
            stride,
            dest,
            page,
        })
    }

    fn frame(self, sample: &IMFSample) -> io::Result<Pixels> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(failed)?;
        let locked = LockedFrame::flat(buffer, self.stride, self.height).map_err(failed)?;
        // 每种协商成功的 RGB 格式都有确定的有效行宽，位图行尾填充不参与缩放。
        let rows = unsafe { locked.rows(self.width * self.bytes_per_pixel, self.height) }
            .ok_or_else(|| failed("视频画面缓冲区不完整"))?;
        self.render(&rows)
    }

    fn render(self, src: &PixelRows<'_>) -> io::Result<Pixels> {
        if src.height() != self.height || src.row_bytes() != self.width * self.bytes_per_pixel {
            return Err(failed("视频画面缓冲区不完整"));
        }
        let (page_width, page_height) = (self.page.0 as usize, self.page.1 as usize);
        let (left, top) = (self.dest.left as usize, self.dest.top as usize);
        let (width, height) = (
            self.dest.right as usize - left,
            self.dest.bottom as usize - top,
        );
        let mut data = vec![0; page_width * page_height * 4];
        let out = data.as_chunks_mut::<4>().0;
        for pixel in &mut *out {
            pixel[3] = 255;
        }
        let source_columns: Vec<usize> = (0..width)
            .map(|x| {
                let source_x = (x as u64 * self.width as u64 / width as u64) as usize;
                source_x * self.bytes_per_pixel
            })
            .collect();
        for y in 0..height {
            let source_y = (y as u64 * self.height as u64 / height as u64) as usize;
            let src_row = src.row(source_y);
            let dest_row = (top + y) * page_width + left;
            for (pixel, &column) in out[dest_row..dest_row + width]
                .iter_mut()
                .zip(&source_columns)
            {
                pixel[..3].copy_from_slice(&src_row[column..column + 3]);
            }
        }
        Ok(Pixels {
            data,
            width: self.page.0,
            height: self.page.1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::PAGE;

    #[test]
    fn rgb24_lock_rejects_a_short_last_row_even_if_capacity_is_sufficient() {
        let _mf = crate::mf::MfThread::init().unwrap();
        let layout = FrameLayout {
            width: 1,
            height: 2,
            bytes_per_pixel: 3,
            stride: -4,
            dest: fit(1, 2, 1, 2),
            page: (1, 2),
        };
        // 容量为八字节，末行只要求三个颜色字节。第七个字节缺失时必须拒绝。
        unsafe {
            let sample = MFCreateSample().unwrap();
            let buffer = MFCreateMemoryBuffer(8).unwrap();
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).unwrap();
            data.write_bytes(23, 8);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(6).unwrap();
            sample.AddBuffer(&buffer).unwrap();
            assert!(layout.frame(&sample).is_err());
            buffer.SetCurrentLength(7).unwrap();
            assert_eq!(
                layout.frame(&sample).unwrap().data,
                [23, 23, 23, 255, 23, 23, 23, 255]
            );
        }
    }

    #[test]
    fn bottom_up_rgb24_keeps_row_order_and_opaque_bars() {
        let layout = FrameLayout {
            width: 1,
            height: 2,
            bytes_per_pixel: 3,
            stride: -4,
            dest: fit(1, 2, PAGE.0, PAGE.1),
            page: PAGE,
        };
        let source = [10, 20, 30, 0, 40, 50, 60];
        let rows = PixelRows::from_slice(&source, 4, -4, 3, 2).unwrap();
        let frame = layout.render(&rows).unwrap();
        let row = PAGE.0 as usize;
        let pixels = frame.data.as_chunks::<4>().0;
        assert_eq!(pixels[0], [0, 0, 0, 255]);
        assert_eq!(pixels[row / 2], [40, 50, 60, 255]);
        assert_eq!(
            pixels[(PAGE.1 as usize - 1) * row + row / 2],
            [10, 20, 30, 255]
        );
        assert!(PixelRows::from_slice(&source[..6], 4, -4, 3, 2).is_none());
    }

    #[test]
    fn thumbnail_page_scales_the_picture_and_keeps_the_aspect_bars() {
        let layout = FrameLayout {
            width: 4,
            height: 3,
            bytes_per_pixel: 4,
            stride: 16,
            dest: fit(
                4,
                3,
                super::super::THUMBNAIL_PAGE.0,
                super::super::THUMBNAIL_PAGE.1,
            ),
            page: super::super::THUMBNAIL_PAGE,
        };
        let mut source = Vec::new();
        for y in 0..3u8 {
            for x in 0..4u8 {
                source.extend_from_slice(&[10 + x, 20 + y, 30, 255]);
            }
        }

        let rows = PixelRows::from_slice(&source, 0, 16, 16, 3).unwrap();
        let frame = layout.render(&rows).unwrap();
        assert_eq!((frame.width, frame.height), super::super::THUMBNAIL_PAGE);
        let pixel = |x: usize, y: usize| {
            let at = (y * frame.width as usize + x) * 4;
            &frame.data[at..at + 4]
        };
        assert_eq!(pixel(0, 45), [0, 0, 0, 255]);
        assert_eq!(pixel(20, 45), [10, 21, 30, 255]);
        assert_eq!(pixel(80, 45), [12, 21, 30, 255]);
        assert_eq!(pixel(139, 45), [13, 21, 30, 255]);
        assert_eq!(pixel(159, 45), [0, 0, 0, 255]);
    }
}
