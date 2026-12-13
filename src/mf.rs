//! Media Foundation 采集（设计文档 §4.4）。
//!
//! 设备以原生格式出帧（优先 MJPEG，其次 YUY2）。采集线程用 WIC 把 MJPEG
//! 解码为自顶向下的 BGRA，用 Rust 转换 YUY2。教室设备以 20 fps 输出
//! 3264×2448 MJPEG，而 Media Foundation 解码一帧耗时 1.9 秒。
//! 旧版 RGB 处理器在生产环境的 Win10 上转换 planar 4:2:0 时会崩溃，
//! 无法在应用侧检查缓冲区前拦截。
//!
//! Source Reader 异步返回样本，解码及设备控制仍在采集线程进行。

mod dual;
use crate::camera::{self, Format, Subtype};
use crate::device_control::{self, LightState, PictureMode};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_TIMEOUT, RPC_E_CHANGED_MODE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    APTTYPE, APTTYPE_MTA, APTTYPEQUALIFIER, COINIT_MULTITHREADED, CoGetApartmentType,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, HRESULT, Interface, PWSTR, Ref, Result, implement};

/// 在创建线程上成对初始化和释放 COM、Media Foundation。
/// 即使两个线程都属于 MTA，也不能代替对方调用 CoUninitialize。
///
/// ```compile_fail
/// fn move_guard(guard: easicam::mf::MfThread) {
///     std::thread::spawn(move || drop(guard));
/// }
/// ```
pub struct MfThread(std::marker::PhantomData<std::rc::Rc<()>>);

impl MfThread {
    pub fn init() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(e);
            }
        }
        Ok(Self(std::marker::PhantomData))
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
                if link.is_empty()
                    || out
                        .iter()
                        .any(|d: &VideoDevice| camera::same_link(&d.link, &link))
                {
                    continue;
                }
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

/// 一次 [`Camera::read`] 的结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    /// 一帧已经写入缓冲区。
    Frame,
    /// 暂时无画面，可继续读。
    Nothing,
    /// 设备失联或出错，需要重开。
    Lost,
}

/// 已打开、可采集 BGRA 画面的展台。
pub struct Camera {
    backend: Backend,
    /// 设备正在使用的原生格式。
    pub native: Format,
    pub formats: Vec<Format>,
    pub width: u32,
    pub height: u32,
    pub presenter: Option<&'static camera::Presenter>,
    /// 与处理设备上报的 HID 会话共享灯的状态。
    light: Arc<LightState>,
}

enum Backend {
    Reader(Box<Reader>),
    Dual(Box<dual::Dual>),
}
struct Reader {
    events: ReaderEvents,
    reader: IMFSourceReader,
    source: ActiveSource,
    pending_read: Cell<bool>,
    waiting_since: Cell<Option<Instant>>,
    width: u32,
    height: u32,
    output: Output,
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const READ_POLL: Duration = Duration::from_millis(100);
const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

struct ActiveSource {
    media: IMFMediaSource,
    activate: IMFActivate,
}

impl Drop for ActiveSource {
    fn drop(&mut self) {
        // Camera 按字段顺序先释放 reader，再关闭设备，供旧版接管（Q1）。
        unsafe {
            if let Err(error) = self.activate.ShutdownObject() {
                crate::diagnostic!("camera shutdown failed: {error}");
            }
        }
    }
}

struct CaptureSample(IMFSample);

// SAFETY: MF 回调和调用 Camera 的采集线程处于同一进程的 MTA。
// 样本由回调增加一次引用，移交给采集线程后才读取内容。
unsafe impl Send for CaptureSample {}

struct SampleReady {
    status: HRESULT,
    flags: i32,
    sample: Option<CaptureSample>,
}

#[implement(IMFSourceReaderCallback)]
struct ReaderCallback {
    samples: SyncSender<SampleReady>,
    flushed: SyncSender<()>,
}

impl IMFSourceReaderCallback_Impl for ReaderCallback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _stream: u32,
        flags: u32,
        _timestamp: i64,
        sample: Ref<IMFSample>,
    ) -> Result<()> {
        let _ = self.samples.try_send(SampleReady {
            status,
            flags: flags as i32,
            sample: sample.cloned().map(CaptureSample),
        });
        Ok(())
    }

    fn OnFlush(&self, _stream: u32) -> Result<()> {
        let _ = self.flushed.try_send(());
        Ok(())
    }

    fn OnEvent(&self, _stream: u32, _event: Ref<IMFMediaEvent>) -> Result<()> {
        Ok(())
    }
}

