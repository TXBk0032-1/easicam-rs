//! Windows 7 的 PCM 解码和 waveOut 播放，调用线程负责初始化 COM 和 Media Foundation。

use super::failed;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null_mut;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MMSYSERR_NOERROR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, PCWSTR, PSTR};

const STREAM: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const TICKS_PER_SECOND: i128 = 10_000_000;
const MAX_BUFFERS: usize = 8;
const BLOCK_MS: usize = 16;
const HEADER_SIZE: u32 = size_of::<WAVEHDR>() as u32;

pub(super) struct Audio {
    reader: IMFSourceReader,
    output: WaveOutput,
    layout: PcmLayout,
    pending: Option<Decoded>,
    next_frame: i64,
    playing: bool,
    eof: bool,
    gain: f64,
}

impl Audio {
    pub(super) fn open(path: &Path, volume: f64) -> io::Result<Option<Self>> {
        let url: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let (reader, media_type) = unsafe {
            let reader = MFCreateSourceReaderFromURL(PCWSTR(url.as_ptr()), None).map_err(failed)?;
            match reader.GetNativeMediaType(STREAM, 0) {
                Err(e) if matches!(e.code(), MF_E_INVALIDSTREAMNUMBER | MF_E_NO_MORE_TYPES) => {
                    return Ok(None);
                }
                native => native.map_err(failed)?,
            };
            reader
                .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .map_err(failed)?;
            reader.SetStreamSelection(STREAM, true).map_err(failed)?;
            let pcm = MFCreateMediaType().map_err(failed)?;
            pcm.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(failed)?;
            pcm.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(failed)?;
            reader
                .SetCurrentMediaType(STREAM, None, &pcm)
                .map_err(failed)?;
            let media_type = reader.GetCurrentMediaType(STREAM).map_err(failed)?;
            (reader, media_type)
        };
        let layout = PcmLayout::read(&media_type)?;
        let output = WaveOutput::open(&media_type)?;
        let mut audio = Self {
            reader,
            output,
            layout,
            pending: None,
            next_frame: 0,
            playing: false,
            eof: false,
            gain: 1.0,
        };
        audio.set_volume(volume);
        Ok(Some(audio))
    }

