//! 4419 的双引脚路径。只绑定 MF 已选中的同一 USB 实例，两路直连原生格式，
//! 不引入第三方解码器。回调线程只拷贝样本，不在驱动持锁时解码、写盘或调用图。
use super::{FRAME_TIMEOUT, Format, READ_POLL, Read, Subtype, YuvColor, convert_yuy2};
use crate::{
    camera,
    mjpeg::Wic,
    still::{self, Gate},
    storage::Pixels,
};
use std::{
    cell::Cell,
    ffi::c_void,
    mem::ManuallyDrop,
    ptr,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{E_FAIL, E_INVALIDARG, S_OK},
    Media::{
        DirectShow::*,
        MediaFoundation::{
            AM_MEDIA_TYPE, CLSID_CaptureGraphBuilder2, CLSID_FilterGraph, CLSID_SystemDeviceEnum,
            CLSID_VideoInputDeviceCategory, FORMAT_VideoInfo, MEDIASUBTYPE_MJPG, MEDIASUBTYPE_YUY2,
            MEDIATYPE_Video, PIN_CATEGORY_CAPTURE, PIN_CATEGORY_STILL, VIDEOINFOHEADER,
        },
    },
    System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, CreateBindCtx},
};
use windows::core::IUnknown_Vtbl;
use windows::core::{GUID, HRESULT, IUnknown, Interface, Result, implement, interface, w};

// qedit.h 的两个接口未收录在 windows-rs 中。只使用 BufferCB，指针仅在回调期间有效。
const GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);

#[interface("6B652FFF-11FE-4FCE-92AD-0266B5D7C78F")]
unsafe trait ISampleGrabber: IUnknown {
    fn set_one_shot(&self, on: i32) -> HRESULT;
    fn set_media_type(&self, ty: *const AM_MEDIA_TYPE) -> HRESULT;
    fn connected_type(&self, ty: *mut AM_MEDIA_TYPE) -> HRESULT;
    fn set_buffer(&self, on: i32) -> HRESULT;
    fn get_buffer(&self, len: *mut i32, buf: *mut i32) -> HRESULT;
    fn get_sample(&self, sample: *mut *mut c_void) -> HRESULT;
    fn set_callback(&self, cb: *mut c_void, method: i32) -> HRESULT;
}
#[interface("0579154A-2B53-4994-B0D0-E773148EFF85")]
unsafe trait IGrabCallback: IUnknown {
    fn sample(&self, time: f64, sample: *mut c_void) -> HRESULT;
    fn buffer(&self, time: f64, ptr: *const u8, len: i32) -> HRESULT;
}

#[derive(Default)]
struct Latest {
    value: Mutex<Option<Vec<u8>>>,
    ready: Condvar,
}

#[implement(IGrabCallback)]
struct Callback {
    live: Option<Arc<Latest>>,
    photo: Arc<Mutex<Gate>>,
}

impl IGrabCallback_Impl for Callback_Impl {
    unsafe fn sample(&self, _time: f64, _sample: *mut c_void) -> HRESULT {
        S_OK
    }
    unsafe fn buffer(&self, _time: f64, ptr: *const u8, len: i32) -> HRESULT {
        if ptr.is_null() || !(1..=64 * 1024 * 1024).contains(&len) {
            return S_OK;
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        if let Some(live) = &self.live {
            if let Ok(mut slot) = live.value.lock() {
                let v = slot.get_or_insert_with(Vec::new);
                v.clear();
                v.extend_from_slice(data);
                live.ready.notify_one();
            }
        } else if let Ok(mut gate) = self.photo.lock() {
            gate.receive(Instant::now(), data);
        }
        S_OK
    }
}

fn create<T: Interface>(id: &GUID) -> Result<T> {
    unsafe { CoCreateInstance(id, None, CLSCTX_INPROC_SERVER) }
}

/// DirectShow 设备名和 MF 路径的接口类 GUID 可以不同。不能凭名称或 PID 配对。
fn source(link: &str) -> Result<IBaseFilter> {
    let instance = crate::layout::device_instance(link);
    if !instance.starts_with("usb#") || instance.split('#').count() < 3 {
        return Err(E_INVALIDARG.into());
    }
    unsafe {
        let devices: ICreateDevEnum = create(&CLSID_SystemDeviceEnum)?;
        let mut all = None;
        devices.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut all, 0)?;
        let all = all.ok_or(E_FAIL)?;
        let context = CreateBindCtx(0)?;
        let mut slot = [None];
        while all.Next(&mut slot, None) == S_OK {
            let Some(m) = slot[0].take() else { break };
            let Ok(name) = m.GetDisplayName(&context, None) else {
                continue;
            };
            let text = name.to_string().unwrap_or_default().to_ascii_lowercase();
            CoTaskMemFree(Some(name.0.cast()));
            if let Some(path) = text.strip_prefix("@device:pnp:")
                && crate::layout::device_instance(path) == instance
            {
                return m.BindToObject(&context, None);
            }
        }
    }
    Err(E_FAIL.into())
}