struct ReaderEvents {
    samples: Receiver<SampleReady>,
    flushed: Receiver<()>,
}

impl ReaderEvents {
    fn attributes() -> Result<(IMFAttributes, Self)> {
        let (sample_tx, samples) = sync_channel(1);
        let (flush_tx, flushed) = sync_channel(1);
        let callback: IMFSourceReaderCallback = ReaderCallback {
            samples: sample_tx,
            flushed: flush_tx,
        }
        .into();
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.unwrap();
            attributes.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
            attributes.SetUINT32(&MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN, 1)?;
            Ok((attributes, Self { samples, flushed }))
        }
    }

    fn wait_for_flush(&self) -> Result<()> {
        // Flush 完成后再清除旧样本，恢复出流时才可重新请求。
        self.flushed
            .recv_timeout(FLUSH_TIMEOUT)
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => HRESULT::from_win32(ERROR_TIMEOUT.0),
                RecvTimeoutError::Disconnected => MF_E_SHUTDOWN,
            })?;
        while self.samples.try_recv().is_ok() {}
        Ok(())
    }
}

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
        color: Cell<YuvColor>,
    },
}

/// MJPEG frames that may fail to decode in a row before the camera counts as lost.
const DECODE_FAILURES: u32 = 30;

impl Camera {
    /// 打开设备。调用线程须通过 [`MfThread`] 初始化 Media Foundation。
    pub fn open(
        dev: &VideoDevice,
        resolution: Option<(u32, u32)>,
        prefer_high_frame_rate: bool,
    ) -> Result<Self> {
        Self::open_preview(dev, resolution, prefer_high_frame_rate, None, &[])
    }

    pub(crate) fn open_preview(
        dev: &VideoDevice,
        resolution: Option<(u32, u32)>,
        prefer_high_frame_rate: bool,
        saved_focus: Option<i32>,
        avoid: &[Format],
    ) -> Result<Self> {
        Self::open_with_format(dev, saved_focus, avoid, |formats| {
            let high = camera::high_frame_rate_for(&dev.link, prefer_high_frame_rate);
            camera::choose_format_with_settings(formats, resolution, high)
        })
    }

    pub(crate) fn open_dynamic(
        dev: &VideoDevice,
        saved_focus: Option<i32>,
        avoid: &[Format],
    ) -> Result<Self> {
        Self::open_with_format(dev, saved_focus, avoid, camera::choose_dynamic_format)
    }

    fn open_with_format(
        dev: &VideoDevice,
        saved_focus: Option<i32>,
        avoid: &[Format],
        choose_format: impl Fn(&[Format]) -> Option<usize>,
    ) -> Result<Self> {
        unsafe {
            // CaptureSample 只允许在同一个 MTA 内传递。
            let mut apartment = APTTYPE::default();
            let mut qualifier = APTTYPEQUALIFIER::default();
            CoGetApartmentType(&mut apartment, &mut qualifier)?;
            if apartment != APTTYPE_MTA {
                return Err(RPC_E_CHANGED_MODE.into());
            }
            // 首帧失败后的重连只走原有 MF 路径，避免坏的静态引脚拖垮预览。
            if avoid.is_empty()
                && let Some(model) = camera::presenter(&dev.link).filter(|p| p.still_trigger)
            {
                match dual::Dual::open(dev, model, &choose_format) {
                    Ok((dual, formats, native)) => {
                        let refused = device_control::start_preview(&dual.source, saved_focus);
                        if !refused.is_empty() {
                            crate::diagnostic!("DirectShow 初始化未支持 {refused:?}");
                        }
                        return Ok(Self {
                            backend: Backend::Dual(Box::new(dual)),
                            formats,
                            native,
                            width: native.width,
                            height: native.height,
                            presenter: Some(model),
                            light: Arc::default(),
                        });
                    }
                    Err(e) => crate::diagnostic!(
                        "{} 独立抓拍引脚不可用，改用 MF 预览取帧 {e}",
                        model.name
                    ),
                }
            }
            let source = ActiveSource {
                media: dev.activate.ActivateObject()?,
                activate: dev.activate.clone(),
            };
            Self::with_source(source, dev, saved_focus, avoid, choose_format)
        }
    }

