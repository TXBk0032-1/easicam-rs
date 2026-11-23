//! Media Foundation capture (design doc §4.4).
//!
//! Synchronous `IMFSourceReader` on the calling thread. The device runs in its native
//! format chosen by [`camera::choose_format`] (MJPEG first, then YUY2). MJPEG frames
//! come out as the device sent them and WIC decodes them straight to top-down BGRA:
//! Media Foundation's MJPEG decoder took 1.9 s per 3264×2448 frame on the classroom
//! machine, where the device sends 20 fps. YUY2 comes out as is and checked Rust code
//! converts it. Do not enable the source reader's legacy RGB processor: on the
//! production Win10 machine its planar-420 conversion crashes inside ReadSample
//! before buffer checks can run.
//!
//! Every object here is used on the thread that created it.

use crate::camera::{self, Format, Subtype};
use crate::device_control::{self, LightState, PictureMode};
use std::sync::Arc;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, Interface, PWSTR, Result};

/// COM + Media Foundation for the current thread; undone on drop.
pub struct MfThread(());

impl MfThread {
    pub fn init() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(e);
            }
        }
        Ok(Self(()))
    }
}

impl Drop for MfThread {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// One video capture device as Media Foundation reports it.
pub struct VideoDevice {
    pub name: String,
    pub link: String,
    /// Supported presenter model, `None` for any other camera.
    pub model: Option<&'static str>,
    activate: IMFActivate,
}

/// All video capture devices, presenters or not.
pub fn enumerate() -> Result<Vec<VideoDevice>> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;

        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFEnumDeviceSources(&attrs, &mut list, &mut count)?;
        let mut out = Vec::new();
        if !list.is_null() {
            for slot in std::slice::from_raw_parts_mut(list, count as usize) {
                let Some(activate) = slot.take() else {
                    continue;
                };
                let name = string_attr(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                    .unwrap_or_default();
                let link = string_attr(
                    &activate,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
                )
                .unwrap_or_default();
                let model = camera::presenter_model(&link);
                out.push(VideoDevice {
                    name,
                    link,
                    model,
                    activate,
                });
            }
            CoTaskMemFree(Some(list as *const _));
        }
        Ok(out)
    }
}

/// First connected supported presenter. Never another camera (§4.4: the board camera
/// faces the students).
pub fn find_presenter() -> Result<Option<VideoDevice>> {
    Ok(enumerate()?.into_iter().find(|d| d.model.is_some()))
}

unsafe fn string_attr(attrs: &IMFAttributes, key: &GUID) -> Result<String> {
    unsafe {
        let mut s = PWSTR::null();
        let mut len = 0u32;
        attrs.GetAllocatedString(key, &mut s, &mut len)?;
        let text = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as *const _));
        Ok(text)
    }
}

/// Result of one [`Camera::read`].
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    /// A frame was written to the buffer.
    Frame,
    /// No sample this time (stream tick or gap); read again.
    Nothing,
    /// The device is gone or failed; the camera must be reopened.
    Lost,
}