/// IAMStreamConfig 返回的媒体类型及其嵌套分配均归调用者释放。
struct Media(*mut AM_MEDIA_TYPE);
impl Drop for Media {
    fn drop(&mut self) {
        unsafe {
            let ty = &mut *self.0;
            CoTaskMemFree(Some(ty.pbFormat.cast()));
            ManuallyDrop::drop(&mut ty.pUnk);
            CoTaskMemFree(Some(self.0.cast()));
        }
    }
}
unsafe fn describe(ty: &AM_MEDIA_TYPE) -> Option<Format> {
    if ty.majortype != MEDIATYPE_Video
        || ty.formattype != FORMAT_VideoInfo
        || ty.pbFormat.is_null()
        || ty.cbFormat < size_of::<VIDEOINFOHEADER>() as u32
    {
        return None;
    }
    let subtype = if ty.subtype == MEDIASUBTYPE_MJPG {
        Subtype::Mjpeg
    } else if ty.subtype == MEDIASUBTYPE_YUY2 {
        Subtype::Yuy2
    } else {
        return None;
    };
    let info = unsafe { ty.pbFormat.cast::<VIDEOINFOHEADER>().read_unaligned() };
    let f = Format {
        width: info.bmiHeader.biWidth.try_into().ok()?,
        height: info.bmiHeader.biHeight.unsigned_abs(),
        subtype,
        fps_num: 10_000_000,
        fps_den: info.AvgTimePerFrame.try_into().unwrap_or(0),
    };
    (f.is_usable() && u64::from(f.width) * u64::from(f.height) <= 1 << 24).then_some(f)
}

fn types(cfg: &IAMStreamConfig) -> Result<(Vec<Format>, Vec<Media>)> {
    let mut pairs = Vec::new();
    // 只接收驱动成功返回、由 COM 分配的媒体类型。
    let mut add = |p: *mut AM_MEDIA_TYPE| {
        if !p.is_null() {
            let media = Media(p);
            if let Some(f) = unsafe { describe(&*p) } {
                pairs.push((f, media));
            }
        }
    };
    unsafe {
        let (mut count, mut size) = (0, 0);
        if cfg.GetNumberOfCapabilities(&mut count, &mut size).is_ok()
            && (1..=1024).contains(&count)
            && (1..=65536).contains(&size)
        {
            let mut caps = vec![0u8; size as usize];
            for i in 0..count {
                let mut p = ptr::null_mut();
                if cfg.GetStreamCaps(i, &mut p, caps.as_mut_ptr()).is_ok() {
                    add(p);
                }
            }
        }
        if let Ok(p) = cfg.GetFormat() {
            add(p);
        }
    }
    if pairs.is_empty() {
        return Err(E_FAIL.into());
    }
    Ok(pairs.into_iter().unzip())
}

struct Tap {
    grab: ISampleGrabber,
    _callback: IGrabCallback,
}
impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            let _ = self.grab.set_callback(ptr::null_mut(), 1);
        }
    }
}