    pub(super) fn seek(&mut self, ticks: i64) -> io::Result<()> {
        let ticks = ticks.max(0);
        let was_playing = self.playing;
        self.set_playing(false)?;
        self.output.reset()?;
        let position = PROPVARIANT::from(ticks);
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &position) }.map_err(failed)?;
        self.pending = None;
        self.next_frame = self.layout.frame_at(ticks);
        self.eof = false;
        self.set_playing(was_playing)
    }

    pub(super) fn set_playing(&mut self, playing: bool) -> io::Result<()> {
        if self.playing == playing {
            return Ok(());
        }
        if playing {
            self.fill(128)?;
            mm_result("waveOutRestart", unsafe {
                waveOutRestart(self.output.handle)
            })?;
        } else {
            self.output.pause()?;
        }
        self.playing = playing;
        Ok(())
    }

    pub(super) fn set_volume(&mut self, volume: f64) {
        self.gain = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    pub(super) fn pump(&mut self) -> io::Result<()> {
        if self.playing {
            self.fill(MAX_BUFFERS * 2)?;
        }
        Ok(())
    }

    pub(super) fn is_drained(&self) -> bool {
        self.eof && self.pending.is_none() && self.output.buffers.is_empty()
    }

    fn fill(&mut self, mut reads_left: usize) -> io::Result<()> {
        self.output.reclaim()?;
        let block = self.layout.block;
        let frames_per_buffer = (self.layout.rate as usize * BLOCK_MS / 1000).max(1);
        while self.output.buffers.len() < MAX_BUFFERS {
            if self.pending.is_none() {
                if self.eof || reads_left == 0 {
                    break;
                }
                reads_left -= 1;
                self.pending = self.read()?;
            }
            let Some(decoded) = self.pending.as_ref() else {
                continue;
            };
            // 跳转可能从更早的包开始解码。只有命中目标时间的 PCM 才能进入设备队列。
            let delta = self.next_frame - decoded.start_frame;
            if delta < 0 {
                let frames = (delta.unsigned_abs() as usize).min(frames_per_buffer);
                let silence = if self.layout.width == 1 { 128 } else { 0 };
                self.output.submit(vec![silence; frames * block])?;
                self.next_frame += frames as i64;
                continue;
            }
            let from = (delta as usize).min(decoded.bytes.len() / block);
            let to = (from + frames_per_buffer).min(decoded.bytes.len() / block);
            if from < to {
                let mut data = decoded.bytes[from * block..to * block].to_vec();
                scale_pcm(&mut data, self.layout.width, self.gain);
                self.output.submit(data)?;
                self.next_frame += (to - from) as i64;
            }
            if to * block == decoded.bytes.len() {
                self.pending = None;
            }
        }
        Ok(())
    }

    fn read(&mut self) -> io::Result<Option<Decoded>> {
        let (mut flags, mut pts, mut sample) = (0, 0, None);
        unsafe {
            self.reader.ReadSample(
                STREAM,
                0,
                None,
                Some(&mut flags),
                Some(&mut pts),
                Some(&mut sample),
            )
        }
        .map_err(failed)?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(failed("读取音频流失败"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            let media_type = unsafe { self.reader.GetCurrentMediaType(STREAM) }.map_err(failed)?;
            if self.layout != PcmLayout::read(&media_type)? {
                return Err(failed("音频流的 PCM 格式发生变化"));
            }
        }
        self.eof = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
        let Some(sample) = sample else {
            return Ok(None);
        };
        let bytes = unsafe { copy_sample(&sample, self.layout.block)? };
        Ok((!bytes.is_empty()).then_some(Decoded {
            bytes,
            start_frame: self.layout.frame_at(pts),
        }))
    }
}

struct Decoded {
    bytes: Vec<u8>,
    start_frame: i64,
}

#[derive(PartialEq, Eq)]
struct PcmLayout {
    rate: u32,
    width: usize,
    block: usize,
}

impl PcmLayout {
    fn read(media_type: &IMFMediaType) -> io::Result<Self> {
        let (subtype, rate, channels, bits, block) = unsafe {
            (
                media_type.GetGUID(&MF_MT_SUBTYPE).map_err(failed)?,
                media_type
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .map_err(failed)?,
                media_type
                    .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    .map_err(failed)?,
                media_type
                    .GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE)
                    .map_err(failed)?,
                media_type
                    .GetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT)
                    .map_err(failed)?,
            )
        };
        let width = bits / 8;
        if subtype != MFAudioFormat_PCM
            || rate == 0
            || channels == 0
            || !matches!(bits, 8 | 16 | 24 | 32)
            || channels.checked_mul(width) != Some(block)
        {
            return Err(failed("无效的 PCM 格式"));
        }
        Ok(Self {
            rate,
            width: width as usize,
            block: block as usize,
        })
    }

    fn frame_at(&self, ticks: i64) -> i64 {
        let scaled = ticks as i128 * self.rate as i128;
        let nearest = (scaled + scaled.signum() * (TICKS_PER_SECOND / 2)) / TICKS_PER_SECOND;
        nearest.clamp(i64::MIN as i128 / 2, i64::MAX as i128 / 2) as i64
    }
}

unsafe fn copy_sample(sample: &IMFSample, block: usize) -> io::Result<Vec<u8>> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(failed)?;
    let (mut source, mut max, mut len) = (null_mut(), 0, 0);
    unsafe { buffer.Lock(&mut source, Some(&mut max), Some(&mut len)) }.map_err(failed)?;
    let bytes = if len == 0 {
        Ok(Vec::new())
    } else if source.is_null() || len > max || !(len as usize).is_multiple_of(block) {
        Err(failed("音频缓冲区不完整"))
    } else {
        Ok(unsafe { std::slice::from_raw_parts(source, len as usize) }.to_vec())
    };
    unsafe { buffer.Unlock() }.map_err(failed)?;
    bytes
}