/// An opened presenter streaming BGRA frames.
pub struct Camera {
    activate: IMFActivate,
    source: IMFMediaSource,
    reader: IMFSourceReader,
    /// Native format the device runs in.
    pub native: Format,
    pub formats: Vec<Format>,
    pub width: u32,
    pub height: u32,
    output: Output,
    pid: u16,
    link: String,
    /// Shared with the HID session, which applies the state the device reports.
    light: Arc<LightState>,
    /// Time spent copying and converting samples since opening (for `probe`).
    pub convert_time: std::cell::Cell<std::time::Duration>,
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// How the reader's samples become BGRA.
enum Output {
    /// The device's MJPEG, decoded by WIC.
    Mjpeg {
        wic: crate::mjpeg::Wic,
        /// Frames that failed to decode in a row.
        failed: std::cell::Cell<u32>,
    },
    /// YUY2, converted by [`convert_yuy2`].
    Yuy2 {
        /// Bytes per row in the reader's output; negative means bottom-up.
        stride: i32,
        color: YuvColor,
    },
}

/// MJPEG frames that may fail to decode in a row before the camera counts as lost.
const DECODE_FAILURES: u32 = 30;

/// What [`probe_native`] saw.
pub struct NativeRun {
    pub format: Format,
    pub frames: u32,
    pub bytes: u64,
    /// From the first sample to the last.
    pub span: std::time::Duration,
    /// A few of the samples as sent, in memory only, to time decoders on.
    pub kept: Vec<Vec<u8>>,
}

/// Diagnostics: stream the format [`Camera::open`] would choose for `run`, as the
/// device sends it (compressed, never decoded), with the same start-of-preview
/// controls, to tell the device's own frame rate from the decoder's.
pub fn probe_native(
    dev: &VideoDevice,
    resolution: Option<(u32, u32)>,
    prefer_high_frame_rate: bool,
    run: std::time::Duration,
) -> Result<NativeRun> {
    unsafe {
        let source: IMFMediaSource = dev.activate.ActivateObject()?;
        let result = (|| {
            let attrs = {
                let mut a = None;
                MFCreateAttributes(&mut a, 1)?;
                a.unwrap()
            };
            // No decoder: samples stay as the device sent them.
            attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs)?;
            let natives = native_types(&reader)?;
            let formats: Vec<Format> = natives.iter().map(|(f, _)| *f).collect();
            let high = camera::high_frame_rate_for(&dev.link, prefer_high_frame_rate);
            let Some(i) = camera::choose_format_with_settings(&formats, resolution, high) else {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            };
            let (format, native_type) = &natives[i];
            reader.SetCurrentMediaType(STREAM, None, native_type)?;
            device_control::start_preview(&source);
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(STREAM, true)?;
            let (mut frames, mut bytes) = (0u32, 0u64);
            let mut kept = Vec::new();
            let mut first = None;
            let mut last = std::time::Instant::now();
            let started = std::time::Instant::now();
            while started.elapsed() < run {
                let mut flags = 0u32;
                let mut sample = None;
                reader.ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))?;
                if flags as i32 & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0
                {
                    break;
                }
                let Some(sample) = sample else {
                    continue;
                };
                last = std::time::Instant::now();
                first.get_or_insert(last);
                frames += 1;
                bytes += sample.GetTotalLength()? as u64;
                if frames % 10 == 0 && kept.len() < 8 {
                    let buffer = sample.ConvertToContiguousBuffer()?;
                    let mut data = std::ptr::null_mut();
                    let mut len = 0;
                    buffer.Lock(&mut data, None, Some(&mut len))?;
                    kept.push(std::slice::from_raw_parts(data, len as usize).to_vec());
                    buffer.Unlock()?;
                }
            }
            Ok(NativeRun {
                format: *format,
                frames,
                bytes,
                span: first.map_or_default(|f| last - f),
                kept,
            })
        })();
        drop(source);
        let _ = dev.activate.ShutdownObject();
        result
    }
}

impl Camera {
    pub fn open(
        dev: &VideoDevice,
        resolution: Option<(u32, u32)>,
        prefer_high_frame_rate: bool,
    ) -> Result<Self> {
        unsafe {
            let source: IMFMediaSource = dev.activate.ActivateObject()?;
            match Self::with_source(source.clone(), dev, resolution, prefer_high_frame_rate) {
                Ok(cam) => Ok(cam),
                Err(e) => {
                    drop(source);
                    let _ = dev.activate.ShutdownObject();
                    Err(e)
                }
            }
        }
    }