fn connect(
    graph: &IGraphBuilder,
    builder: &ICaptureGraphBuilder2,
    pin: &IPin,
    media: &Media,
    cb: Callback,
) -> Result<Tap> {
    unsafe {
        let filter: IBaseFilter = create(&GRABBER)?;
        let sink: IBaseFilter = create(&NULL_RENDERER)?;
        let grab: ISampleGrabber = filter.cast()?;
        let still = cb.live.is_none();
        graph.AddFilter(&filter, if still { w!("Photo") } else { w!("Preview") })?;
        graph.AddFilter(
            &sink,
            if still {
                w!("PhotoSink")
            } else {
                w!("PreviewSink")
            },
        )?;
        let input = builder.FindPin(&filter, PINDIR_INPUT, None, None, true, 0)?;
        let output = builder.FindPin(&filter, PINDIR_OUTPUT, None, None, true, 0)?;
        let end = builder.FindPin(&sink, PINDIR_INPUT, None, None, true, 0)?;
        graph.ConnectDirect(pin, &input, Some(media.0))?;
        graph.ConnectDirect(&output, &end, None)?;
        let mut actual = AM_MEDIA_TYPE::default();
        pin.ConnectionMediaType(&mut actual)?;
        let layout = |f: Format| (f.subtype, f.width, f.height);
        let valid = describe(&actual).map(layout) == describe(&*media.0).map(layout);
        CoTaskMemFree(Some(actual.pbFormat.cast()));
        ManuallyDrop::drop(&mut actual.pUnk);
        if !valid {
            return Err(E_FAIL.into());
        }
        let callback: IGrabCallback = cb.into();
        grab.set_buffer(0).ok()?;
        grab.set_callback(callback.as_raw(), 1).ok()?;
        Ok(Tap {
            grab,
            _callback: callback,
        })
    }
}

struct Trigger(IAMVideoControl, IPin);
// 安全性：只允许在采集线程和下方专用线程之间传递，两者都在进程的同一个 MTA。
unsafe impl Send for Trigger {}

/// 有驱动会在 SetMode 内同步回调或一直等待。单独执行，采集线程继续轮询超时。
fn trigger_worker(gate: Arc<Mutex<Gate>>) -> Result<std::sync::mpsc::SyncSender<Trigger>> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let (ready, started) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("still-trigger".into())
        .spawn(move || {
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return;
            }
            let _ = ready.send(());
            for Trigger(video, pin) in rx {
                if !gate.lock().unwrap().begin(Instant::now()) {
                    continue;
                }
                let result = unsafe { video.SetMode(&pin, VideoControlFlag_Trigger.0) };
                gate.lock().unwrap().complete(result.is_ok());
                if let Err(error) = result {
                    crate::diagnostic!("高清触发失败 {error}");
                }
            }
            unsafe {
                CoUninitialize();
            }
        })
        .map_err(|_| E_FAIL)?;
    started.recv().map_err(|_| E_FAIL)?;
    Ok(tx)
}

pub(super) struct Dual {
    trigger_tx: std::sync::mpsc::SyncSender<Trigger>,
    run: IMediaControl,
    _preview: Tap,
    _photo: Tap,
    video: IAMVideoControl,
    still_pin: IPin,
    pub source: IBaseFilter,
    live: Arc<Latest>,
    photo: Arc<Mutex<Gate>>,
    wic: Wic,
    preview: Format,
    pub still: Format,
    last: Cell<Instant>,
}

