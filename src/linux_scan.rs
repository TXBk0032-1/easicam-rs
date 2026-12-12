//! Linux 展台的文档扫描子进程。GTK 同时只通过私有管道提交一个请求。
//! 命令和回复各占一行 JSON，有图像时随后传输 RGB 像素。

use easicam::camera::RESERVED_RESOLUTIONS;
use easicam::doc_scan::desk::{Corners, DeskMap, Reference};
use easicam::doc_scan::flow::{Flow, Status, Step};
use easicam::doc_scan::{self, Kind, Pixels, Quad};
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::time::Instant;

const MAX_COMMAND: u64 = 512;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Color,
    Text,
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    Start {
        mode: Mode,
        width: u32,
        height: u32,
    },
    Poll {
        fresh: bool,
    },
    Frame {
        stride: usize,
        channels: usize,
    },
    Enhance,
    Saved {
        ok: bool,
    },
    Desk {
        width: u32,
        height: u32,
        stride: usize,
        channels: usize,
        reference: Option<u64>,
        corners: Option<Corners>,
    },
    Stop,
}

#[derive(Serialize)]
struct Reply {
    status: &'static str,
    outline: Option<[(f32, f32); 4]>,
    countdown: Option<u8>,
    bytes: usize,
    size: Option<(u32, u32)>,
    needs_frame: bool,
    needs_enhance: bool,
}

struct Scan {
    width: u32,
    height: u32,
    flow: Flow,
    needs_frame: bool,
    pending: Option<(Pixels, Quad)>,
}

impl Scan {
    fn new(mode: Mode, width: u32, height: u32) -> io::Result<Self> {
        // 按展台支持的最大分辨率限制内存，兼容竖屏和同等大小的其他格式。
        let fits = RESERVED_RESOLUTIONS.iter().any(|&(w, h)| {
            width.max(height) <= w.max(h)
                && u64::from(width) * u64::from(height) <= u64::from(w) * u64::from(h)
        });
        if width == 0 || height == 0 || !fits {
            return Err(invalid("unsupported scan frame size"));
        }
        let kind = match mode {
            Mode::Color => Kind::Color,
            Mode::Text => Kind::Text,
        };
        Ok(Self {
            width,
            height,
            flow: Flow::new(kind, (width as f32, height as f32), Instant::now()),
            needs_frame: false,
            pending: None,
        })
    }

    fn receive_frame(
        &mut self,
        reader: &mut impl Read,
        stride: usize,
        channels: usize,
    ) -> io::Result<()> {
        if !std::mem::take(&mut self.needs_frame) {
            return Err(invalid("unexpected scan frame"));
        }
        let picture = read_rgb(reader, self.width, self.height, stride, channels)?;
        if let Some(Step::Enhance(quad)) = self
            .flow
            .detected(doc_scan::detect(&picture), Instant::now())
        {
            self.pending = Some((picture, quad));
        }
        Ok(())
    }

    fn enhance(&mut self) -> io::Result<Option<Pixels>> {
        let (picture, quad) = self
            .pending
            .take()
            .ok_or_else(|| invalid("no frame awaiting enhancement"))?;
        let Some(flat) = doc_scan::rectify(&picture, &quad) else {
            self.flow.enhanced(false, Instant::now());
            return Ok(None);
        };
        drop(picture);
        let cleaned = doc_scan::enhance(&flat, self.flow.kind());
        drop(flat);
        Ok(self.flow.enhanced(true, Instant::now()).then_some(cleaned))
    }