    unsafe fn with_source(
        source: IMFMediaSource,
        dev: &VideoDevice,
        resolution: Option<(u32, u32)>,
        prefer_high_frame_rate: bool,
    ) -> Result<Self> {
        unsafe {
            // Decoders remain enabled by default. Only the unsafe legacy colorspace
            // processor is omitted; native format/resolution/fps selection is unchanged.
            let reader = MFCreateSourceReaderFromMediaSource(&source, None)?;

            let natives = native_types(&reader)?;
            let formats: Vec<Format> = natives.iter().map(|(f, _)| *f).collect();
            let high = camera::high_frame_rate_for(&dev.link, prefer_high_frame_rate);
            let Some(i) = camera::choose_format_with_settings(&formats, resolution, high) else {
                return Err(MF_E_INVALIDMEDIATYPE.into());
            };
            let (native, native_type) = &natives[i];
            reader.SetCurrentMediaType(STREAM, None, native_type)?;
            let refused = device_control::start_preview(&source);
            if !refused.is_empty() {
                crate::diagnostic!("camera refused at start: {}", refused.join(", "));
            }

            let (width, height, output) = if native.subtype == Subtype::Mjpeg {
                crate::diagnostic!(
                    "capture output MJPEG {}x{}, decoded by WIC",
                    native.width,
                    native.height
                );
                let output = Output::Mjpeg {
                    wic: crate::mjpeg::Wic::new()?,
                    failed: Default::default(),
                };
                (native.width, native.height, output)
            } else {
                let current = select_yuy2_output(&reader, native.width, native.height)?;
                let (width, height, stride) = yuy2_layout(&current)?;
                let color = YuvColor::from_media_type(&current, width);
                crate::diagnostic!(
                    "capture output YUY2 {width}x{height}, stride={stride}, color={color:?}; legacy RGB processing disabled; decoders: {}",
                    decoders(&reader)
                );
                (width, height, Output::Yuy2 { stride, color })
            };

            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(STREAM, true)?;
            let pid = camera::usb_ids(&dev.link)
                .map(|(_, pid)| pid)
                .unwrap_or_default();
            Ok(Self {
                activate: dev.activate.clone(),
                source,
                reader,
                native: *native,
                formats,
                width,
                height,
                output,
                pid,
                link: dev.link.clone(),
                light: Arc::default(),
                convert_time: Default::default(),
            })
        }
    }

    pub fn set_brightness(&self, step: i32) -> Result<()> {
        device_control::brightness(&self.source, step)
    }

    pub fn set_focus(&self, auto: bool) -> Result<()> {
        device_control::focus(&self.source, auto)
    }

    pub fn set_auto_brightness(&self) -> Result<()> {
        device_control::auto_brightness(&self.source)
    }

    /// Use the lamp state the HID session keeps in sync with the device.
    pub fn with_light_state(mut self, light: Arc<LightState>) -> Self {
        self.light = light;
        self
    }

    pub fn set_picture_mode(&self, mode: PictureMode) -> Result<()> {
        device_control::picture_mode(&self.source, self.pid, mode)?;
        if matches!(mode, PictureMode::Dynamic) && !self.light.is_on() {
            self.set_light(true)?;
        }
        Ok(())
    }

    pub fn toggle_light(&self) -> Result<()> {
        self.set_light(!self.light.is_on())
    }

    fn set_light(&self, on: bool) -> Result<()> {
        let level = device_control::light_level(self.pid, self.light.level());
        device_control::set_light(&self.link, self.pid, on, level)?;
        self.light.update(on, on.then_some(level));
        Ok(())
    }

    /// Bytes in one output frame (top-down BGRA, no padding).
    pub fn frame_len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// Block for the next sample and copy it into `out` (length [`Self::frame_len`]).
    pub fn read(&self, out: &mut [u8]) -> Read {
        self.read_stamped(out, &mut 0)
    }