    unsafe fn with_source(
        source: ActiveSource,
        dev: &VideoDevice,
        saved_focus: Option<i32>,
        avoid: &[Format],
        choose_format: impl Fn(&[Format]) -> Option<usize>,
    ) -> Result<Self> {
        unsafe {
            // 解码器保持默认启用，旧版色彩空间处理器保持关闭。
            let (attributes, events) = ReaderEvents::attributes()?;
            let reader = MFCreateSourceReaderFromMediaSource(&source.media, &attributes)?;

            let natives = native_types(&reader)?;
            let formats: Vec<Format> = natives.iter().map(|(f, _)| *f).collect();
            let selected = camera::negotiate(&formats, avoid, choose_format, |i| {
                let (f, t) = &natives[i];
                let result = reader.SetCurrentMediaType(STREAM, None, t).and_then(|()| {
                    let current = reader.GetCurrentMediaType(STREAM)?;
                    let actual = describe(&current).ok_or(MF_E_INVALIDMEDIATYPE)?;
                    if (f.width, f.height, f.subtype)
                        != (actual.width, actual.height, actual.subtype)
                    {
                        return Err(MF_E_INVALIDMEDIATYPE.into());
                    }
                    if f.subtype == Subtype::Yuy2 {
                        yuy2_layout(&current)?;
                    }
                    Ok(current)
                });
                if let Err(e) = &result {
                    crate::diagnostic!("设备拒绝采集格式 {f:?}，尝试其他档位：{e}");
                }
                result
            })?;
            let (i, current) = selected.ok_or(MF_E_INVALIDMEDIATYPE)?;
            let native = &formats[i];
            let refused = device_control::start_preview(&source.media, saved_focus);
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
                // 已选中原生 YUY2，保留驱动报告的色彩矩阵、范围和步幅。
                let (width, height, stride) = yuy2_layout(&current)?;
                let color = YuvColor::from_media_type(&current, width);
                crate::diagnostic!(
                    "capture output YUY2 {width}x{height}, stride={stride}, color={color:?}; legacy RGB processing disabled; decoders: {}",
                    decoders(&reader)
                );
                (
                    width,
                    height,
                    Output::Yuy2 {
                        stride,
                        color: Cell::new(color),
                    },
                )
            };

            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(STREAM, true)?;
            Ok(Self {
                backend: Backend::Reader(Box::new(Reader {
                    events,
                    reader,
                    source,
                    pending_read: Cell::new(false),
                    waiting_since: Cell::new(None),
                    output,
                    width,
                    height,
                })),
                native: *native,
                formats,
                width,
                height,
                presenter: camera::presenter(&dev.link),
                light: Arc::default(),
            })
        }
    }

    fn controls(&self) -> Result<windows::core::IUnknown> {
        match &self.backend {
            Backend::Reader(r) => r.source.media.cast(),
            Backend::Dual(d) => d.source.cast(),
        }
    }
    pub(crate) fn still_size(&self) -> Option<(u32, u32)> {
        match &self.backend {
            Backend::Dual(d) if d.available() => Some((d.still.width, d.still.height)),
            _ => None,
        }
    }
    pub(crate) fn trigger(&self) -> Result<()> {
        match &self.backend {
            Backend::Dual(d) => d.trigger(),
            _ => Err(MF_E_INVALIDREQUEST.into()),
        }
    }
    pub(crate) fn poll_still(&self) -> Option<Result<crate::storage::Pixels>> {
        match &self.backend {
            Backend::Dual(d) => d.poll(),
            _ => Some(Err(MF_E_INVALIDREQUEST.into())),
        }
    }
    pub fn pause(&self) -> Result<()> {
        match &self.backend {
            Backend::Dual(d) => d.pause(),
            Backend::Reader(r) => r.pause(),
        }
    }
    pub fn resume(&self) -> Result<()> {
        match &self.backend {
            Backend::Dual(d) => d.resume(),
            Backend::Reader(r) => r.resume(),
        }
    }
    pub fn read(&self, out: &mut [u8], cost: Option<&mut Duration>) -> Read {
        match &self.backend {
            Backend::Dual(d) => d.read(out, cost),
            Backend::Reader(r) => r.read(out, cost),
        }
    }
    pub fn set_brightness(&self, step: i32) -> Result<()> {
        device_control::brightness(&self.controls()?, step)
    }

    pub fn read_focus(&self) -> Result<device_control::FocusState> {
        device_control::read_focus(&self.controls()?)
    }

    pub fn set_focus(&self, command: device_control::FocusCommand) -> Result<()> {
        device_control::focus(&self.controls()?, command)
    }

    pub fn set_auto_brightness(&self) -> Result<()> {
        device_control::auto_brightness(&self.controls()?)
    }

    /// 使用 HID 会话同步的展台灯状态。
    pub fn with_light_state(mut self, light: Arc<LightState>) -> Self {
        self.light = light;
        self
    }

    pub(crate) fn light_state(&self) -> &Arc<LightState> {
        &self.light
    }

    pub(crate) fn video_lamp(&self, ensure_on: bool) -> Result<()> {
        if !self
            .presenter
            .is_some_and(|p| p.lamp == camera::Lamp::VideoProperty)
        {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        let on = device_control::sc05_lamp(&self.controls()?, ensure_on)?;
        self.light.update(on, None);
        Ok(())
    }

    pub fn set_picture_mode(&self, mode: PictureMode) -> Result<()> {
        let preset = self
            .presenter
            .and_then(|p| p.text)
            .ok_or(windows::Win32::Foundation::E_INVALIDARG)?;
        device_control::picture_mode(&self.controls()?, preset, mode)
    }

    /// 一帧输出的字节数（自顶向下 BGRA，无填充）。
    pub fn frame_len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}