    fn reply(&self, size: Option<(u32, u32)>, bytes: usize) -> Reply {
        let status = self.flow.status();
        Reply {
            status: match status {
                Status::PrepareSearch => "prepare",
                Status::Search => "search",
                Status::Enhance => "enhance",
                Status::Saving => "saving",
                Status::FinishEnhance => "finished",
                Status::SaveError => "save_error",
                Status::FirstError => "first_error",
                Status::SecondError => "second_error",
                Status::Rescan => "rescan",
            },
            outline: match status {
                Status::PrepareSearch => Some(Quad::inset(self.width as f32, self.height as f32).0),
                Status::Search | Status::Enhance => Some(self.flow.points().0),
                _ => None,
            },
            countdown: self.flow.countdown(Instant::now()),
            bytes,
            size,
            needs_frame: self.needs_frame,
            needs_enhance: self.pending.is_some(),
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_rgb(
    reader: &mut impl Read,
    width: u32,
    height: u32,
    stride: usize,
    channels: usize,
) -> io::Result<Pixels> {
    if !matches!(channels, 3 | 4) {
        return Err(invalid("unsupported scan frame channels"));
    }
    let row_bytes = width as usize * channels;
    if !(row_bytes..=row_bytes + 4096).contains(&stride) {
        return Err(invalid("unsupported scan frame layout"));
    }
    let mut row = vec![0; stride];
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        // GdkPixbuf 最后一行的末尾可以没有填充字节。
        let len = if y == height - 1 { row_bytes } else { stride };
        reader.read_exact(&mut row[..len])?;
        for pixel in row[..row_bytes].chunks_exact(channels) {
            data.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
    }
    Ok(Pixels {
        width,
        height,
        data,
    })
}

fn rgb_bytes(data: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(data.len() / 4 * 3);
    for pixel in data.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    rgb
}

fn serve(mut reader: impl BufRead, mut writer: impl Write) -> io::Result<()> {
    let mut scan = None;
    let mut measuring: Option<((u64, u32, u32), Reference)> = None;
    let mut desk: Option<((u32, u32, Corners), DeskMap)> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(MAX_COMMAND)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            return Err(invalid("incomplete scan command"));
        }
        let command = serde_json::from_slice(&line)?;
        let mut size = None;
        let mut rgb = Vec::new();
        match command {
            Command::Desk {
                width,
                height,
                stride,
                channels,
                reference,
                corners,
            } => {
                if !(16..=8192).contains(&width)
                    || !(16..=8192).contains(&height)
                    || u64::from(width) * u64::from(height) > 1 << 24
                {
                    return Err(invalid("unsupported desk size"));
                }
                let mut frame = read_rgb(&mut reader, width, height, stride, channels)?;
                let mut detected = None;
                let mut message = None;
                if let Some(ticket) = reference {
                    let key = (ticket, width, height);
                    if measuring.as_ref().is_none_or(|(last, _)| *last != key) {
                        measuring = Some((key, Reference::default()));
                    }
                    match measuring.as_mut().unwrap().1.observe(&frame) {
                        Ok(points) => detected = points,
                        Err(e) => message = Some(e),
                    }
                }
                if let Some(q) = corners {
                    let key = (width, height, q);
                    if desk.as_ref().is_none_or(|(last, _)| *last != key) {
                        desk = DeskMap::build(width, height, q).map(|map| (key, map));
                    }
                    if let Some((_, map)) = desk.as_mut() {
                        map.apply(&mut frame.data);
                        rgb = rgb_bytes(&frame.data);
                    } else {
                        message = Some("无法建立校正表，使用原画");
                    }
                }
                serde_json::to_writer(
                    &mut writer,
                    &serde_json::json!({"bytes":rgb.len(),"corners":detected,"error":message}),
                )?;
                writer.write_all(b"\n")?;
                writer.write_all(&rgb)?;
                writer.flush()?;
                continue;
            }
            Command::Start {
                mode,
                width,
                height,
            } => scan = Some(Scan::new(mode, width, height)?),
            Command::Stop => {
                desk = None;
                measuring = None;
                scan = None;
            }
            _ => {
                let state = scan
                    .as_mut()
                    .ok_or_else(|| invalid("scan has not started"))?;
                match command {
                    Command::Poll { fresh } => {
                        let now = Instant::now();
                        state.flow.advance(now);
                        if fresh && state.flow.poll(now) == Some(Step::Detect) {
                            state.needs_frame = true;
                        }
                    }
                    Command::Frame { stride, channels } => {
                        state.receive_frame(&mut reader, stride, channels)?;
                    }
                    Command::Enhance => {
                        if let Some(picture) = state.enhance()? {
                            size = Some((picture.width, picture.height));
                            rgb = rgb_bytes(&picture.data);
                        }
                    }
                    Command::Saved { ok } => state.flow.saved(ok, Instant::now()),
                    Command::Start { .. } | Command::Desk { .. } | Command::Stop => unreachable!(),
                }
            }
        }
        serde_json::to_writer(
            &mut writer,
            &scan.as_ref().map(|scan| scan.reply(size, rgb.len())),
        )?;
        writer.write_all(b"\n")?;
        writer.write_all(&rgb)?;
        writer.flush()?;
    }
}

pub fn run() -> io::Result<()> {
    serve(io::stdin().lock(), BufWriter::new(io::stdout().lock()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_conversion_honors_row_padding_and_channel_order() {
        let input = [11, 22, 33, 0, 44, 55, 66];
        let pixels = read_rgb(&mut input.as_slice(), 1, 2, 4, 3).unwrap();
        assert_eq!(pixels.data, [33, 22, 11, 255, 66, 55, 44, 255]);
        let input = [11, 22, 33, 4];
        let pixels = read_rgb(&mut input.as_slice(), 1, 1, 4, 4).unwrap();
        assert_eq!(pixels.data, [33, 22, 11, 255]);
    }

    #[test]
    fn worker_bounds_frames_and_headers() {
        for &(width, height) in RESERVED_RESOLUTIONS {
            assert!(Scan::new(Mode::Text, width, height).is_ok());
            assert!(Scan::new(Mode::Text, height, width).is_ok());
        }
        let frames = [
            br#"{"command":"start","mode":"text","width":0,"height":1}"#.as_slice(),
            br#"{"command":"start","mode":"text","width":4096,"height":4096}"#.as_slice(),
        ];
        for header in frames {
            let input = [header, b"\n"].concat();
            assert!(serve(input.as_slice(), Vec::new()).is_err());
        }
        let input = vec![b' '; MAX_COMMAND as usize + 1];
        assert!(serve(input.as_slice(), Vec::new()).is_err());
    }
}