    /// [`Self::read`], also giving the sample's timestamp (100 ns units).
    pub fn read_stamped(&self, out: &mut [u8], stamp: &mut i64) -> Read {
        unsafe {
            let mut flags = 0u32;
            let mut sample = None;
            if self
                .reader
                .ReadSample(
                    STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(stamp),
                    Some(&mut sample),
                )
                .map_err(|error| crate::diagnostic!("ReadSample failed: {error}"))
                .is_err()
            {
                return Read::Lost;
            }
            let flags = flags as i32;
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
                return Read::Lost;
            }
            if flags
                & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
                    | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0)
                != 0
            {
                let unchanged = self
                    .reader
                    .GetCurrentMediaType(STREAM)
                    .is_ok_and(|t| self.same_output(&t));
                if !unchanged {
                    crate::diagnostic!(
                        "capture media type changed; reopening before copying frames"
                    );
                    return Read::Lost;
                }
            }
            let Some(sample) = sample else {
                return Read::Nothing;
            };
            let started = std::time::Instant::now();
            let copied = match &self.output {
                Output::Mjpeg { wic, failed } => self.decode(&sample, wic, failed, out),
                Output::Yuy2 { stride, color } => self.convert(&sample, *stride, *color, out),
            };
            self.convert_time
                .set(self.convert_time.get() + started.elapsed());
            copied
        }
    }

    /// Whether the reader's current type still gives the frames this camera expects.
    unsafe fn same_output(&self, t: &IMFMediaType) -> bool {
        unsafe {
            match &self.output {
                Output::Mjpeg { .. } => {
                    t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_MJPG)
                        && t.GetUINT64(&MF_MT_FRAME_SIZE).ok().map(unpack)
                            == Some((self.width, self.height))
                }
                Output::Yuy2 { stride, .. } => {
                    yuy2_layout(t).ok() == Some((self.width, self.height, *stride))
                }
            }
        }
    }

    unsafe fn decode(
        &self,
        sample: &IMFSample,
        wic: &crate::mjpeg::Wic,
        failed: &std::cell::Cell<u32>,
        out: &mut [u8],
    ) -> Read {
        let decoded = unsafe {
            sample.ConvertToContiguousBuffer().and_then(|buf| {
                let mut data = std::ptr::null_mut();
                let mut len = 0;
                buf.Lock(&mut data, None, Some(&mut len))?;
                let jpeg = if data.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(data, len as usize)
                };
                let decoded = wic.decode(jpeg, self.width, self.height, out);
                buf.Unlock()?;
                decoded
            })
        };
        match decoded {
            Ok(true) => {
                failed.set(0);
                Read::Frame
            }
            Ok(false) => {
                crate::diagnostic!(
                    "MJPEG frame is not {}x{}; reopening camera",
                    self.width,
                    self.height
                );
                Read::Lost
            }
            // A damaged frame now and then is skipped; a device that sends nothing
            // decodable counts as lost.
            Err(error) => {
                let n = failed.get() + 1;
                failed.set(n);
                if n == 1 || n >= DECODE_FAILURES {
                    crate::diagnostic!("MJPEG frame did not decode ({n} in a row): {error}");
                }
                if n >= DECODE_FAILURES {
                    Read::Lost
                } else {
                    Read::Nothing
                }
            }
        }
    }

    unsafe fn convert(
        &self,
        sample: &IMFSample,
        stride: i32,
        color: YuvColor,
        out: &mut [u8],
    ) -> Read {
        let copied = unsafe {
            sample.ConvertToContiguousBuffer().and_then(|buf| {
                let locked = LockedFrame::new(buf, stride, self.height)?;
                if locked.start.is_null() || locked.len == 0 {
                    return Ok(false);
                }
                let src = std::slice::from_raw_parts(locked.start, locked.len);
                Ok(convert_yuy2(
                    src,
                    locked.row0,
                    locked.stride,
                    self.width as usize,
                    self.height as usize,
                    color,
                    out,
                ))
            })
        };
        match copied {
            Ok(true) => Read::Frame,
            Ok(false) => {
                crate::diagnostic!(
                    "invalid YUY2 sample dimensions/stride/length; reopening camera"
                );
                Read::Lost
            }
            Err(error) => {
                crate::diagnostic!("capture sample copy failed: {error}");
                Read::Lost
            }
        }
    }

    /// Stop the device streaming but keep it open (resident state).
    pub fn pause(&self) {
        unsafe {
            let _ = self.reader.Flush(STREAM);
            let _ = self.reader.SetStreamSelection(STREAM, false);
        }
    }

    pub fn resume(&self) -> Result<()> {
        unsafe { self.reader.SetStreamSelection(STREAM, true) }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        // Release the device now, not when the last reference happens to go away, so
        // the old app can open it right after `Release` (Q1).
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// The transforms the reader put between the device and its output, by name.
unsafe fn decoders(reader: &IMFSourceReader) -> String {
    unsafe {
        let Ok(ex) = reader.cast::<IMFSourceReaderEx>() else {
            return "?".into();
        };
        let mut names = Vec::new();
        for i in 0..8 {
            let mut transform = None;
            if ex
                .GetTransformForStream(STREAM, i, None, &mut transform)
                .is_err()
            {
                break;
            }
            let Some(transform) = transform else { break };
            let name = transform.GetAttributes().ok().and_then(|a| {
                string_attr(&a, &MFT_FRIENDLY_NAME_Attribute)
                    .ok()
                    .or_else(|| {
                        a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute)
                            .ok()
                            .map(|g| format!("{g:?}"))
                    })
            });
            names.push(name.unwrap_or_else(|| "unnamed".into()));
        }
        if names.is_empty() {
            "none".into()
        } else {
            names.join(" -> ")
        }
    }
}