fn scale_pcm(data: &mut [u8], width: usize, gain: f64) {
    if gain == 1.0 {
        return;
    }
    if width == 1 {
        for byte in data {
            *byte = ((*byte as f64 - 128.0) * gain + 128.0).round() as u8;
        }
        return;
    }
    // 把小端有符号样本放在 i32 高位，算术右移后保留其符号。
    for sample in data.chunks_exact_mut(width) {
        let mut signed = [0; 4];
        signed[4 - width..].copy_from_slice(sample);
        let value = i32::from_le_bytes(signed) >> (32 - width * 8);
        let scaled = (value as f64 * gain).round() as i32;
        sample.copy_from_slice(&scaled.to_le_bytes()[..width]);
    }
}

struct WaveBuffer {
    header: Box<UnsafeCell<WAVEHDR>>,
    _data: Box<[u8]>,
}

struct WaveOutput {
    handle: HWAVEOUT,
    buffers: VecDeque<WaveBuffer>,
}

impl WaveOutput {
    fn open(media_type: &IMFMediaType) -> io::Result<Self> {
        let mut handle = HWAVEOUT::default();
        let result = unsafe {
            let mut format = null_mut();
            MFCreateWaveFormatExFromMFMediaType(
                media_type,
                &mut format,
                None,
                MFWaveFormatExConvertFlag_Normal.0 as u32,
            )
            .map_err(failed)?;
            let result = waveOutOpen(
                Some(&mut handle),
                WAVE_MAPPER,
                format,
                None,
                None,
                CALLBACK_NULL,
            );
            CoTaskMemFree(Some(format.cast()));
            result
        };
        mm_result("waveOutOpen", result)?;
        let output = Self {
            handle,
            buffers: VecDeque::with_capacity(MAX_BUFFERS),
        };
        output.pause()?;
        Ok(output)
    }

    fn pause(&self) -> io::Result<()> {
        mm_result("waveOutPause", unsafe { waveOutPause(self.handle) })
    }

    fn submit(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        let mut data = bytes.into_boxed_slice();
        let header = Box::new(UnsafeCell::new(WAVEHDR {
            lpData: PSTR(data.as_mut_ptr()),
            dwBufferLength: u32::try_from(data.len()).map_err(failed)?,
            ..WAVEHDR::default()
        }));
        let ptr = header.get();
        mm_result("waveOutPrepareHeader", unsafe {
            waveOutPrepareHeader(self.handle, ptr, HEADER_SIZE)
        })?;
        // 先保存两个稳定地址，提交失败时也让清理流程处理已准备好的缓冲区。
        self.buffers.push_back(WaveBuffer {
            header,
            _data: data,
        });
        mm_result("waveOutWrite", unsafe {
            waveOutWrite(self.handle, ptr, HEADER_SIZE)
        })
    }

    fn reclaim(&mut self) -> io::Result<()> {
        while let Some(buffer) = self.buffers.front() {
            let status =
                unsafe { waveOutUnprepareHeader(self.handle, buffer.header.get(), HEADER_SIZE) };
            if status == WAVERR_STILLPLAYING {
                break;
            }
            mm_result("waveOutUnprepareHeader", status)?;
            self.buffers.pop_front();
        }
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        mm_result("waveOutReset", unsafe { waveOutReset(self.handle) })?;
        self.reclaim()?;
        if !self.buffers.is_empty() {
            return Err(failed("音频设备未归还旧缓冲区"));
        }
        self.pause()
    }
}

impl Drop for WaveOutput {
    fn drop(&mut self) {
        unsafe { waveOutReset(self.handle) };
        let _ = self.reclaim();
        unsafe { waveOutClose(self.handle) };
        // 驱动仍持有的地址必须继续有效。
        for buffer in self.buffers.drain(..) {
            std::mem::forget(buffer);
        }
    }
}

fn mm_result(api: &str, status: u32) -> io::Result<()> {
    if status == MMSYSERR_NOERROR {
        Ok(())
    } else {
        Err(failed(format!("{api} 失败（{status}）")))
    }
}