impl Reader {
    /// 短时间等待下一帧，并写入长度为 [`Camera::frame_len`] 的 `out`。
    pub fn read(&self, out: &mut [u8], convert_time: Option<&mut Duration>) -> Read {
        let since = self.waiting_since.get().unwrap_or_else(Instant::now);
        self.waiting_since.set(Some(since));
        let remaining = FRAME_TIMEOUT.saturating_sub(since.elapsed());
        if remaining.is_zero() {
            crate::diagnostic!("capture produced no frame for {FRAME_TIMEOUT:?}");
            return Read::Lost;
        }
        unsafe {
            // 在收到结果或 Flush 完成之前，保留同一个读请求。
            if !self.pending_read.get() {
                if let Err(error) = self.reader.ReadSample(STREAM, 0, None, None, None, None) {
                    crate::diagnostic!("ReadSample failed: {error}");
                    return Read::Lost;
                }
                self.pending_read.set(true);
            }
            let SampleReady {
                status,
                flags,
                sample,
            } = match self.events.samples.recv_timeout(remaining.min(READ_POLL)) {
                Ok(sample) => sample,
                Err(RecvTimeoutError::Timeout) => return Read::Nothing,
                Err(RecvTimeoutError::Disconnected) => return Read::Lost,
            };
            self.pending_read.set(false);
            if let Err(error) = status.ok() {
                crate::diagnostic!("OnReadSample failed: {error}");
                return Read::Lost;
            }
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) != 0 {
                return Read::Lost;
            }
            if flags
                & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0
                    | MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0)
                != 0
            {
                let compatible = self
                    .reader
                    .GetCurrentMediaType(STREAM)
                    .is_ok_and(|t| self.refresh_output(&t));
                if !compatible {
                    crate::diagnostic!(
                        "capture media type changed; reopening before copying frames"
                    );
                    return Read::Lost;
                }
            }
            let Some(CaptureSample(sample)) = sample else {
                return Read::Nothing;
            };
            let started = convert_time.is_some().then(Instant::now);
            let copied = match &self.output {
                Output::Mjpeg { wic, failed } => self.decode(&sample, wic, failed, out),
                Output::Yuy2 { stride, color } => self.convert(&sample, *stride, color.get(), out),
            };
            if let (Some(convert_time), Some(started)) = (convert_time, started) {
                *convert_time = started.elapsed();
            }
            if copied == Read::Frame {
                self.waiting_since.set(None);
            }
            copied
        }
    }

    /// 确认布局仍匹配缓冲区，并以新媒体类型更新同一布局下的色彩信息。
    unsafe fn refresh_output(&self, t: &IMFMediaType) -> bool {
        unsafe {
            match &self.output {
                Output::Mjpeg { .. } => {
                    t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_MJPG)
                        && t.GetUINT64(&MF_MT_FRAME_SIZE).ok().map(unpack)
                            == Some((self.width, self.height))
                }
                Output::Yuy2 { stride, color } => {
                    if yuy2_layout(t).ok() != Some((self.width, self.height, *stride)) {
                        return false;
                    }
                    color.set(YuvColor::from_media_type(t, self.width));
                    true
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
            // 偶发的损坏帧可跳过，持续解码失败则重新连接。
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

    /// 停止出流，设备继续保持常驻。
    pub fn pause(&self) -> Result<()> {
        unsafe {
            if self.pending_read.get() {
                self.reader.Flush(STREAM)?;
                self.events.wait_for_flush()?;
                self.pending_read.set(false);
            }
            self.reader.SetStreamSelection(STREAM, false)
        }
    }

    pub fn resume(&self) -> Result<()> {
        unsafe { self.reader.SetStreamSelection(STREAM, true)? };
        self.waiting_since.set(Some(Instant::now()));
        Ok(())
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

#[cfg(test)]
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
        if !camera::valid_frame_size(width, height)
            || !width.is_multiple_of(2)
            || stride.unsigned_abs() < row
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
            if let Some(f) = describe(&t).filter(Format::is_usable)
                && (f.subtype != Subtype::Yuy2 || yuy2_layout(&t).is_ok())
            {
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

#[cfg(test)]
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
            let locked = LockedFrame::new(buffer, 12, 2).unwrap();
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

    /// 使用生成的 MJPEG AVI 测试异步回调和 YUY2 转换。
    /// EASICAM_MJPEG_FIXTURE=<path> cargo test --release mjpeg_reader -- --ignored --nocapture
    #[test]
    #[ignore = "requires EASICAM_MJPEG_FIXTURE pointing to an MJPEG AVI"]
    fn mjpeg_reader_decodes_yuy2_without_legacy_rgb_processing() {
        let _mf = MfThread::init().unwrap();
        let path = std::env::var("EASICAM_MJPEG_FIXTURE").expect("MJPEG fixture path");
        let path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let (attributes, events) = ReaderEvents::attributes().unwrap();
            let reader =
                MFCreateSourceReaderFromURL(windows::core::PCWSTR(path.as_ptr()), &attributes)
                    .unwrap();
            let native = reader.GetNativeMediaType(STREAM, 0).unwrap();
            assert_eq!(native.GetGUID(&MF_MT_SUBTYPE).unwrap(), MFVideoFormat_MJPG);
            let (width, height) = unpack(native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap());
            reader.SetCurrentMediaType(STREAM, None, &native).unwrap();
            let current = select_yuy2_output(&reader, width, height).unwrap();
            let (width, height, stride) = yuy2_layout(&current).unwrap();
            let color = YuvColor::from_media_type(&current, width);
            reader
                .ReadSample(STREAM, 0, None, None, None, None)
                .unwrap();
            reader.Flush(STREAM).unwrap();
            events.wait_for_flush().unwrap();
            reader.SetStreamSelection(STREAM, false).unwrap();
            reader.SetStreamSelection(STREAM, true).unwrap();
            let mut out = vec![0; width as usize * height as usize * 4];
            let mut frames = 0;
            let mut conversion_time = Duration::ZERO;
            let mut decode_time = Duration::ZERO;
            for _ in 0..30 {
                let start = Instant::now();
                reader
                    .ReadSample(STREAM, 0, None, None, None, None)
                    .unwrap();
                let SampleReady {
                    status,
                    flags,
                    sample,
                } = events.samples.recv_timeout(FRAME_TIMEOUT).unwrap();
                status.ok().unwrap();
                decode_time += start.elapsed();
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
                    break;
                }
                let Some(CaptureSample(sample)) = sample else {
                    continue;
                };
                let buffer = sample.ConvertToContiguousBuffer().unwrap();
                let locked = LockedFrame::new(buffer, stride, height).unwrap();
                assert!(!locked.start.is_null());
                let src = std::slice::from_raw_parts(locked.start, locked.len);
                let start = Instant::now();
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