unsafe fn select_yuy2_output(
    reader: &IMFSourceReader,
    width: u32,
    height: u32,
) -> Result<IMFMediaType> {
    unsafe {
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_YUY2)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
        // Let the decoder negotiate its own stride; RGB stride must never be applied
        // to a YUV decoder surface.
        reader.SetCurrentMediaType(STREAM, None, &out)?;
        reader.GetCurrentMediaType(STREAM)
    }
}

unsafe fn yuy2_layout(t: &IMFMediaType) -> Result<(u32, u32, i32)> {
    unsafe {
        if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_YUY2 {
            return Err(MF_E_INVALIDMEDIATYPE.into());
        }
        let (width, height) = unpack(t.GetUINT64(&MF_MT_FRAME_SIZE)?);
        let row = width
            .checked_mul(2)
            .filter(|&n| n <= i32::MAX as u32)
            .ok_or(MF_E_INVALIDMEDIATYPE)?;
        let stride = t
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| s as i32)
            .unwrap_or(row as i32);
        if width == 0
            || width % 2 != 0
            || height == 0
            || stride.unsigned_abs() < row
            || (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
                .is_none()
        {
            return Err(MF_E_INVALIDMEDIATYPE.into());
        }
        Ok((width, height, stride))
    }
}

/// Own the lock so every early return also releases the decoder's buffer.
struct LockedFrame {
    buffer: IMFMediaBuffer,
    two_d: Option<IMF2DBuffer2>,
    start: *mut u8,
    len: usize,
    row0: usize,
    stride: i32,
}

impl LockedFrame {
    unsafe fn new(buffer: IMFMediaBuffer, stride: i32, height: u32) -> Result<Self> {
        unsafe {
            let mut start = std::ptr::null_mut();
            let mut len = 0;
            match buffer.cast::<IMF2DBuffer2>() {
                Ok(two_d) => {
                    let mut scanline = std::ptr::null_mut();
                    let mut pitch = 0;
                    two_d.Lock2DSize(
                        MF2DBuffer_LockFlags_Read,
                        &mut scanline,
                        &mut pitch,
                        &mut start,
                        &mut len,
                    )?;
                    // Validate addresses before constructing a slice. The converter also
                    // verifies that every row lies inside the returned allocation.
                    let row0 = (scanline as usize)
                        .checked_sub(start as usize)
                        .unwrap_or(usize::MAX);
                    Ok(Self {
                        buffer,
                        two_d: Some(two_d),
                        start,
                        len: len as usize,
                        row0,
                        stride: pitch,
                    })
                }
                _ => {
                    buffer.Lock(&mut start, None, Some(&mut len))?;
                    let row0 = if stride < 0 {
                        (stride.unsigned_abs() as usize)
                            .saturating_mul(height.saturating_sub(1) as usize)
                    } else {
                        0
                    };
                    Ok(Self {
                        buffer,
                        two_d: None,
                        start,
                        len: len as usize,
                        row0,
                        stride,
                    })
                }
            }
        }
    }
}