impl Dual {
    pub fn open(
        dev: &super::VideoDevice,
        model: &camera::Presenter,
        choose: impl Fn(&[Format]) -> Option<usize>,
    ) -> Result<(Self, Vec<Format>, Format)> {
        unsafe {
            let source = source(&dev.link)?;
            let video: IAMVideoControl = source.cast()?;
            let graph: IGraphBuilder = create(&CLSID_FilterGraph)?;
            let builder: ICaptureGraphBuilder2 = create(&CLSID_CaptureGraphBuilder2)?;
            builder.SetFiltergraph(&graph)?;
            graph.AddFilter(&source, w!("Presenter"))?;
            let find = |category: &GUID| {
                builder.FindPin(
                    &source,
                    PINDIR_OUTPUT,
                    Some(category),
                    Some(&MEDIATYPE_Video),
                    true,
                    0,
                )
            };
            let still_pin = find(&PIN_CATEGORY_STILL)?;
            let preview_pin = find(&PIN_CATEGORY_CAPTURE)?;
            let cfg: IAMStreamConfig = preview_pin.cast()?;
            let (formats, media) = types(&cfg)?;
            let (i, ()) = camera::negotiate(&formats, &[], choose, |i| cfg.SetFormat(media[i].0))?
                .ok_or(E_FAIL)?;
            let preview = formats[i];
            let cfg: IAMStreamConfig = still_pin.cast()?;
            let (photos, photo_types) = types(&cfg)?;
            let (j, ()) = camera::negotiate(
                &photos,
                &[],
                |list| still::choose(model, list),
                |j| cfg.SetFormat(photo_types[j].0),
            )?
            .ok_or(E_FAIL)?;
            let still = photos[j];
            if u64::from(still.width) * u64::from(still.height)
                < u64::from(preview.width) * u64::from(preview.height)
            {
                return Err(E_INVALIDARG.into());
            }
            let live = Arc::new(Latest::default());
            let photo = Arc::new(Mutex::new(Gate::default()));
            let tap = |live| Callback {
                live,
                photo: photo.clone(),
            };
            let _preview = connect(
                &graph,
                &builder,
                &preview_pin,
                &media[i],
                tap(Some(live.clone())),
            )?;
            let _photo = connect(&graph, &builder, &still_pin, &photo_types[j], tap(None))?;
            let run = graph.cast()?;
            crate::diagnostic!(
                "{} DirectShow 预览 {preview:?} 独立抓拍 {still:?}",
                model.name
            );
            Ok((
                Self {
                    trigger_tx: trigger_worker(photo.clone())?,
                    run,
                    _preview,
                    _photo,
                    video,
                    still_pin,
                    source,
                    live,
                    photo,
                    wic: Wic::new()?,
                    preview,
                    still,
                    last: Cell::new(Instant::now()),
                },
                formats,
                preview,
            ))
        }
    }
    pub fn pause(&self) -> Result<()> {
        unsafe {
            self.run.Stop()?;
        }
        self.live.value.lock().unwrap().take();
        let mut gate = self.photo.lock().unwrap();
        if !matches!(*gate, Gate::Idle) {
            *gate = Gate::Disabled;
        }
        Ok(())
    }
    pub fn resume(&self) -> Result<()> {
        self.last.set(Instant::now());
        unsafe { self.run.Run() }
    }
    pub fn trigger(&self) -> Result<()> {
        if !self.photo.lock().unwrap().arm(Instant::now()) {
            return Err(E_FAIL.into());
        }
        if self
            .trigger_tx
            .try_send(Trigger(self.video.clone(), self.still_pin.clone()))
            .is_err()
        {
            *self.photo.lock().unwrap() = Gate::Disabled;
            return Err(E_FAIL.into());
        }
        Ok(())
    }
    pub fn available(&self) -> bool {
        !matches!(*self.photo.lock().unwrap(), Gate::Disabled)
    }
    pub fn poll(&self) -> Option<Result<Pixels>> {
        let bytes = {
            let mut gate = self.photo.lock().unwrap();
            let Some(bytes) = gate.poll(Instant::now()) else {
                if matches!(*gate, Gate::Disabled) {
                    // 有些固件在拍照期间停发预览。给它完整的恢复窗口，先交付快门备份。
                    self.last.set(Instant::now());
                    return Some(Err(E_FAIL.into()));
                }
                return None;
            };
            bytes
        };
        self.last.set(Instant::now());
        let (width, height) = (self.still.width, self.still.height);
        let mut data = vec![0; width as usize * height as usize * 4];
        Some(if self.decode(self.still, &bytes, &mut data) {
            Ok(Pixels {
                width,
                height,
                data,
            })
        } else {
            Err(E_INVALIDARG.into())
        })
    }
    fn decode(&self, f: Format, src: &[u8], out: &mut [u8]) -> bool {
        match f.subtype {
            Subtype::Mjpeg => self
                .wic
                .decode(src, f.width, f.height, out)
                .unwrap_or(false),
            Subtype::Yuy2 => {
                let stride = src.len() / f.height as usize;
                if !src.len().is_multiple_of(f.height as usize)
                    || stride < f.width as usize * 2
                    || stride > f.width as usize * 2 + 4096
                {
                    return false;
                }
                convert_yuy2(
                    src,
                    0,
                    stride as i32,
                    f.width as usize,
                    f.height as usize,
                    YuvColor {
                        bt709: f.width >= 1280,
                        full_range: false,
                    },
                    out,
                )
            }
            Subtype::Other => false,
        }
    }
    pub fn read(&self, out: &mut [u8], cost: Option<&mut Duration>) -> Read {
        let bytes = {
            let mut slot = self.live.value.lock().unwrap();
            if slot.is_none() {
                slot = self.live.ready.wait_timeout(slot, READ_POLL).unwrap().0;
            }
            slot.take()
        };
        if let Some(bytes) = bytes {
            let t = Instant::now();
            let ok = self.decode(self.preview, &bytes, out);
            if let Some(cost) = cost {
                *cost = t.elapsed();
            }
            if ok {
                self.last.set(Instant::now());
                return Read::Frame;
            }
        }
        let timeout = if matches!(
            *self.photo.lock().unwrap(),
            Gate::Queued(_) | Gate::Armed { .. }
        ) {
            still::TIMEOUT + FRAME_TIMEOUT
        } else {
            FRAME_TIMEOUT
        };
        if self.last.get().elapsed() >= timeout {
            Read::Lost
        } else {
            Read::Nothing
        }
    }
}
impl Drop for Dual {
    fn drop(&mut self) {
        unsafe {
            let _ = self.run.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_com_callbacks_take_only_the_first_triggered_photo() {
        let photo = Arc::new(Mutex::new(Gate::default()));
        let live = Arc::new(Latest::default());
        let cb = |live| -> IGrabCallback {
            Callback {
                live,
                photo: photo.clone(),
            }
            .into()
        };
        let preview = cb(Some(live.clone()));
        let still = cb(None);
        let push = |target: &IGrabCallback, value: u8| unsafe {
            assert_eq!(target.buffer(0., &value, 1), S_OK);
        };
        push(&still, 1);
        assert!(photo.lock().unwrap().arm(Instant::now()));
        assert!(photo.lock().unwrap().begin(Instant::now()));
        photo.lock().unwrap().complete(true);
        push(&preview, 2);
        push(&still, 3);
        push(&still, 4);
        push(&preview, 5);
        assert_eq!(photo.lock().unwrap().poll(Instant::now()), Some(vec![3]));
        assert_eq!(live.value.lock().unwrap().take(), Some(vec![5]));
    }

    #[test]
    fn system_sample_grabber_accepts_our_callback() -> Result<()> {
        let _mf = super::super::MfThread::init()?;
        let grab: ISampleGrabber = create(&GRABBER)?;
        let _sink: IBaseFilter = create(&NULL_RENDERER)?;
        let cb: IGrabCallback = Callback {
            live: None,
            photo: Arc::default(),
        }
        .into();
        unsafe {
            grab.set_buffer(0).ok()?;
            grab.set_callback(cb.as_raw(), 1).ok()?;
            grab.set_callback(ptr::null_mut(), 1).ok()?;
        }
        Ok(())
    }

    #[test]
    fn still_pin_accepts_no_frame_rate_but_rejects_bad_headers() {
        let mut info = VIDEOINFOHEADER::default();
        info.bmiHeader.biWidth = 4208;
        info.bmiHeader.biHeight = 3120;
        let mut mt = AM_MEDIA_TYPE {
            majortype: MEDIATYPE_Video,
            subtype: MEDIASUBTYPE_MJPG,
            formattype: FORMAT_VideoInfo,
            cbFormat: size_of::<VIDEOINFOHEADER>() as u32,
            pbFormat: ptr::from_mut(&mut info).cast(),
            ..Default::default()
        };
        let fmt = unsafe { describe(&mt) }.unwrap();
        assert_eq!((fmt.width, fmt.height, fmt.fps_den), (4208, 3120, 0));
        mt.cbFormat -= 1;
        assert!(unsafe { describe(&mt) }.is_none());
    }
}