impl Drop for LockedFrame {
    fn drop(&mut self) {
        unsafe {
            if let Some(two_d) = &self.two_d {
                let _ = two_d.Unlock2D();
            } else {
                let _ = self.buffer.Unlock();
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct YuvColor {
    bt709: bool,
    full_range: bool,
}

impl YuvColor {
    unsafe fn from_media_type(t: &IMFMediaType, width: u32) -> Self {
        unsafe {
            Self {
                bt709: t
                    .GetUINT32(&MF_MT_YUV_MATRIX)
                    .map(|m| m == MFVideoTransferMatrix_BT709.0 as u32)
                    .unwrap_or(width >= 1280),
                full_range: t
                    .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
                    .map(|r| r == MFNominalRange_0_255.0 as u32)
                    .unwrap_or(false),
            }
        }
    }
}

/// Check all source/destination bounds before writing any pixel. YUY2 packs two
/// pixels as Y0 U Y1 V. Matrix/range follow the negotiated decoder media type.
fn convert_yuy2(
    src: &[u8],
    row0: usize,
    stride: i32,
    width: usize,
    height: usize,
    color: YuvColor,
    out: &mut [u8],
) -> bool {
    let Some(row) = width.checked_mul(2) else {
        return false;
    };
    let Some(dst_row) = width.checked_mul(4) else {
        return false;
    };
    let pitch = stride.unsigned_abs() as usize;
    if width == 0 || !width.is_multiple_of(2) || height == 0 || pitch < row {
        return false;
    }
    let Some(span) = pitch.checked_mul(height - 1) else {
        return false;
    };
    let last = if stride < 0 {
        row0.checked_sub(span)
    } else {
        row0.checked_add(span)
    };
    let Some(last) = last else {
        return false;
    };
    if row0
        .max(last)
        .checked_add(row)
        .is_none_or(|n| n > src.len())
        || dst_row.checked_mul(height).is_none_or(|n| n > out.len())
    {
        return false;
    }
    let k = crate::yuy2::Coeffs::new(color.bt709, color.full_range);
    let path = crate::yuy2::Path::detect();
    for y in 0..height {
        let sy = if stride < 0 {
            row0 - y * pitch
        } else {
            row0 + y * pitch
        };
        crate::yuy2::row(
            path,
            &src[sy..sy + row],
            &mut out[y * dst_row..(y + 1) * dst_row],
            k,
        );
    }
    true
}

/// Native formats of the video stream with the media types that select them.
unsafe fn native_types(reader: &IMFSourceReader) -> Result<Vec<(Format, IMFMediaType)>> {
    unsafe {
        let mut out = Vec::new();
        for i in 0.. {
            let t = match reader.GetNativeMediaType(STREAM, i) {
                Ok(t) => t,
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                Err(e) => return Err(e),
            };
            if let Some(f) = describe(&t) {
                out.push((f, t));
            }
        }
        Ok(out)
    }
}

unsafe fn describe(t: &IMFMediaType) -> Option<Format> {
    unsafe {
        let sub = t.GetGUID(&MF_MT_SUBTYPE).ok()?;
        let subtype = if sub == MFVideoFormat_MJPG {
            Subtype::Mjpeg
        } else if sub == MFVideoFormat_YUY2 {
            Subtype::Yuy2
        } else {
            Subtype::Other
        };
        let (width, height) = unpack(t.GetUINT64(&MF_MT_FRAME_SIZE).ok()?);
        let (fps_num, fps_den) = unpack(t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0));
        Some(Format {
            subtype,
            width,
            height,
            fps_num,
            fps_den,
        })
    }
}

/// Native formats of a device, for diagnostics.
pub fn formats(dev: &VideoDevice) -> Result<Vec<Format>> {
    unsafe {
        let source: IMFMediaSource = dev.activate.ActivateObject()?;
        let result = MFCreateSourceReaderFromMediaSource(&source, None)
            .and_then(|r| native_types(&r))
            .map(|v| v.into_iter().map(|(f, _)| f).collect());
        // ShutdownObject, not source.Shutdown: the activate caches the source, and a
        // later ActivateObject on it would return the shut-down one (MF_E_SHUTDOWN).
        drop(source);
        let _ = dev.activate.ShutdownObject();
        result
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITED_601: YuvColor = YuvColor {
        bt709: false,
        full_range: false,
    };

    /// cargo test --release --lib convert_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn convert_cost() {
        let (w, h) = (1920usize, 1080usize);
        let src: Vec<u8> = (0..w * h * 2).map(|i| (i * 7 % 251) as u8).collect();
        let mut out = vec![0u8; w * h * 4];
        let color = YuvColor {
            bt709: true,
            full_range: false,
        };
        for _ in 0..5 {
            convert_yuy2(&src, 0, (w * 2) as i32, w, h, color, &mut out);
        }
        let n = 60;
        let start = std::time::Instant::now();
        for _ in 0..n {
            assert!(convert_yuy2(&src, 0, (w * 2) as i32, w, h, color, &mut out));
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / n as f64;
        println!("convert_yuy2 1080p: {ms:.3} ms/frame");
    }

    #[test]
    fn yuy2_converts_black_white_and_red_to_bgra() {
        let mut out = [0; 16];
        assert!(convert_yuy2(
            &[16, 128, 235, 128, 81, 90, 81, 240],
            0,
            8,
            4,
            1,
            LIMITED_601,
            &mut out
        ));
        assert_eq!(&out[..8], &[0, 0, 0, 255, 255, 255, 255, 255]);
        assert!(out[8] <= 2 && out[9] <= 2 && out[10] >= 253);
        assert_eq!(&out[8..12], &out[12..16]);
    }

    #[test]
    fn yuy2_honors_padding_offset_and_negative_stride() {
        let src = [99, 99, 235, 128, 235, 128, 99, 99, 16, 128, 16, 128];
        let mut out = [0; 16];
        assert!(convert_yuy2(&src, 8, -6, 2, 2, LIMITED_601, &mut out));
        assert_eq!(&out[..8], &[0, 0, 0, 255, 0, 0, 0, 255]);
        assert_eq!(&out[8..], &[255; 8]);
    }

    #[test]
    fn yuy2_rejects_truncated_and_invalid_frames_before_writing() {
        for (row0, stride, width, height, src_len, dst_len) in [
            (0, 4, 2, 2, 7, 16),  // Last row is truncated.
            (0, 4, 2, 2, 8, 15),  // Destination is too small.
            (0, 2, 2, 2, 8, 16),  // Pitch is narrower than one row.
            (0, -4, 2, 2, 8, 16), // Negative pitch runs before the allocation.
            (usize::MAX, 4, 2, 1, 8, 16),
            (0, 8, 3, 1, 8, 16), // YUY2 needs pairs of pixels.
            (0, 4, 2, usize::MAX, 8, 16),
            (0, 4, 0, 2, 8, 16),
        ] {
            let mut out = vec![0xA5; dst_len];
            assert!(!convert_yuy2(
                &vec![0; src_len],
                row0,
                stride,
                width,
                height,
                LIMITED_601,
                &mut out
            ));
            assert!(out.iter().all(|&v| v == 0xA5));
        }
    }

    #[test]
    fn yuy2_honors_full_range_and_bt709() {
        let mut out = [0; 8];
        assert!(convert_yuy2(
            &[0, 128, 255, 128],
            0,
            4,
            2,
            1,
            YuvColor {
                bt709: true,
                full_range: true
            },
            &mut out
        ));
        assert_eq!(out, [0, 0, 0, 255, 255, 255, 255, 255]);
        assert!(convert_yuy2(
            &[63, 102, 63, 240],
            0,
            4,
            2,
            1,
            YuvColor {
                bt709: true,
                full_range: false
            },
            &mut out
        ));
        assert!(out[0] <= 3 && out[1] <= 3 && out[2] >= 253);
    }

    #[test]
    fn media_foundation_buffer_lock_uses_actual_pitch_and_unlocks() {
        let _mf = MfThread::init().unwrap();
        unsafe {
            let buffer = MFCreate2DMediaBuffer(6, 2, MFVideoFormat_YUY2.data1, false).unwrap();
            let two_d = buffer.cast::<IMF2DBuffer2>().unwrap();
            let locked = LockedFrame::new(buffer.clone(), 12, 2).unwrap();
            assert!(locked.stride >= 12);
            assert!(locked.row0 + locked.stride as usize + 12 <= locked.len);
            drop(locked);
            // A second lock after guard destruction must still succeed.
            let mut scanline = std::ptr::null_mut();
            let mut pitch = 0;
            two_d.Lock2D(&mut scanline, &mut pitch).unwrap();
            two_d.Unlock2D().unwrap();
            let flat = MFCreateMemoryBuffer(8).unwrap();
            flat.SetCurrentLength(8).unwrap();
            let locked = LockedFrame::new(flat, -4, 2).unwrap();
            assert_eq!(locked.row0, 4);
            assert_eq!(locked.len, 8);
        }
    }

    /// Run against a generated MJPEG AVI without requiring a camera:
    /// EASICAM_MJPEG_FIXTURE=<path> cargo test --release mjpeg_reader -- --ignored --nocapture
    #[test]
    #[ignore = "requires EASICAM_MJPEG_FIXTURE pointing to an MJPEG AVI"]
    fn mjpeg_reader_decodes_yuy2_without_legacy_rgb_processing() {
        let _mf = MfThread::init().unwrap();
        let path = std::env::var("EASICAM_MJPEG_FIXTURE").expect("MJPEG fixture path");
        let path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let reader =
                MFCreateSourceReaderFromURL(windows::core::PCWSTR(path.as_ptr()), None).unwrap();
            let native = reader.GetNativeMediaType(STREAM, 0).unwrap();
            assert_eq!(native.GetGUID(&MF_MT_SUBTYPE).unwrap(), MFVideoFormat_MJPG);
            let (width, height) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap());
            reader.SetCurrentMediaType(STREAM, None, &native).unwrap();
            let current = select_yuy2_output(&reader, width, height).unwrap();
            let (width, height, stride) = yuy2_layout(&current).unwrap();
            let color = YuvColor::from_media_type(&current, width);
            let mut out = vec![0; width as usize * height as usize * 4];
            let mut frames = 0;
            let mut conversion_time = std::time::Duration::ZERO;
            let mut decode_time = std::time::Duration::ZERO;
            for _ in 0..30 {
                let mut flags = 0;
                let mut sample = None;
                let start = std::time::Instant::now();
                reader
                    .ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .unwrap();
                decode_time += start.elapsed();
                if flags as i32 & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
                    break;
                }
                let Some(sample) = sample else {
                    continue;
                };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let locked = LockedFrame::new(buffer, stride, height).unwrap();
                assert!(!locked.start.is_null());
                let src = std::slice::from_raw_parts(locked.start, locked.len);
                let start = std::time::Instant::now();
                assert!(convert_yuy2(
                    src,
                    locked.row0,
                    locked.stride,
                    width as usize,
                    height as usize,
                    color,
                    &mut out
                ));
                conversion_time += start.elapsed();
                assert!(out.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
                assert!(
                    out.as_chunks::<4>()
                        .0
                        .iter()
                        .any(|pixel| pixel[0] != pixel[2])
                );
                frames += 1;
            }
            assert!(frames >= 3, "only decoded {frames} frames");
            println!(
                "MJPEG -> YUY2 -> BGRA {width}x{height}: {frames} frames, mean decode {:?}, mean conversion {:?}",
                decode_time / frames,
                conversion_time / frames
            );
        }
    }
}

#[cfg(test)]
#[path = "fuzz/mf.rs"]
mod fuzz;
