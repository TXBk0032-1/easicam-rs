//! Presenter window and renderer (design doc §4.3).
//!
//! One UI thread owns the window, the renderer and the message loop. The renderer is
//! Direct2D on a D3D11 flip swap chain, falling back to WARP and then to GDI
//! `StretchDIBits` (Zhaoxin integrated graphics). `EASICAM_RENDERER=warp|gdi` forces a
//! fallback for field testing.
//!
//! Frames arrive through [`Shared::frame`]: the capture thread stores the newest frame
//! and posts [`WM_APP_FRAME`]; the UI thread takes it, draws it, and sends the frame it
//! replaces back through the recycle channel to the capture thread's pool.
//!
//! Closing the window posts [`Event::Hide`]; the window is only destroyed on quit.
//! Removal of the open camera (`WM_DEVICECHANGE`) posts [`Event::DeviceLost`] with the
//! activation's epoch; arrival of a presenter posts [`Event::RetryTimer`] so a
//! backoff ends as soon as the device is plugged back in.

use crate::camera;
use crate::canvas::{Canvas, Color, Rect};
use crate::layout;
use crate::platform::DeviceCommand;
use crate::render_canvas::{D2dCanvas, GdiCanvas};
use crate::resident::Msg;
use crate::session::{Area, Instance, Point, Session, Source, Stroke, ViewTransform};
use crate::state::Event;
use crate::storage::{Pixels, Recovery, SavedPhoto, Store};
use crate::ui::{Command, Mode, Model};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GMMP_USE_DISPLAY_POINTS, GetMouseMovePointsEx, MOUSEMOVEPOINT, ReleaseCapture, SetCapture,
};
use windows::Win32::UI::Input::Pointer::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, Interface, Result, w};
use windows_numerics::Matrix3x2;

pub const WM_APP_SHOW: u32 = WM_APP + 1;
pub const WM_APP_HIDE: u32 = WM_APP + 2;
pub const WM_APP_FRAME: u32 = WM_APP + 3;
pub const WM_APP_QUIT: u32 = WM_APP + 4;
pub const WM_APP_DEVICE: u32 = WM_APP + 5;
const WM_APP_WORK: u32 = WM_APP + 6;
const WM_APP_KEYS: u32 = WM_APP + 7;
const UI_TIMER: usize = 1;
const TOAST_TIMER: usize = 2;
const PANEL_TIMER: usize = 3;
/// One repaint after a predicted pen tip goes stale, so an overshoot never stays.
const TIP_TIMER: usize = 4;
/// Pen prediction (see `ink_predict`): 12 ms past the last sample, at most
/// 12 DIP, and none once no sample has come for 12 ms (the pen stopped).
const PREDICT_AHEAD_MS: f64 = 12.0;
const PREDICT_STALE: Duration = Duration::from_millis(12);
const PREDICT_MAX: f32 = 12.0;
/// How far smoothed ink may stray from its true curve, in pixels; Direct2D
/// flattens curves to the same tolerance.
const INK_TOLERANCE: f32 = 0.25;

/// Interface class of Media Foundation video capture devices.
const KSCATEGORY_VIDEO_CAMERA: GUID = GUID::from_u128(0xe5323777_f976_4f5b_9b55_b94699c46e44);

/// One top-down BGRA frame.
#[derive(Clone)]
pub struct Frame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
pub struct Shared {
    pub frame: Mutex<Option<Frame>>,
    pub link: Mutex<Option<(String, u32)>>,
    pub controls: Mutex<Option<Sender<DeviceCommand>>>,
    pub devices: Mutex<Vec<(String, String)>>,
    pub formats: Mutex<Vec<(u32, u32)>>,
    pub status: Mutex<String>,
    /// Lamp state: written by the capture thread's lamp commands and by the HID
    /// session from the device's reports.
    pub light: Arc<crate::device_control::LightState>,
}
#[derive(Clone, Copy)]
pub struct ViewHandle(isize);
impl ViewHandle {
    pub fn post(&self, msg: u32) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.0 as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}
pub struct View {
    handle: ViewHandle,
    thread: Option<JoinHandle<()>>,
}
impl View {
    pub fn spawn(
        inbox: Sender<Msg>,
        shared: Arc<Shared>,
        recycle: Sender<Vec<u8>>,
    ) -> io::Result<Self> {
        let (tx, rx) = channel();
        let thread = thread::spawn(move || ui_main(inbox, shared, recycle, tx));
        match rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                handle: ViewHandle(hwnd),
                thread: Some(thread),
            }),
            Ok(Err(e)) => Err(io::Error::other(format!("create window: {e}"))),
            Err(_) => Err(io::Error::other("UI thread exited")),
        }
    }
    pub fn handle(&self) -> ViewHandle {
        self.handle
    }
}
impl Drop for View {
    fn drop(&mut self) {
        self.handle.post(WM_APP_QUIT);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SavedSession {
    session: Session,
    photos: Vec<SavedPhoto>,
}
enum Job {
    Save(u64, Pixels, u8, bool, bool),
    Import(u64, PathBuf),
    Load(u64, SavedPhoto),
    Thumbnail(u64, SavedPhoto),
    Delete(u64, u64),
    Export(u64, PathBuf, PathBuf),
    Send(u64, Vec<PathBuf>),
    CheckWhiteboard(u64),
    Snapshot(SavedSession),
    Finish,
    Quit,
}
enum WorkResult {
    /// Generation, whether it came from the camera (not an import), result.
    Photo(u64, bool, io::Result<(SavedPhoto, Frame)>),
    Loaded(u64, u64, io::Result<Frame>),
    Thumbnail(u64, u64, io::Result<Frame>),
    Deleted(u64, u64, io::Result<bool>),
    Notice(u64, String),
    WhiteboardReady(u64, io::Result<()>),
}
struct Worker {
    tx: Sender<Job>,
    rx: std::sync::mpsc::Receiver<WorkResult>,
    pending: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn spawn(store: Store, view: ViewHandle) -> Self {
        let (tx, rx) = channel();
        let (out, results) = channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let p = pending.clone();
        let thread = thread::spawn(move || {
            for job in rx {
                let mut heavy = true;
                let result = match job {
                    Job::Save(generation, pixels, turns, mirror, send) => {
                        let photo = store.save_photo(pixels, turns, mirror).and_then(|photo| {
                            let image = Store::load_pixels(&photo.path)?;
                            Ok((
                                photo,
                                Frame {
                                    data: image.data,
                                    width: image.width,
                                    height: image.height,
                                },
                            ))
                        });
                        if send {
                            if let Ok((saved, _)) = &photo {
                                let _ = out.send(WorkResult::Photo(
                                    generation,
                                    true,
                                    photo
                                        .as_ref()
                                        .map(|(p, f)| (p.clone(), f.clone()))
                                        .map_err(|e| io::Error::other(e.to_string())),
                                ));
                                view.post(WM_APP_WORK);
                                let notice = match crate::whiteboard::send(&[saved.path.clone()]) {
                                    Ok(()) => "已发送到希沃白板".into(),
                                    Err(e) => format!("照片已保存，发送失败：{e}"),
                                };
                                Some(WorkResult::Notice(generation, notice))
                            } else {
                                Some(WorkResult::Photo(generation, true, photo))
                            }
                        } else {
                            Some(WorkResult::Photo(generation, true, photo))
                        }
                    }
                    Job::Import(generation, path) => Some(WorkResult::Photo(
                        generation,
                        false,
                        store.import_photo(&path).and_then(|photo| {
                            let p = Store::load_pixels(&photo.path)?;
                            Ok((
                                photo,
                                Frame {
                                    data: p.data,
                                    width: p.width,
                                    height: p.height,
                                },
                            ))
                        }),
                    )),
                    Job::Load(generation, photo) => Some(WorkResult::Loaded(
                        generation,
                        photo.id,
                        Store::load_pixels(&photo.path).map(|p| Frame {
                            data: p.data,
                            width: p.width,
                            height: p.height,
                        }),
                    )),
                    Job::Thumbnail(generation, photo) => Some(WorkResult::Thumbnail(
                        generation,
                        photo.id,
                        Store::load_thumbnail(&photo.path, 160, 160).map(|p| Frame {
                            data: p.data,
                            width: p.width,
                            height: p.height,
                        }),
                    )),
                    Job::Delete(generation, id) => {
                        Some(WorkResult::Deleted(generation, id, store.delete_photo(id)))
                    }
                    Job::Export(generation, from, to) => Some(WorkResult::Notice(
                        generation,
                        match std::fs::copy(from, to) {
                            Ok(_) => "照片已导出".into(),
                            Err(e) => format!("导出失败：{e}"),
                        },
                    )),
                    Job::Send(generation, paths) => Some(WorkResult::Notice(
                        generation,
                        match crate::whiteboard::send(&paths) {
                            Ok(()) => "已发送到希沃白板".into(),
                            Err(e) => format!("发送失败：{e}"),
                        },
                    )),
                    Job::CheckWhiteboard(generation) => Some(WorkResult::WhiteboardReady(
                        generation,
                        crate::whiteboard::check_available(),
                    )),
                    Job::Snapshot(saved) => {
                        if let Err(e) = store.save_recovery(&saved) {
                            crate::diagnostic!("recovery: {e}");
                        }
                        None
                    }
                    Job::Finish => {
                        heavy = false;
                        if let Err(e) = store.finish_session() {
                            crate::diagnostic!("finish: {e}");
                        }
                        None
                    }
                    Job::Quit => break,
                };
                if heavy {
                    p.fetch_sub(1, Ordering::Relaxed);
                }
                if let Some(r) = result {
                    let _ = out.send(r);
                    view.post(WM_APP_WORK);
                }
            }
        });
        Self {
            tx,
            rx: results,
            pending,
            thread: Some(thread),
        }
    }
    fn submit(&self, job: Job) -> bool {
        if self.pending.load(Ordering::Relaxed) >= 3 {
            return false;
        }
        self.pending.fetch_add(1, Ordering::Relaxed);
        if self.tx.send(job).is_err() {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.tx.send(Job::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
struct Contact {
    start: Point,
    point: Point,
    at: Instant,
    cell: u64,
    overlay: bool,
}
struct Ui {
    handle: ViewHandle,
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    recycle: Sender<Vec<u8>>,
    renderer: Renderer,
    current: Option<Frame>,
    visible: bool,
    model: Model,
    session: Session,
    store: Store,
    worker: Worker,
    photos: Vec<SavedPhoto>,
    images: BTreeMap<u64, Frame>,
    thumbnails: BTreeMap<u64, Frame>,
    loading: BTreeSet<u64>,
    loading_thumbnails: BTreeSet<u64>,
    failed_images: BTreeSet<u64>,
    camera_keys: Option<(String, crate::device_keys::KeyReceiver)>,
    generation: u64,
    initial_recovery: Option<Recovery<SavedSession>>,
    contacts: BTreeMap<u32, Contact>,
    drag: Option<(u64, Area, bool)>,
    pinch: Option<(f32, f32, Point)>,
    /// Recent window positions of the pen stroke being drawn, for predicting
    /// where its tip is by the time the frame shows.
    tip: crate::ink_predict::Predictor,
    /// When the last pen sample arrived, to stop predicting once the pen rests.
    tip_arrival: Option<Instant>,
    /// Device time (ms) of the input sample being handled.
    input_ms: f64,
    /// A camera frame arrived since the last render and must be uploaded.
    upload: bool,
    dirty: bool,
    last_snapshot: Instant,
    countdown: Option<(Instant, u8)>,
    /// When the visible window last started without any SC06 (NoCameraPromote timer).
    no_camera_since: Option<Instant>,
    /// 画面锁定: keep showing the current live frame.
    frozen: bool,
    /// Camera settings last sent, shown by the forms. Kept here because the
    /// Model is rebuilt whenever the window hides.
    auto_brightness: bool,
    picture: crate::ui::PictureKind,
    focus_auto: bool,
}
thread_local! {static UI:RefCell<Option<Ui>>=const{RefCell::new(None)};}
struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
fn with_ui(f: impl FnOnce(&mut Ui)) {
    UI.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(ui) = g.as_mut() {
                f(ui);
            }
        }
    });
}
fn ui_main(
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    recycle: Sender<Vec<u8>>,
    ready: Sender<Result<isize>>,
) {
    // The native folder dialog runs in the UI thread's STA.
    let _com = match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() } {
        Ok(()) => ComApartment,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let hwnd = match unsafe { create_window() } {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let store = match Store::open() {
        Ok(s) => s,
        Err(e) => {
            unsafe {
                message(hwnd, &format!("无法打开照片存储：{e}"));
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready.send(Err(E_FAIL.into()));
            return;
        }
    };
    let recovery = store
        .load_recovery_record::<SavedSession>()
        .unwrap_or_else(|e| {
            crate::diagnostic!("recovery ignored: {e}");
            None
        });
    let settings = store.settings();
    let mut model = Model::new(crate::theme::Metrics::scaled(unsafe {
        GetDpiForWindow(hwnd)
    }));
    model.storage_path = settings.photo_dir.display().to_string();
    model.retention_enabled = settings.retention_days.is_some();
    model.retention_days = settings.retention_days.unwrap_or(180).min(u16::MAX as u32) as u16;
    model.prefer_high_frame_rate = settings.prefer_high_frame_rate;
    let (w, h) = client_size(hwnd);
    model.resize(w as f32, h as f32);
    let renderer = Renderer::Gdi;
    let worker = Worker::spawn(store.clone(), ViewHandle(hwnd.0 as isize));
    UI.with(|c| {
        *c.borrow_mut() = Some(Ui {
            handle: ViewHandle(hwnd.0 as isize),
            inbox,
            shared,
            recycle,
            renderer,
            current: None,
            visible: false,
            model,
            session: Session::new(),
            store,
            worker,
            photos: vec![],
            images: BTreeMap::new(),
            thumbnails: BTreeMap::new(),
            loading: BTreeSet::new(),
            loading_thumbnails: BTreeSet::new(),
            failed_images: BTreeSet::new(),
            camera_keys: None,
            generation: 1,
            initial_recovery: recovery,
            contacts: BTreeMap::new(),
            drag: None,
            pinch: None,
            tip: Default::default(),
            tip_arrival: None,
            input_ms: 0.0,
            upload: false,
            dirty: false,
            last_snapshot: Instant::now(),
            countdown: None,
            no_camera_since: None,
            frozen: false,
            auto_brightness: true,
            picture: crate::ui::PictureKind::Image,
            focus_auto: true,
        })
    });
    let notify = unsafe { register_device_notification(hwnd) };
    let _ = ready.send(Ok(hwnd.0 as isize));
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if let Ok(n) = notify {
            let _ = UnregisterDeviceNotification(n);
        }
    }
    UI.with(|c| c.borrow_mut().take());
}
unsafe fn create_window() -> Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // RT_GROUP_ICON 1, embedded by build.rs.
            hIcon: app_icon(instance, SM_CXICON),
            hIconSm: app_icon(instance, SM_CXSMICON),
            hbrBackground: CreateSolidBrush(gdi_color(crate::theme::VIDEO_BG)),
            lpszClassName: w!("EasiCamPresenter"),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EasiCamPresenter"),
            w!("视频展台"),
            WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
            100,
            100,
            1280,
            760,
            None,
            None,
            Some(instance),
            None,
        )
    }
}
/// A borderless presenter covers the monitor including the taskbar area.
unsafe fn cover_monitor(hwnd: HWND) {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcMonitor;
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_NOACTIVATE,
            );
        }
    }
}
unsafe fn register_device_notification(hwnd: HWND) -> Result<HDEVNOTIFY> {
    unsafe {
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            ..Default::default()
        };
        RegisterDeviceNotificationW(
            HANDLE(hwnd.0),
            &filter as *const _ as *const _,
            DEVICE_NOTIFY_WINDOW_HANDLE | DEVICE_NOTIFY_ALL_INTERFACE_CLASSES,
        )
    }
}
unsafe fn message(hwnd: HWND, text: &str) {
    unsafe {
        let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        MessageBoxW(
            Some(hwnd),
            windows::core::PCWSTR(text.as_ptr()),
            w!("视频展台"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE => {
                with_ui(|ui| ui.send(Event::Hide));
                LRESULT(0)
            }
            WM_APP_SHOW => {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                cover_monitor(hwnd);
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                with_ui(|ui| ui.show(hwnd));
                LRESULT(0)
            }
            WM_APP_HIDE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
                with_ui(|ui| ui.hidden(hwnd));
                LRESULT(0)
            }
            WM_APP_FRAME => {
                with_ui(|ui| ui.take_frame(hwnd));
                LRESULT(0)
            }
            WM_APP_DEVICE => {
                with_ui(|ui| {
                    ui.device_status();
                    ui.invalidate(hwnd);
                });
                LRESULT(0)
            }
            WM_APP_WORK => {
                with_ui(|ui| ui.work_results(hwnd));
                LRESULT(0)
            }
            WM_APP_KEYS => {
                with_ui(|ui| ui.physical_keys(hwnd));
                LRESULT(0)
            }
            WM_APP_QUIT => {
                with_ui(|ui| {
                    if ui.visible {
                        ui.hidden(hwnd);
                    }
                });
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_SIZE => {
                if wp.0 as u32 != SIZE_MINIMIZED {
                    with_ui(|ui| ui.resize(hwnd));
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                cover_monitor(hwnd);
                with_ui(|ui| {
                    ui.model.metrics = crate::theme::Metrics::scaled((wp.0 & 0xffff) as u32);
                    ui.resize(hwnd);
                });
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                if !IsIconic(hwnd).as_bool() {
                    cover_monitor(hwnd);
                    with_ui(|ui| ui.resize(hwnd));
                }
                LRESULT(0)
            }
            WM_PAINT => {
                // Wait until the swap chain takes a frame without queueing, then
                // handle the input that arrived meanwhile: the frame drawn next
                // carries the newest pen points.
                with_ui(|ui| ui.wait_frame());
                pump_input(hwnd);
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with_ui(|ui| ui.paint(hwnd, hdc));
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE => {
                // Windows synthesizes mouse messages for touch; WM_POINTER owns those contacts.
                let touch = (GetMessageExtraInfo().0 as usize & 0xffffff00) == 0xff515700;
                if !touch {
                    let p = Point {
                        x: lp.0 as i16 as f32,
                        y: (lp.0 >> 16) as i16 as f32,
                    };
                    with_ui(|ui| match msg {
                        WM_LBUTTONDOWN => {
                            SetCapture(hwnd);
                            mouse_trail(hwnd, lp, false);
                            ui.input_ms = GetMessageTime() as u32 as f64;
                            ui.pointer_down(hwnd, 0, p);
                        }
                        WM_LBUTTONUP => {
                            ui.pointer_up(hwnd, 0, p);
                            let _ = ReleaseCapture();
                        }
                        // While a button is down, replay the moves Windows merged.
                        _ if ui.contacts.contains_key(&0) => {
                            for (p, ms) in mouse_trail(hwnd, lp, true) {
                                ui.input_ms = ms;
                                ui.pointer_move(hwnd, 0, p);
                            }
                        }
                        _ => ui.pointer_move(hwnd, 0, p),
                    });
                }
                LRESULT(0)
            }
            WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP => {
                let id = (wp.0 & 0xffff) as u32;
                let mut info = POINTER_INFO::default();
                if GetPointerInfo(id, &mut info).is_ok() {
                    let client = |mut pos: POINT| {
                        let _ = ScreenToClient(hwnd, &mut pos);
                        Point {
                            x: pos.x as f32,
                            y: pos.y as f32,
                        }
                    };
                    // An update carries the samples merged into it; replay them
                    // oldest first so fast strokes keep their shape.
                    let mut points = Vec::new();
                    if msg == WM_POINTERUPDATE && info.historyCount > 1 {
                        let mut count = info.historyCount.min(256);
                        let mut history = vec![POINTER_INFO::default(); count as usize];
                        if GetPointerInfoHistory(id, &mut count, Some(history.as_mut_ptr())).is_ok()
                        {
                            let count = (count as usize).min(history.len());
                            points.extend(
                                history[1..count]
                                    .iter()
                                    .rev()
                                    .map(|h| (client(h.ptPixelLocation), pointer_ms(h))),
                            );
                        }
                    }
                    let p = client(info.ptPixelLocation);
                    points.push((p, pointer_ms(&info)));
                    with_ui(|ui| match msg {
                        WM_POINTERDOWN => {
                            ui.input_ms = pointer_ms(&info);
                            ui.pointer_down(hwnd, id, p)
                        }
                        WM_POINTERUP => ui.pointer_up(hwnd, id, p),
                        _ => {
                            for (p, ms) in points {
                                ui.input_ms = ms;
                                ui.pointer_move(hwnd, id, p);
                            }
                        }
                    });
                }
                LRESULT(0)
            }
            WM_POINTERCAPTURECHANGED | WM_CAPTURECHANGED => {
                with_ui(|ui| {
                    ui.contacts.clear();
                    ui.model.pointer_cancel();
                    ui.drag = None;
                    ui.pinch = None;
                    ui.session.current_mut().cancel_stroke();
                    ui.invalidate(hwnd);
                });
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                // The wheel scrolls the sidebar under the pointer and zooms elsewhere.
                let mut at = POINT {
                    x: lp.0 as i16 as i32,
                    y: (lp.0 >> 16) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut at);
                with_ui(|ui| {
                    if ui.model.over_sidebar(at.x as f32, at.y as f32) {
                        ui.model.scroll((wp.0 >> 16) as i16 as i32);
                        ui.ensure_images();
                    } else {
                        let v = &mut ui.session.current_mut().transform;
                        v.set_zoom(
                            v.zoom
                                * if (wp.0 >> 16) as i16 > 0 {
                                    1.14
                                } else {
                                    1.0 / 1.14
                                },
                        );
                        ui.dirty = true;
                    }
                    ui.invalidate(hwnd);
                });
                LRESULT(0)
            }
            WM_TIMER => {
                with_ui(|ui| {
                    if wp.0 == TOAST_TIMER {
                        ui.model.clear_toast();
                        let _ = KillTimer(Some(hwnd), TOAST_TIMER);
                        ui.invalidate(hwnd);
                    } else if wp.0 == PANEL_TIMER {
                        ui.panel_animation_tick(hwnd);
                    } else if wp.0 == TIP_TIMER {
                        let _ = KillTimer(Some(hwnd), TIP_TIMER);
                        ui.invalidate(hwnd);
                    } else {
                        ui.tick(hwnd);
                    }
                });
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                if wp.0 as u32 == PBT_APMSUSPEND {
                    with_ui(|ui| {
                        if let Some((_, epoch)) = ui.shared.link.lock().unwrap().clone() {
                            ui.send(Event::DeviceLost(epoch));
                        }
                    });
                } else if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC {
                    with_ui(|ui| ui.send(Event::RetryTimer));
                }
                LRESULT(1)
            }
            WM_DEVICECHANGE => {
                if let Some((event, name, class)) = device_change(wp, lp) {
                    with_ui(|ui| ui.device_change(event, &name, class));
                }
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
unsafe fn device_change(wp: WPARAM, lp: LPARAM) -> Option<(u32, String, GUID)> {
    unsafe {
        let event = wp.0 as u32;
        if (event != DBT_DEVICEARRIVAL && event != DBT_DEVICEREMOVECOMPLETE) || lp.0 == 0 {
            return None;
        }
        let hdr = &*(lp.0 as *const DEV_BROADCAST_HDR);
        if hdr.dbch_devicetype != DBT_DEVTYP_DEVICEINTERFACE {
            return None;
        }
        let iface = &*(lp.0 as *const DEV_BROADCAST_DEVICEINTERFACE_W);
        let offset = std::mem::offset_of!(DEV_BROADCAST_DEVICEINTERFACE_W, dbcc_name);
        let max = (hdr.dbch_size as usize).saturating_sub(offset) / 2;
        let name = iface.dbcc_name.as_ptr();
        let len = (0..max).find(|&i| *name.add(i) == 0).unwrap_or(max);
        Some((
            event,
            String::from_utf16_lossy(std::slice::from_raw_parts(name, len)),
            iface.dbcc_classguid,
        ))
    }
}
fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (
        (r.right - r.left).max(0) as u32,
        (r.bottom - r.top).max(0) as u32,
    )
}
impl Ui {
    fn send(&self, event: Event) {
        let _ = self.inbox.send(Msg::Event(event));
    }
    fn invalidate(&self, hwnd: HWND) {
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    fn toast(&mut self, hwnd: HWND, text: impl Into<String>) {
        self.model.show_toast(text);
        unsafe {
            SetTimer(Some(hwnd), TOAST_TIMER, 3500, None);
        }
        self.invalidate(hwnd);
    }
    fn control(&self, c: DeviceCommand) {
        if let Some(tx) = self.shared.controls.lock().unwrap().as_ref() {
            let _ = tx.send(c);
        }
    }
    fn show(&mut self, hwnd: HWND) {
        if self.visible {
            return;
        }
        self.visible = true;
        self.renderer = Renderer::create(hwnd);
        crate::diagnostic!("renderer: {}", self.renderer.name());
        if let Some(saved) = self.initial_recovery.take() {
            let prompt = format!(
                "检测到今天未正常结束的展台会话。\n上次活动：{}\n\n是否恢复照片、批注和对比布局？\n选择“否”开始新会话。",
                saved.activity.format("%H:%M:%S")
            );
            let prompt: Vec<u16> = prompt.encode_utf16().chain(Some(0)).collect();
            let response = unsafe {
                MessageBoxW(
                    Some(hwnd),
                    windows::core::PCWSTR(prompt.as_ptr()),
                    w!("恢复上次会话"),
                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                )
            };
            if response == IDYES {
                self.session = saved.payload.session;
                let mut missing = 0;
                for photo in saved.payload.photos {
                    if photo.path.is_file() {
                        self.photos.push(photo);
                    } else {
                        self.session.forget_photo(photo.id);
                        missing += 1;
                    }
                }
                if missing > 0 {
                    self.toast(hwnd, format!("已跳过 {missing} 张被外部删除的照片"));
                }
                self.ensure_images();
            } else {
                let _ = self.worker.tx.send(Job::Finish);
            }
        }
        self.no_camera_since = None;
        self.sync_model();
        self.device_status();
        self.dirty = true;
        unsafe {
            SetTimer(Some(hwnd), UI_TIMER, 100, None);
        }
        self.invalidate(hwnd);
    }
    fn hidden(&mut self, hwnd: HWND) {
        self.visible = false;
        // A held picture never outlives the window (it would look like a hang).
        self.frozen = false;
        self.contacts.clear();
        self.drag = None;
        self.pinch = None;
        self.countdown = None;
        if let Some(f) = self.current.take() {
            let _ = self.recycle.send(f.data);
        }
        if let Some(f) = self.shared.frame.lock().unwrap().take() {
            let _ = self.recycle.send(f.data);
        }
        self.photos.clear();
        self.images.clear();
        self.thumbnails.clear();
        self.loading.clear();
        self.loading_thumbnails.clear();
        self.failed_images.clear();
        self.session = Session::new();
        self.generation += 1;
        self.model = Model::new(self.model.metrics);
        let (w, h) = client_size(hwnd);
        self.model.resize(w as f32, h as f32);
        self.sync_model();
        self.renderer = Renderer::Gdi; // Release GPU buffers and swap chain while idle.
        self.dirty = false;
        let _ = self.worker.tx.send(Job::Finish);
        unsafe {
            let _ = KillTimer(Some(hwnd), UI_TIMER);
            let _ = KillTimer(Some(hwnd), TOAST_TIMER);
            let _ = KillTimer(Some(hwnd), PANEL_TIMER);
        }
    }
    fn sync_model(&mut self) {
        self.model.photo_rows = self
            .photos
            .iter()
            .map(|p| {
                (
                    p.id,
                    p.path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect();
        self.model.selected_photo = match self.session.current().source {
            Source::Photo(id) => Some(id),
            _ => None,
        };
        self.model.has_frame = true; // Each image region owns its placeholder.
        self.model.compare = self.session.comparison_active;
        self.model.is_live = self.session.current().source == Source::Live;
        self.model.mirrored = self.session.current().transform.mirror;
        self.model.frozen = self.frozen;
        self.model.auto_brightness = self.auto_brightness;
        self.model.picture = self.picture;
        self.model.focus_auto = self.focus_auto;
        if self.shared.link.lock().unwrap().is_none() {
            self.model.current_resolution = None;
        } else if let Some(f) = &self.current {
            self.model.current_resolution = Some((f.width, f.height));
        }
        self.model.fullscreen = self.session.fullscreen_cell_id().is_some();
        self.model.add_enabled = self.session.comparison_active && self.session.cells().len() < 4;
        self.model.can_add_live = !self
            .session
            .cells()
            .iter()
            .any(|c| c.instance.source == Source::Live);
        let settings = self.store.settings();
        self.model.retention_enabled = settings.retention_days.is_some();
        self.model.retention_days =
            settings.retention_days.unwrap_or(180).min(u16::MAX as u32) as u16;
        self.model.prefer_high_frame_rate = settings.prefer_high_frame_rate;
        self.model.storage_path = settings.photo_dir.display().to_string();
    }
    fn device_status(&mut self) {
        let status = self.shared.status.lock().unwrap().clone();
        if !status.is_empty() && self.model.connection_status != status {
            if self.visible && self.current.is_some() {
                self.toast(HWND(self.handle.0 as *mut _), status.clone());
            }
            self.model.connection_status = status;
        }
        let devices = self.shared.devices.lock().unwrap();
        self.model.cameras = devices.iter().map(|(n, _)| n.clone()).collect();
        if !self.model.cameras.is_empty() {
            self.no_camera_since = None;
        } else if self.visible && self.no_camera_since.is_none() {
            self.no_camera_since = Some(Instant::now());
        }
        let link = self.shared.link.lock().unwrap().clone();
        match &link {
            Some((path, _))
                if self
                    .camera_keys
                    .as_ref()
                    .is_none_or(|(old, _)| !camera::same_link(old, path)) =>
            {
                self.camera_keys = None;
                let target = self.handle;
                match crate::device_keys::KeyReceiver::open_with_notify(
                    path,
                    self.shared.light.clone(),
                    move || target.post(WM_APP_KEYS),
                ) {
                    Ok(keys) => self.camera_keys = Some((path.clone(), keys)),
                    Err(e) => crate::diagnostic!("camera physical keys: {e}"),
                }
            }
            None => self.camera_keys = None,
            _ => {}
        }
        self.model.camera_is_seewo = link
            .as_ref()
            .is_some_and(|(path, _)| camera::presenter_model(path).is_some());
        self.model.current_camera = link
            .as_ref()
            .and_then(|(s, _)| devices.iter().position(|(_, l)| camera::same_link(l, s)));
        self.model.resolutions = self.shared.formats.lock().unwrap().clone();
        if link.is_none() {
            if let Some(f) = self.current.take() {
                let _ = self.recycle.send(f.data);
            }
            if let Renderer::D2d(r) = &mut self.renderer {
                r.bitmap = None;
            }
        }
    }
    fn physical_keys(&mut self, hwnd: HWND) {
        use crate::device_keys::DeviceKey;
        let mut keys = Vec::new();
        if let Some((_, receiver)) = &self.camera_keys {
            while let Ok(key) = receiver.try_recv() {
                keys.push(key);
            }
        }
        for key in keys {
            if key == DeviceKey::ToggleMinimize {
                if !self.visible {
                    self.send(Event::Show);
                } else {
                    unsafe {
                        let _ = ShowWindow(
                            hwnd,
                            if IsIconic(hwnd).as_bool() {
                                SW_RESTORE
                            } else {
                                SW_MINIMIZE
                            },
                        );
                    }
                }
            } else if self.visible {
                let cmd = match key {
                    DeviceKey::ZoomIn => Command::ZoomIn,
                    DeviceKey::ZoomOut => Command::ZoomOut,
                    DeviceKey::RotateCounterClockwise => Command::RotateLeft,
                    DeviceKey::Capture => Command::TakePhoto,
                    DeviceKey::ToggleMinimize => unreachable!(),
                };
                self.command(hwnd, cmd);
            }
        }
    }
    fn take_frame(&mut self, hwnd: HWND) {
        let frame = self.shared.frame.lock().unwrap().take();
        let Some(frame) = frame else {
            return;
        };
        if !self.visible || (self.frozen && self.current.is_some()) {
            let _ = self.recycle.send(frame.data);
            return;
        }
        if let Some(old) = self.current.replace(frame) {
            let _ = self.recycle.send(old.data);
        }
        self.model.has_frame = true;
        // Rendered with the next WM_PAINT, after pending input, so a busy camera
        // never holds the pen's points back behind a frame of its own.
        self.upload = true;
        self.invalidate(hwnd);
    }
    fn work_results(&mut self, hwnd: HWND) {
        let mut received = false;
        while let Ok(r) = self.worker.rx.try_recv() {
            received = true;
            match r {
                WorkResult::Photo(generation, captured, result)
                    if generation == self.generation && self.visible =>
                {
                    match result {
                        Ok((photo, frame)) => {
                            let id = photo.id;
                            self.images.insert(id, frame);
                            self.photos.push(photo);
                            self.sync_model();
                            if captured {
                                self.model.photo_captured(id);
                            } else {
                                self.model.scroll_to_end();
                            }
                            self.animate(hwnd);
                            self.ensure_images();
                            self.dirty = true;
                            self.toast(hwnd, "照片已保存");
                        }
                        Err(e) => self.toast(hwnd, format!("拍照／导入失败：{e}")),
                    }
                }
                WorkResult::Loaded(generation, id, result) if generation == self.generation => {
                    match result {
                        Ok(frame) => {
                            self.loading.remove(&id);
                            self.images.insert(id, frame);
                        }
                        Err(e) => {
                            self.loading.remove(&id);
                            self.failed_images.insert(id);
                            self.toast(hwnd, format!("照片无法读取：{e}"));
                        }
                    }
                }
                WorkResult::Thumbnail(generation, id, result) if generation == self.generation => {
                    self.loading_thumbnails.remove(&id);
                    match result {
                        Ok(frame) => {
                            self.thumbnails.insert(id, frame);
                        }
                        Err(_) => {
                            self.failed_images.insert(id);
                        }
                    }
                }
                WorkResult::Deleted(generation, id, result) if generation == self.generation => {
                    match result {
                        Ok(_) => {
                            self.photos.retain(|p| p.id != id);
                            self.images.remove(&id);
                            self.thumbnails.remove(&id);
                            self.failed_images.remove(&id);
                            self.session.forget_photo(id);
                            self.sync_model();
                            self.dirty = true;
                        }
                        Err(e) => self.toast(hwnd, format!("删除失败：{e}")),
                    }
                }
                WorkResult::Notice(generation, s) if generation == self.generation => {
                    self.toast(hwnd, s)
                }
                WorkResult::WhiteboardReady(generation, result)
                    if generation == self.generation && self.visible =>
                {
                    match result {
                        Ok(()) => {
                            self.capture(hwnd, true);
                        }
                        Err(e) => self.toast(hwnd, format!("请先打开希沃白板：{e}")),
                    }
                }
                _ => {}
            }
        }
        if received {
            self.ensure_images();
            self.invalidate(hwnd);
        }
    }
    fn ensure_images(&mut self) {
        let mut ids = vec![];
        if self.session.comparison_active {
            for c in self.session.cells() {
                if let Source::Photo(id) = c.instance.source {
                    ids.push(id);
                }
            }
        } else if let Source::Photo(id) = self.session.current().source {
            ids.push(id);
        }
        ids.sort();
        ids.dedup();
        self.images.retain(|id, _| ids.contains(id));
        for id in ids {
            if !self.images.contains_key(&id)
                && !self.loading.contains(&id)
                && !self.failed_images.contains(&id)
            {
                if let Some(p) = self.photos.iter().find(|p| p.id == id) {
                    if self.worker.submit(Job::Load(self.generation, p.clone())) {
                        self.loading.insert(id);
                    }
                }
            }
        }
        let visible: BTreeSet<_> = self
            .model
            .thumbnail_rects()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        self.thumbnails.retain(|id, _| visible.contains(id));
        for id in visible {
            if !self.thumbnails.contains_key(&id)
                && !self.loading_thumbnails.contains(&id)
                && !self.failed_images.contains(&id)
            {
                if let Some(p) = self.photos.iter().find(|p| p.id == id) {
                    if self
                        .worker
                        .submit(Job::Thumbnail(self.generation, p.clone()))
                    {
                        self.loading_thumbnails.insert(id);
                    }
                }
            }
        }
    }
    fn tick(&mut self, hwnd: HWND) {
        if !self.visible {
            return;
        }
        // Modal Win32 dialogs can consume a posted completion while Ui is borrowed.
        self.work_results(hwnd);
        if self.model.long_press_tick() {
            if let Some(cmd) = self.model.take_command() {
                self.command(hwnd, cmd);
            }
            self.animate(hwnd);
            self.invalidate(hwnd);
        }
        let light_on = self.shared.light.is_on();
        let hint = self
            .no_camera_since
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(15));
        if light_on != self.model.light_on || hint != self.model.no_camera_hint {
            self.model.light_on = light_on;
            self.model.no_camera_hint = hint;
            self.invalidate(hwnd);
        }
        if let Some((started, seconds)) = self.countdown {
            if started.elapsed() >= Duration::from_secs(seconds as u64) {
                self.countdown = None;
                self.capture(hwnd, false);
            }
            self.invalidate(hwnd);
        }
        if self.contacts.len() == 1
            && self.model.mode == Mode::Move
            && self.session.comparison_active
            && self.session.fullscreen_cell_id().is_none()
        {
            let c = self.contacts.values().next().unwrap();
            if !c.overlay
                && c.at.elapsed() >= Duration::from_millis(550)
                && dist(c.start, c.point) < 12.0
                && self.drag.is_none()
            {
                if let Some(cell) = self.session.cells().iter().find(|cell| cell.id() == c.cell) {
                    self.drag = Some((c.cell, cell.area, false));
                }
                self.invalidate(hwnd);
            }
        }
        if self.dirty && self.last_snapshot.elapsed() >= Duration::from_millis(500) {
            // One lightweight snapshot per 500 ms, only while active and changed.
            if self.worker.pending.load(Ordering::Relaxed) == 0 {
                let saved = SavedSession {
                    session: self.session.clone(),
                    photos: self.photos.clone(),
                };
                if self.worker.submit(Job::Snapshot(saved)) {
                    self.dirty = false;
                    self.last_snapshot = Instant::now();
                }
            }
        }
    }
    /// Run the 16 ms animation timer while the sidebar moves, a thumbnail flashes
    /// or a popup fades in.
    fn animate(&mut self, hwnd: HWND) {
        if self.model.take_fresh_toast() {
            unsafe {
                SetTimer(Some(hwnd), TOAST_TIMER, 3500, None);
            }
        }
        if self.model.panel_transition_active()
            || self.model.emphasis_active()
            || self.model.popup_fade_active()
        {
            unsafe {
                SetTimer(Some(hwnd), PANEL_TIMER, 16, None);
            }
        }
    }
    fn panel_animation_tick(&mut self, hwnd: HWND) {
        let moved = self.model.advance_panel_transition();
        if moved && !self.model.panel_transition_active() {
            self.ensure_images();
        }
        let flashing = self.model.emphasis_active();
        if !self.model.panel_transition_active() && !flashing && !self.model.popup_fade_active() {
            unsafe {
                let _ = KillTimer(Some(hwnd), PANEL_TIMER);
            }
        }
        // One more frame after a flash ends clears its last state.
        self.invalidate(hwnd);
    }
    fn capture(&mut self, hwnd: HWND, send: bool) {
        if self.session.current().source != Source::Live {
            self.model.remind_return_to_live();
            self.animate(hwnd);
            self.ensure_images();
            self.invalidate(hwnd);
            return;
        }
        let Some(frame) = self.current.as_ref() else {
            self.toast(hwnd, "正在连接展台，请稍候");
            return;
        };
        let t = self.session.current().transform;
        let pixels = Pixels {
            data: frame.data.clone(),
            width: frame.width,
            height: frame.height,
        };
        if !self.worker.submit(Job::Save(
            self.generation,
            pixels,
            t.quarter_turns,
            t.mirror,
            send,
        )) {
            self.toast(hwnd, "正在保存照片，请稍候");
        }
    }
    fn command(&mut self, hwnd: HWND, cmd: Command) {
        use Command::*;
        match cmd {
            Minimize => unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            },
            Exit => {
                self.hidden(hwnd);
                let (reply, _) = channel();
                let _ = self.inbox.send(Msg::Pipe(crate::ipc::Request {
                    cmd: crate::ipc::Command::Quit,
                    reply,
                }));
            }
            TakePhoto => self.capture(hwnd, false),
            Countdown(seconds) => {
                if self.current.is_some() && self.session.current().source == Source::Live {
                    self.countdown = Some((Instant::now(), seconds));
                }
            }
            Undo => {
                self.session.current_mut().undo();
            }
            Clear => {
                self.session.current_mut().clear();
                self.model.mode = crate::ui::Mode::Pen;
            }
            ClearInk => {
                self.session.current_mut().clear();
                self.toast(hwnd, "长按清屏，单击撤销");
            }
            RotateLeft => {
                let t = &mut self.session.current_mut().transform;
                t.quarter_turns = (t.quarter_turns + 3) % 4;
            }
            RotateRight => {
                let t = &mut self.session.current_mut().transform;
                t.quarter_turns = (t.quarter_turns + 1) % 4;
            }
            ZoomIn => {
                let t = &mut self.session.current_mut().transform;
                t.set_zoom(t.zoom * 1.14);
            }
            ZoomOut => {
                let t = &mut self.session.current_mut().transform;
                t.set_zoom(t.zoom / 1.14);
            }
            Fit => {
                let t = &mut self.session.current_mut().transform;
                t.zoom = 1.0;
                t.pan_x = 0.0;
                t.pan_y = 0.0;
            }
            Mirror => {
                let t = &mut self.session.current_mut().transform;
                t.mirror = !t.mirror;
            }
            Photo(id) => {
                if self.session.comparison_active {
                    if let Err(e) = self.session.add_comparison(Source::Photo(id)) {
                        self.toast(hwnd, format!("无法添加：{e:?}"));
                    }
                } else {
                    self.session.set_source(Source::Photo(id));
                }
            }
            ReturnLive => self.session.set_source(Source::Live),
            Compare => {
                self.session.enter_compare();
            }
            AddLive => {
                if let Err(e) = self.session.add_comparison(Source::Live) {
                    self.toast(hwnd, format!("无法添加直播：{e:?}"));
                }
            }
            ExitCompare => self.session.exit_compare(),
            RemoveCell => {
                if let Some(id) = self.session.active_cell_id() {
                    self.session.remove_cell(id);
                }
            }
            RestoreLayout => {
                self.session.exit_fullscreen();
            }
            Import => {
                if let Some(path) = crate::dialogs::open_image(hwnd) {
                    if !self.worker.submit(Job::Import(self.generation, path)) {
                        self.toast(hwnd, "正在处理照片，请稍候");
                    }
                }
            }
            DeletePhoto(id) => {
                let answer = unsafe {
                    MessageBoxW(
                        Some(hwnd),
                        w!("删除这张照片文件？"),
                        w!("删除照片"),
                        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
                    )
                };
                if answer == IDYES {
                    let _ = self.worker.submit(Job::Delete(self.generation, id));
                }
            }
            ExportPhoto => {
                if let Some(id) = self.model.selected_photo {
                    if let Some(p) = self.photos.iter().find(|p| p.id == id) {
                        if let Some(to) = crate::dialogs::save_image(hwnd, &p.path) {
                            let _ = self.worker.submit(Job::Export(
                                self.generation,
                                p.path.clone(),
                                to,
                            ));
                        }
                    }
                }
            }
            OpenPhotoFolder => {
                let _ = std::process::Command::new("explorer.exe")
                    .arg(self.store.settings().photo_dir)
                    .spawn();
            }
            SendToWhiteboard => {
                if let Some(id) = self.model.selected_photo {
                    if let Some(p) = self.photos.iter().find(|p| p.id == id) {
                        let _ = self
                            .worker
                            .submit(Job::Send(self.generation, vec![p.path.clone()]));
                    }
                } else {
                    if !self.worker.submit(Job::CheckWhiteboard(self.generation)) {
                        self.toast(hwnd, "正在处理照片，请稍候");
                    }
                }
            }
            SelectCamera(i) => {
                let link = self
                    .shared
                    .devices
                    .lock()
                    .unwrap()
                    .get(i)
                    .map(|(_, l)| l.clone());
                let open = self.shared.link.lock().unwrap().clone();
                let same =
                    matches!((&link, &open), (Some(l), Some((o, _))) if camera::same_link(l, o));
                // Choosing the open camera only returns to live; reopening it would
                // blank the picture for seconds.
                if let (Some(link), false) = (link, same) {
                    // Only presenters are remembered across starts (see platform).
                    let mut s = self.store.settings();
                    s.device_link = Some(link.clone());
                    if let Err(e) = self.store.save_settings(s) {
                        self.toast(hwnd, format!("设置保存失败：{e}"));
                    }
                    self.frozen = false;
                    self.auto_brightness = true;
                    self.picture = crate::ui::PictureKind::Image;
                    self.focus_auto = true;
                    self.control(DeviceCommand::SelectCamera(link));
                }
                if !self.session.comparison_active {
                    self.session.set_source(Source::Live);
                }
            }
            SetResolution(w, h) => {
                let mut s = self.store.settings();
                s.resolution = Some((w, h));
                if let Err(e) = self.store.save_settings(s) {
                    self.toast(hwnd, format!("设置保存失败：{e}"));
                }
                self.control(DeviceCommand::Resolution(w, h));
            }
            SetHighFrameRate(high) => {
                if self.store.settings().prefer_high_frame_rate != high {
                    self.command(hwnd, ToggleFrameRate);
                }
            }
            SetFreeze(on) => {
                self.frozen = on;
            }
            SetMirror(on) => {
                self.session.current_mut().transform.mirror = on;
            }
            FocusAuto => {
                self.focus_auto = true;
                self.control(DeviceCommand::Focus(true))
            }
            FocusLock => {
                self.focus_auto = false;
                self.control(DeviceCommand::Focus(false))
            }
            RetentionOff => {
                if self.store.settings().retention_days.is_some() {
                    self.command(hwnd, ToggleRetention);
                }
            }
            ToggleFrameRate => {
                let mut s = self.store.settings();
                s.prefer_high_frame_rate = !s.prefer_high_frame_rate;
                let pref = s.prefer_high_frame_rate;
                if let Err(e) = self.store.save_settings(s) {
                    self.toast(hwnd, format!("设置保存失败：{e}"));
                }
                self.control(DeviceCommand::PreferHighFrameRate(pref));
            }
            BrightnessDown => {
                self.auto_brightness = false;
                self.control(DeviceCommand::Brightness(-1))
            }
            BrightnessUp => {
                self.auto_brightness = false;
                self.control(DeviceCommand::Brightness(1))
            }
            AutoBrightness => {
                self.auto_brightness = true;
                self.control(DeviceCommand::AutoBrightness)
            }
            TextMode => {
                self.picture = crate::ui::PictureKind::Text;
                self.control(DeviceCommand::TextMode)
            }
            ImageMode => {
                self.picture = crate::ui::PictureKind::Image;
                self.control(DeviceCommand::ImageMode)
            }
            DynamicMode => {
                self.picture = crate::ui::PictureKind::Dynamic;
                self.control(DeviceCommand::DynamicMode)
            }
            ToggleRetention => {
                let mut s = self.store.settings();
                s.retention_days = if s.retention_days.is_some() {
                    None
                } else {
                    Some(180)
                };
                if let Err(e) = self.store.save_settings(s) {
                    self.toast(hwnd, format!("设置保存失败：{e}"));
                }
            }
            SetRetention(days) => {
                let mut s = self.store.settings();
                s.retention_days = Some(days as u32);
                if let Err(e) = self.store.save_settings(s) {
                    self.toast(hwnd, format!("设置保存失败：{e}"));
                }
            }
            ChangePhotoFolder => {
                if let Some(path) =
                    crate::dialogs::choose_folder(hwnd, &self.store.settings().photo_dir)
                {
                    let mut s = self.store.settings();
                    s.photo_dir = path;
                    if let Err(e) = self.store.save_settings(s) {
                        self.toast(hwnd, format!("照片文件夹设置失败：{e}"));
                    } else {
                        self.model.storage_path =
                            self.store.settings().photo_dir.display().to_string();
                        self.toast(hwnd, "照片保存位置已更新");
                    }
                }
            }
            Light => self.control(DeviceCommand::Light),
            Help => unsafe {
                message(
                    hwnd,
                    "选择：拖动画面，双指或滚轮缩放。\n批注：点击笔可选颜色和粗细。橡皮中滑动可清屏。\n照片面板可导入、对比和发送到希沃白板。\n对比中在选择模式长按格子，可拖动贴靠；中心临时全屏。\n关闭窗口结束本次会话，已拍照片保留。",
                );
            },
            About => unsafe {
                message(
                    hwnd,
                    "视频展台 · EasiCam Rust\n原生 Windows 视频展台\n操作基线：EasiCamera 2.1.0.4419",
                );
            },
            PenColor(_) | PenWidth(_) | Menu | Mode(_) | OpenCountdown | Adjust | Settings
            | TogglePanel | Custom(_) => {}
        }
        self.dirty = true;
        self.sync_model();
        self.ensure_images();
        self.invalidate(hwnd);
    }
    fn regions(&self) -> Vec<(&Instance, Rect)> {
        let v = self.model.video_rect();
        if self.session.comparison_active {
            let full = self.session.fullscreen_cell_id();
            self.session
                .cells()
                .iter()
                .filter(|c| full.is_none() || full == Some(c.id()))
                .map(|c| {
                    (
                        &c.instance,
                        Rect::new(
                            v.x + c.area.x * v.w,
                            v.y + c.area.y * v.h,
                            c.area.w * v.w,
                            c.area.h * v.h,
                        ),
                    )
                })
                .collect()
        } else {
            vec![(self.session.current(), v)]
        }
    }
    fn region_at(&self, p: Point) -> Option<(u64, Rect, Source)> {
        self.regions()
            .into_iter()
            .find(|(_, r)| r.contains(p.x, p.y))
            .map(|(i, r)| (i.id, r, i.source))
    }
    fn dimensions(&self, source: Source) -> (f32, f32) {
        let f = match source {
            Source::Live => self.current.as_ref(),
            Source::Photo(id) => self.images.get(&id),
        };
        f.map(|f| (f.width as f32, f.height as f32))
            .unwrap_or((1920.0, 1080.0))
    }
    fn current_image_point(&self, p: Point) -> (Point, f32) {
        let i = self.session.current();
        let r = self
            .regions()
            .iter()
            .find(|(j, _)| j.id == i.id)
            .map(|(_, r)| *r)
            .unwrap_or(self.model.video_rect());
        let (w, h) = self.dimensions(i.source);
        let q = i.transform.screen_to_image(
            w,
            h,
            r.w,
            r.h,
            Point {
                x: p.x - r.x,
                y: p.y - r.y,
            },
        );
        let a = i
            .transform
            .image_to_screen(w, h, r.w, r.h, Point { x: 0.0, y: 0.0 });
        let b = i
            .transform
            .image_to_screen(w, h, r.w, r.h, Point { x: 1.0, y: 0.0 });
        (q, dist(a, b).max(0.001))
    }
    fn pointer_down(&mut self, hwnd: HWND, id: u32, p: Point) {
        if self.countdown.is_some() {
            return;
        }
        let overlay = self.model.pointer_down(p.x, p.y);
        let cell = if !overlay {
            self.region_at(p).map(|(id, _, _)| id).unwrap_or(0)
        } else {
            0
        };
        if let Some(first) = self.contacts.values().next() {
            if first.overlay || overlay || first.cell != cell {
                return;
            }
        }
        if self.session.comparison_active && !overlay {
            self.session.select_cell(cell);
        }
        self.contacts.insert(
            id,
            Contact {
                start: p,
                point: p,
                at: Instant::now(),
                cell,
                overlay,
            },
        );
        if overlay {
            self.invalidate(hwnd);
            return;
        }
        let same = self
            .contacts
            .values()
            .filter(|c| !c.overlay && c.cell == cell)
            .count();
        if same == 2 {
            self.session.current_mut().cancel_stroke();
            self.drag = None;
            let mut ps = self.contacts.values().filter(|c| c.cell == cell);
            let a = ps.next().unwrap().point;
            let b = ps.next().unwrap().point;
            self.pinch = Some((
                dist(a, b).max(1.0),
                self.session.current().transform.zoom,
                Point {
                    x: (a.x + b.x) / 2.0,
                    y: (a.y + b.y) / 2.0,
                },
            ));
        } else if self.contacts.len() == 1 {
            let (q, scale) = self.current_image_point(p);
            match self.model.mode {
                Mode::Pen => {
                    self.tip.reset();
                    self.note_tip(p);
                    self.session.current_mut().pen_begin(
                        q,
                        self.model.pen_color,
                        self.model.pen_stroke_px() / scale,
                    )
                }
                Mode::Eraser => {
                    self.session.current_mut().erase_at(q, 18.0 / scale);
                }
                Mode::Move => {}
            }
        }
        self.invalidate(hwnd);
    }
    fn pointer_move(&mut self, hwnd: HWND, id: u32, p: Point) {
        let Some(contact) = self.contacts.get_mut(&id) else {
            if self.model.pointer_move(p.x, p.y) {
                self.invalidate(hwnd);
            }
            return;
        };
        let old = contact.point;
        contact.point = p;
        if contact.overlay {
            self.model.pointer_move(p.x, p.y);
            self.invalidate(hwnd);
            return;
        }
        if let Some((initial, zoom, center)) = self.pinch {
            let active = self.session.current().id;
            let points: Vec<_> = self
                .contacts
                .values()
                .filter(|c| !c.overlay && c.cell == active)
                .map(|c| c.point)
                .collect();
            if points.len() == 2 {
                let a = points[0];
                let b = points[1];
                let t = &mut self.session.current_mut().transform;
                t.set_zoom(zoom * dist(a, b) / initial);
                let now = Point {
                    x: (a.x + b.x) / 2.0,
                    y: (a.y + b.y) / 2.0,
                };
                t.pan_x += now.x - center.x;
                t.pan_y += now.y - center.y;
                self.pinch = Some((initial, zoom, now));
            }
        } else if self.contacts.len() == 1 {
            if let Some((cell, _, _)) = self.drag {
                let area = self.drop_area(p);
                let mut preview = self.session.clone();
                let valid = self.model.video_rect().contains(p.x, p.y)
                    && preview.apply_drop(cell, area).is_ok();
                self.drag = Some((cell, area, valid));
            } else {
                let (q, scale) = self.current_image_point(p);
                match self.model.mode {
                    Mode::Pen => {
                        self.note_tip(p);
                        self.session.current_mut().pen_append(q);
                    }
                    Mode::Eraser => {
                        self.session.current_mut().erase_at(q, 18.0 / scale);
                    }
                    Mode::Move => {
                        let t = &mut self.session.current_mut().transform;
                        t.pan_x += p.x - old.x;
                        t.pan_y += p.y - old.y;
                    }
                }
            }
        }
        self.invalidate(hwnd);
    }
    fn pointer_up(&mut self, hwnd: HWND, id: u32, p: Point) {
        let Some(contact) = self.contacts.remove(&id) else {
            return;
        };
        if contact.overlay {
            if let Some(cmd) = self.model.pointer_up(p.x, p.y) {
                self.command(hwnd, cmd);
            }
        } else if let Some((cell, area, valid)) = self.drag.take() {
            if valid {
                let _ = self.session.apply_drop(cell, area);
            }
        } else if self.pinch.is_none() {
            self.session.current_mut().pen_end();
        }
        self.tip.reset();
        self.tip_arrival = None;
        self.animate(hwnd);
        if self.contacts.len() < 2 {
            self.pinch = None;
        }
        self.dirty = true;
        self.sync_model();
        self.ensure_images();
        self.invalidate(hwnd);
    }
    fn drop_area(&self, p: Point) -> Area {
        let r = self.model.video_rect();
        let x = ((p.x - r.x) / r.w).clamp(0.0, 1.0);
        let y = ((p.y - r.y) / r.h).clamp(0.0, 1.0);
        if (0.35..0.65).contains(&x) && (0.35..0.65).contains(&y) {
            Area::FULL
        } else if (0.3..0.7).contains(&y) {
            if x < 0.5 { Area::LEFT } else { Area::RIGHT }
        } else {
            match (x < 0.5, y < 0.5) {
                (true, true) => Area::TOP_LEFT,
                (false, true) => Area::TOP_RIGHT,
                (true, false) => Area::BOTTOM_LEFT,
                _ => Area::BOTTOM_RIGHT,
            }
        }
    }
    fn resize(&mut self, hwnd: HWND) {
        let (w, h) = client_size(hwnd);
        self.model.metrics = crate::theme::Metrics::for_window(unsafe { GetDpiForWindow(hwnd) }, w);
        self.model.resize(w as f32, h as f32);
        self.ensure_images();
        if let Renderer::D2d(r) = &mut self.renderer {
            if unsafe { r.resize() }.is_err() {
                self.renderer = Renderer::Gdi;
                self.renderer = Renderer::create(hwnd);
            }
        }
        self.invalidate(hwnd);
    }
    fn present(&mut self, hwnd: HWND, upload: bool) {
        if !self.visible {
            return;
        }
        let tip = self.predicted_tip();
        if tip.is_some() {
            unsafe {
                SetTimer(
                    Some(hwnd),
                    TIP_TIMER,
                    PREDICT_STALE.as_millis() as u32 + 5,
                    None,
                );
            }
        }
        let Renderer::D2d(r) = &mut self.renderer else {
            self.invalidate(hwnd);
            return;
        };
        if let Err(e) = unsafe {
            r.scene(
                self.current.as_ref(),
                upload,
                &self.images,
                &self.thumbnails,
                &self.session,
                &self.model,
                self.drag,
                self.contacts.values().next().map(|contact| contact.point),
                self.countdown,
                tip,
            )
        } {
            crate::diagnostic!("render failed: {e}");
            self.renderer = Renderer::Gdi;
            self.invalidate(hwnd);
        }
    }
    fn wait_frame(&mut self) {
        if let (true, Renderer::D2d(r)) = (self.visible, &mut self.renderer) {
            r.wait_ready();
        }
    }
    /// Where the pen tip will be about one frame from now, by its recent speed.
    fn predicted_tip(&self) -> Option<Point> {
        if self.tip_arrival?.elapsed() > PREDICT_STALE {
            return None;
        }
        let max = PREDICT_MAX * self.model.metrics.radius / crate::theme::Metrics::BASE.radius;
        let (x, y) = self.tip.predict(PREDICT_AHEAD_MS, max)?;
        Some(Point { x, y })
    }
    fn note_tip(&mut self, p: Point) {
        self.tip.push(self.input_ms, p.x, p.y);
        self.tip_arrival = Some(Instant::now());
    }
    fn paint(&mut self, hwnd: HWND, hdc: HDC) {
        if matches!(self.renderer, Renderer::D2d(_)) {
            let upload = std::mem::take(&mut self.upload);
            self.present(hwnd, upload);
            return;
        }
        let (w, h) = client_size(hwnd);
        unsafe {
            let brush = CreateSolidBrush(gdi_color(crate::theme::VIDEO_BG));
            FillRect(
                hdc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: w as i32,
                    bottom: h as i32,
                },
                brush,
            );
            let _ = DeleteObject(brush.into());
        }
        for (i, r) in self.regions() {
            let frame = match i.source {
                Source::Live => self.current.as_ref(),
                Source::Photo(id) => self.images.get(&id),
            };
            unsafe {
                gdi_region(hdc, frame, i, r, &self.model);
            }
        }
        let mut c = GdiCanvas(hdc);
        self.model.has_frame = true;
        self.model.draw_base(&mut c);
        for (id, r) in self.model.thumbnail_rects() {
            if let Some(f) = self.thumbnails.get(&id) {
                unsafe {
                    gdi_thumbnail(hdc, f, r);
                }
            }
        }
        self.model.draw_thumbnail_overlays(&mut c);
        self.model.draw_top(&mut c);
        draw_overlay(
            &mut c,
            &self.model,
            &self.session,
            self.drag,
            self.countdown,
        );
        if let (Some((id, _, _)), Some(contact)) = (self.drag, self.contacts.values().next()) {
            if let Some(cell) = self.session.cells().iter().find(|cell| cell.id() == id) {
                let frame = match cell.instance.source {
                    Source::Live => self.current.as_ref(),
                    Source::Photo(id) => self.images.get(&id),
                };
                if let Some(frame) = frame {
                    let r = drag_thumbnail_rect(contact.point);
                    unsafe {
                        gdi_thumbnail(hdc, frame, r);
                    }
                    c.stroke_round_rect(r, 3.0, Color(0xFFFFFFFF), 2.0);
                }
            }
        }
    }
    fn device_change(&mut self, event: u32, name: &str, class: GUID) {
        let open = self.shared.link.lock().unwrap().clone();
        match (event, open) {
            (DBT_DEVICEREMOVECOMPLETE, Some((link, epoch)))
                if layout::device_instance(name) == layout::device_instance(&link) =>
            {
                if let Some(f) = self.current.take() {
                    let _ = self.recycle.send(f.data);
                }
                self.frozen = false;
                self.send(Event::DeviceLost(epoch));
            }
            // Any camera: a Seewo opens by itself, others join the camera list.
            (DBT_DEVICEARRIVAL, None) if class == KSCATEGORY_VIDEO_CAMERA => {
                self.send(Event::RetryTimer)
            }
            _ => {}
        }
    }
}
fn dist(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}
enum Renderer {
    D2d(D2d),
    Gdi,
}
impl Renderer {
    fn create(hwnd: HWND) -> Self {
        let forced = std::env::var("EASICAM_RENDERER")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if forced != "gdi" {
            let drivers: &[(D3D_DRIVER_TYPE, &'static str)] = if forced == "warp" {
                &[(D3D_DRIVER_TYPE_WARP, "d2d/warp")]
            } else {
                &[
                    (D3D_DRIVER_TYPE_HARDWARE, "d2d/hardware"),
                    (D3D_DRIVER_TYPE_WARP, "d2d/warp"),
                ]
            };
            for &(driver, name) in drivers {
                if let Ok(d) = unsafe { D2d::new(hwnd, driver, name) } {
                    return Self::D2d(d);
                }
            }
        }
        Self::Gdi
    }
    fn name(&self) -> &'static str {
        match self {
            Self::D2d(d) => d.name,
            Self::Gdi => "gdi",
        }
    }
}
struct D2d {
    name: &'static str,
    ctx: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    target: Option<ID2D1Bitmap1>,
    bitmap: Option<(ID2D1Bitmap1, u32, u32)>,
    photos: HashMap<u64, (ID2D1Bitmap1, u32, u32)>,
    thumbnails: HashMap<u64, (ID2D1Bitmap1, u32, u32)>,
    write: IDWriteFactory,
    formats: HashMap<u32, IDWriteTextFormat>,
    /// Signalled when the swap chain can take a frame without queueing it behind
    /// others; waiting on it keeps ink one frame behind the pointer at most.
    waitable: Option<HANDLE>,
    swap_flags: u32,
    /// `waitable` was already waited on for the next frame.
    ready: bool,
    ink: InkLayers,
}
impl Drop for D2d {
    fn drop(&mut self) {
        if let Some(h) = self.waitable.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}
const BGRA_IGNORE: D2D1_PIXEL_FORMAT = D2D1_PIXEL_FORMAT {
    format: DXGI_FORMAT_B8G8R8A8_UNORM,
    alphaMode: D2D1_ALPHA_MODE_IGNORE,
};
impl D2d {
    unsafe fn new(hwnd: HWND, driver: D3D_DRIVER_TYPE, name: &'static str) -> Result<Self> {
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
            let device = device.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let ctx = factory
                .CreateDevice(&dxgi)?
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let dxgi_factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let mut desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            };
            // Prefer a waitable flip-discard chain; older systems get the plainer ones.
            let mut created = None;
            for (effect, flags) in [
                (DXGI_SWAP_EFFECT_FLIP_DISCARD, desc.Flags),
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, desc.Flags),
                (DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, 0),
            ] {
                desc.SwapEffect = effect;
                desc.Flags = flags;
                match dxgi_factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None) {
                    Ok(s) => {
                        created = Some(Ok(s));
                        break;
                    }
                    Err(e) => created = Some(Err(e)),
                }
            }
            let swap = created.expect("swap chain attempted")?;
            // The default queue of three frames puts ink 30-50 ms behind the pen
            // while camera frames keep it full. Hold it to one.
            let waitable = if desc.Flags != 0 {
                swap.cast::<IDXGISwapChain2>().ok().and_then(|s2| {
                    s2.SetMaximumFrameLatency(1).ok()?;
                    let h = s2.GetFrameLatencyWaitableObject();
                    (!h.is_invalid()).then_some(h)
                })
            } else {
                None
            };
            if waitable.is_none()
                && let Ok(d1) = dxgi.cast::<IDXGIDevice1>()
            {
                let _ = d1.SetMaximumFrameLatency(1);
            }
            let _ = dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let write = DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut r = Self {
                name,
                ctx,
                swap,
                target: None,
                bitmap: None,
                photos: HashMap::new(),
                thumbnails: HashMap::new(),
                write,
                formats: HashMap::new(),
                waitable,
                swap_flags: desc.Flags,
                ready: false,
                ink: InkLayers::default(),
            };
            r.bind_target()?;
            Ok(r)
        }
    }
    /// Block until the swap chain can take a frame without queueing it, once per
    /// frame. Bounded so a stalled compositor cannot freeze the window.
    fn wait_ready(&mut self) {
        if let (false, Some(h)) = (self.ready, self.waitable) {
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObjectEx(h.0, 100, 1);
            }
        }
        self.ready = true;
    }
    unsafe fn bind_target(&mut self) -> Result<()> {
        unsafe {
            let surface: IDXGISurface = self.swap.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: BGRA_IGNORE,
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let target = self
                .ctx
                .CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.ctx.SetTarget(&target);
            self.target = Some(target);
            Ok(())
        }
    }
    unsafe fn resize(&mut self) -> Result<()> {
        unsafe {
            self.ctx.SetTarget(None::<&ID2D1Image>);
            self.target = None;
            self.swap.ResizeBuffers(
                0,
                0,
                0,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(self.swap_flags as i32),
            )?;
            self.bind_target()
        }
    }
    unsafe fn bitmap_for(ctx: &ID2D1DeviceContext, f: &Frame) -> Result<ID2D1Bitmap1> {
        unsafe {
            let p = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: BGRA_IGNORE,
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let b = ctx.CreateBitmap(
                D2D_SIZE_U {
                    width: f.width,
                    height: f.height,
                },
                None,
                0,
                &p,
            )?;
            b.CopyFromMemory(None, f.data.as_ptr() as *const _, f.width * 4)?;
            Ok(b)
        }
    }
    unsafe fn scene(
        &mut self,
        live: Option<&Frame>,
        upload: bool,
        images: &BTreeMap<u64, Frame>,
        thumbnails: &BTreeMap<u64, Frame>,
        session: &Session,
        model: &Model,
        drag: Option<(u64, Area, bool)>,
        drag_point: Option<Point>,
        countdown: Option<(Instant, u8)>,
        tip: Option<Point>,
    ) -> Result<()> {
        unsafe {
            if let Some(f) = live {
                if !matches!(&self.bitmap,Some((_,w,h))if *w==f.width&&*h==f.height) {
                    self.bitmap = Some((Self::bitmap_for(&self.ctx, f)?, f.width, f.height));
                } else if upload {
                    self.bitmap.as_ref().unwrap().0.CopyFromMemory(
                        None,
                        f.data.as_ptr() as *const _,
                        f.width * 4,
                    )?;
                }
            } else {
                self.bitmap = None;
            }
            self.photos.retain(|id, _| images.contains_key(id));
            for (id, f) in images {
                if !self.photos.contains_key(id) {
                    self.photos
                        .insert(*id, (Self::bitmap_for(&self.ctx, f)?, f.width, f.height));
                }
            }
            self.thumbnails.retain(|id, _| thumbnails.contains_key(id));
            for (id, f) in thumbnails {
                if !self.thumbnails.contains_key(id) {
                    self.thumbnails
                        .insert(*id, (Self::bitmap_for(&self.ctx, f)?, f.width, f.height));
                }
            }
            self.wait_ready();
            let vr = model.video_rect();
            let cells = regions(session, vr);
            // Finished ink goes into its layers first, outside the frame.
            let image = |source: Source| {
                match source {
                    Source::Live => self.bitmap.as_ref(),
                    Source::Photo(id) => self.photos.get(&id),
                }
                .map(|(_, w, h)| (*w as f32, *h as f32))
            };
            let mut c = D2dCanvas {
                ctx: &self.ctx,
                write: &self.write,
                formats: &mut self.formats,
            };
            for (i, r) in &cells {
                if let Some(size) = image(i.source) {
                    self.ink.update(&mut c, self.target.as_ref(), i, *r, size)?;
                }
            }
            self.ink.retain(|id| cells.iter().any(|(i, _)| i.id == id));
            self.ctx.BeginDraw();
            self.ctx.SetTransform(&identity());
            let bg = crate::theme::VIDEO_BG;
            self.ctx.Clear(Some(&D2D1_COLOR_F {
                r: bg.r() as f32 / 255.0,
                g: bg.g() as f32 / 255.0,
                b: bg.b() as f32 / 255.0,
                a: 1.0,
            }));
            for (i, r) in cells {
                self.ctx.PushAxisAlignedClip(
                    &crate::render_canvas::rect(r),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                let texture = match i.source {
                    Source::Live => self.bitmap.as_ref(),
                    Source::Photo(id) => self.photos.get(&id),
                };
                if let Some((bmp, w, h)) = texture {
                    let matrix = transform_matrix(i, r, *w as f32, *h as f32);
                    self.ctx.SetTransform(&matrix);
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&D2D_RECT_F {
                            left: 0.0,
                            top: 0.0,
                            right: *w as f32,
                            bottom: *h as f32,
                        }),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                    self.ctx.SetTransform(&identity());
                    self.ink.draw(&self.ctx, i.id);
                    if let Some(s) = i.pending() {
                        let mut c = D2dCanvas {
                            ctx: &self.ctx,
                            write: &self.write,
                            formats: &mut self.formats,
                        };
                        let tip = tip.filter(|_| i.id == session.current().id);
                        InkView::new(i, r, *w as f32, *h as f32).stroke(&mut c, s, tip);
                    }
                } else {
                    let mut c = D2dCanvas {
                        ctx: &self.ctx,
                        write: &self.write,
                        formats: &mut self.formats,
                    };
                    if i.source == Source::Live {
                        model.draw_live_placeholder(&mut c, r);
                    } else {
                        c.text("正在读取照片…", r, 20.0, Color(0xFFAAAAAA));
                    }
                }
                self.ctx.PopAxisAlignedClip();
            }
            let mut canvas = D2dCanvas {
                ctx: &self.ctx,
                write: &self.write,
                formats: &mut self.formats,
            };
            model.draw_base(&mut canvas);
            for (id, r) in model.thumbnail_rects() {
                if let Some((bmp, w, h)) = self.thumbnails.get(&id) {
                    let dest = fit_rect(*w, *h, r);
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&crate::render_canvas::rect(dest)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
            }
            model.draw_thumbnail_overlays(&mut canvas);
            model.draw_top(&mut canvas);
            draw_overlay(&mut canvas, model, session, drag, countdown);
            if let (Some((id, _, _)), Some(point)) = (drag, drag_point) {
                if let Some(cell) = session.cells().iter().find(|cell| cell.id() == id) {
                    let texture = match cell.instance.source {
                        Source::Live => self.bitmap.as_ref(),
                        Source::Photo(id) => self.photos.get(&id),
                    };
                    if let Some((bmp, w, h)) = texture {
                        let r = drag_thumbnail_rect(point);
                        let dest = fit_rect(*w, *h, r);
                        self.ctx.DrawBitmap(
                            bmp,
                            Some(&crate::render_canvas::rect(dest)),
                            0.9,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            None,
                            None,
                        );
                        canvas.stroke_round_rect(r, 3.0, Color(0xFFFFFFFF), 2.0);
                    }
                }
            }
            self.ctx.EndDraw(None, None)?;
            self.ready = false;
            self.swap.Present(1, DXGI_PRESENT(0)).ok()
        }
    }
}
fn identity() -> Matrix3x2 {
    Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: 0.0,
        M32: 0.0,
    }
}
fn fit_rect(width: u32, height: u32, bounds: Rect) -> Rect {
    let (x, y, w, h) = layout::letterbox(
        width,
        height,
        bounds.w.max(0.0) as u32,
        bounds.h.max(0.0) as u32,
    );
    Rect::new(bounds.x + x as f32, bounds.y + y as f32, w as f32, h as f32)
}
fn drag_thumbnail_rect(point: Point) -> Rect {
    Rect::new(point.x - 90.0, point.y - 112.0, 180.0, 120.0)
}
unsafe fn gdi_thumbnail(hdc: HDC, frame: &Frame, bounds: Rect) {
    unsafe {
        let r = fit_rect(frame.width, frame.height, bounds);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: frame.width as i32,
                biHeight: -(frame.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        StretchDIBits(
            hdc,
            r.x as i32,
            r.y as i32,
            r.w as i32,
            r.h as i32,
            0,
            0,
            frame.width as i32,
            frame.height as i32,
            Some(frame.data.as_ptr().cast()),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}
fn transform_matrix(i: &Instance, r: Rect, w: f32, h: f32) -> Matrix3x2 {
    let t = &i.transform;
    let o = t.image_to_screen(w, h, r.w, r.h, Point { x: 0.0, y: 0.0 });
    let x = t.image_to_screen(w, h, r.w, r.h, Point { x: 1.0, y: 0.0 });
    let y = t.image_to_screen(w, h, r.w, r.h, Point { x: 0.0, y: 1.0 });
    Matrix3x2 {
        M11: x.x - o.x,
        M12: x.y - o.y,
        M21: y.x - o.x,
        M22: y.y - o.y,
        M31: r.x + o.x,
        M32: r.y + o.y,
    }
}
fn regions(session: &Session, vr: Rect) -> Vec<(&Instance, Rect)> {
    if session.comparison_active {
        let full = session.fullscreen_cell_id();
        session
            .cells()
            .iter()
            .filter(|c| full.is_none() || full == Some(c.id()))
            .map(|c| {
                (
                    &c.instance,
                    Rect::new(
                        vr.x + c.area.x * vr.w,
                        vr.y + c.area.y * vr.h,
                        c.area.w * vr.w,
                        c.area.h * vr.h,
                    ),
                )
            })
            .collect()
    } else {
        vec![(session.current(), vr)]
    }
}
thread_local! {
    /// Last mouse sample handed on, as GetMouseMovePointsEx reports it.
    static LAST_MOUSE: std::cell::Cell<Option<(i32, i32, u32)>> =
        const { std::cell::Cell::new(None) };
}

/// The mouse positions since the previous call with their times (ms), oldest
/// first, ending with the one in `lp`. WM_MOUSEMOVE is coalesced while the window is busy drawing; the
/// mouse history still holds every sample. With `replay` false this only marks
/// the current position as seen (a button press).
fn mouse_trail(hwnd: HWND, lp: LPARAM, replay: bool) -> Vec<(Point, f64)> {
    let here = Point {
        x: lp.0 as i16 as f32,
        y: (lp.0 >> 16) as i16 as f32,
    };
    let mut screen = POINT {
        x: here.x as i32,
        y: here.y as i32,
    };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut screen);
    }
    let time = unsafe { GetMessageTime() } as u32;
    // Display points are 16-bit; negative monitor coordinates wrap.
    let input = MOUSEMOVEPOINT {
        x: screen.x & 0xFFFF,
        y: screen.y & 0xFFFF,
        time,
        dwExtraInfo: 0,
    };
    let last = LAST_MOUSE.with(|l| l.replace(Some((input.x, input.y, time))));
    let mut trail = Vec::new();
    if let (true, Some((lx, ly, lt))) = (replay, last) {
        let mut buf = [MOUSEMOVEPOINT::default(); 64];
        let n = unsafe {
            GetMouseMovePointsEx(
                std::mem::size_of::<MOUSEMOVEPOINT>() as u32,
                &input,
                &mut buf,
                GMMP_USE_DISPLAY_POINTS,
            )
        };
        // Newest first, starting with `input` itself.
        for mp in buf.iter().take(n.max(0) as usize).skip(1) {
            if mp.time.wrapping_sub(lt) as i32 <= 0 && (mp.time != lt || (mp.x, mp.y) == (lx, ly)) {
                break;
            }
            let wrap = |v: i32| if v > 32767 { v - 65536 } else { v };
            let mut pt = POINT {
                x: wrap(mp.x),
                y: wrap(mp.y),
            };
            unsafe {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            trail.push((
                Point {
                    x: pt.x as f32,
                    y: pt.y as f32,
                },
                mp.time as f64,
            ));
        }
        trail.reverse();
    }
    trail.push((here, time as f64));
    trail
}

/// Window messages carrying pointer input, handled before a frame is drawn.
fn pump_input(hwnd: HWND) {
    let mut msg = MSG::default();
    for (first, last) in [
        (WM_MOUSEFIRST, WM_MOUSELAST),
        (WM_POINTERUPDATE, WM_POINTERUP),
    ] {
        for _ in 0..256 {
            if !unsafe { PeekMessageW(&mut msg, Some(hwnd), first, last, PM_REMOVE) }.as_bool() {
                break;
            }
            unsafe {
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Maps the ink of one picture, shown in `r`, from image to window pixels.
struct InkView<'a> {
    t: &'a ViewTransform,
    r: Rect,
    image: (f32, f32),
    scale: f32,
}
impl<'a> InkView<'a> {
    fn new(i: &'a Instance, r: Rect, w: f32, h: f32) -> Self {
        let t = &i.transform;
        let (rw, rh) = if t.quarter_turns.is_multiple_of(2) {
            (w, h)
        } else {
            (h, w)
        };
        Self {
            t,
            r,
            image: (w, h),
            scale: (r.w / rw).min(r.h / rh) * t.zoom,
        }
    }
    /// Draw `s` smoothed. `tip` extends it to where the pen is predicted to be
    /// (window coordinates); it is never stored.
    fn stroke(&self, c: &mut dyn Canvas, s: &Stroke, tip: Option<Point>) {
        let (w, h, r) = (self.image.0, self.image.1, self.r);
        let mut p: Vec<_> = s
            .points
            .iter()
            .map(|p| {
                let q = self.t.image_to_screen(w, h, r.w, r.h, *p);
                (q.x + r.x, q.y + r.y)
            })
            .collect();
        if let Some(t) = tip {
            p.push((t.x, t.y));
        }
        c.stroke_path(
            &crate::canvas::smooth(&p, INK_TOLERANCE),
            Color(s.color),
            s.width * self.scale,
        );
    }
}

/// Every stroke of one picture, drawn afresh. `tip` extends the stroke being
/// drawn to where the pen is predicted to be.
fn draw_ink(c: &mut dyn Canvas, i: &Instance, r: Rect, w: f32, h: f32, tip: Option<Point>) {
    let v = InkView::new(i, r, w, h);
    for s in &i.strokes {
        v.stroke(c, s, None);
    }
    if let Some(s) = i.pending() {
        v.stroke(c, s, tip);
    }
}

/// The finished strokes of each picture on screen, drawn once into a bitmap
/// over its region and reused while the strokes and the view stay the same.
/// Tessellating a full board takes 10 ms or more; this way a frame only
/// tessellates the stroke being drawn.
#[derive(Default)]
struct InkLayers(HashMap<u64, InkLayer>);
struct InkLayer {
    bitmap: ID2D1Bitmap1,
    /// Window pixel of the top-left corner, whole so that drawing the bitmap
    /// back does not resample it.
    origin: (f32, f32),
    size: (u32, u32),
    /// What it was drawn for: the view, the region and the picture size.
    view: (ViewTransform, Rect, (f32, f32)),
    /// Ids of the strokes on it, oldest first.
    drawn: Vec<u64>,
}
impl InkLayers {
    /// Bring the layer of `i`, shown in `r`, up to date. Strokes added since
    /// are drawn onto it; any other change (undo, erase, a new view) redraws
    /// it. Call outside a frame; `c.ctx` is left drawing to `target`.
    unsafe fn update(
        &mut self,
        c: &mut D2dCanvas,
        target: Option<&ID2D1Bitmap1>,
        i: &Instance,
        r: Rect,
        image: (f32, f32),
    ) -> Result<()> {
        let view = (i.transform, r, image);
        let old = self.0.get(&i.id);
        if old.is_none() && i.strokes.is_empty() {
            return Ok(());
        }
        let ids = i.strokes.iter().map(|s| s.id);
        let kept = old
            .filter(|l| l.view == view && ids.take(l.drawn.len()).eq(l.drawn.iter().copied()))
            .map(|l| l.drawn.len());
        if kept == Some(i.strokes.len()) {
            return Ok(());
        }
        let origin = (r.x.floor(), r.y.floor());
        let size = (
            (r.right().ceil() - origin.0).max(1.0) as u32,
            (r.bottom().ceil() - origin.1).max(1.0) as u32,
        );
        unsafe {
            let bitmap = match old {
                Some(l) if l.size == size => l.bitmap.clone(),
                _ => c.ctx.CreateBitmap(
                    D2D_SIZE_U {
                        width: size.0,
                        height: size.1,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                        ..Default::default()
                    },
                )?,
            };
            let mut drawn = match (self.0.remove(&i.id), kept) {
                (Some(l), Some(_)) => l.drawn,
                _ => Vec::new(),
            };
            c.ctx.SetTarget(&bitmap);
            c.ctx.BeginDraw();
            c.ctx
                .SetTransform(&Matrix3x2::translation(-origin.0, -origin.1));
            if kept.is_none() {
                c.ctx.Clear(Some(&D2D1_COLOR_F::default()));
            }
            let v = InkView::new(i, r, image.0, image.1);
            for s in &i.strokes[drawn.len()..] {
                v.stroke(c, s, None);
                drawn.push(s.id);
            }
            let done = c.ctx.EndDraw(None, None);
            c.ctx.SetTransform(&identity());
            match target {
                Some(t) => c.ctx.SetTarget(t),
                None => c.ctx.SetTarget(None::<&ID2D1Image>),
            }
            done?;
            self.0.insert(
                i.id,
                InkLayer {
                    bitmap,
                    origin,
                    size,
                    view,
                    drawn,
                },
            );
        }
        Ok(())
    }
    /// Draw the layer of picture `id`, if it has any ink, during a frame.
    unsafe fn draw(&self, ctx: &ID2D1DeviceContext, id: u64) {
        let Some(l) = self.0.get(&id).filter(|l| !l.drawn.is_empty()) else {
            return;
        };
        let (x, y) = l.origin;
        unsafe {
            ctx.DrawBitmap(
                &l.bitmap,
                Some(&D2D_RECT_F {
                    left: x,
                    top: y,
                    right: x + l.size.0 as f32,
                    bottom: y + l.size.1 as f32,
                }),
                1.0,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
                None,
            );
        }
    }
    /// Let go of layers of pictures no longer on screen.
    fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.0.retain(|id, _| keep(*id));
    }
}
fn draw_overlay(
    c: &mut dyn Canvas,
    model: &Model,
    session: &Session,
    drag: Option<(u64, Area, bool)>,
    countdown: Option<(Instant, u8)>,
) {
    if session.comparison_active {
        let vr = model.video_rect();
        let preview = drag.and_then(|(id, area, valid)| {
            if !valid {
                return None;
            }
            let mut candidate = session.clone();
            candidate.apply_drop(id, area).ok()?;
            Some(candidate)
        });
        for (instance, r) in regions(preview.as_ref().unwrap_or(session), vr) {
            c.stroke_round_rect(
                r,
                0.0,
                if Some(instance.id) == session.active_cell_id() {
                    Color(0xFF2F7BF5)
                } else {
                    Color(0xFF777777)
                },
                2.0,
            );
        }
        if let Some((id, area, valid)) = drag {
            let r = Rect::new(
                vr.x + area.x * vr.w,
                vr.y + area.y * vr.h,
                area.w * vr.w,
                area.h * vr.h,
            );
            c.fill_round_rect(
                r,
                0.0,
                if valid {
                    Color(0x552F7BF5)
                } else {
                    Color(0x55D93434)
                },
            );
            if let Some(cell) = session.cells().iter().find(|x| x.id() == id) {
                c.text("拖动中", r, 22.0, Color(0xFFFFFFFF));
                let _ = &cell.instance;
            }
        }
    }
    if let Some((at, s)) = countdown {
        let remain = s.saturating_sub(at.elapsed().as_secs() as u8);
        if remain > 0 {
            let r = model.video_rect();
            c.text(&remain.to_string(), r, 88.0, Color(0xFFFFFFFF));
        }
    }
}
/// The application icon at the system size `metric`; none if it is missing.
unsafe fn app_icon(instance: HINSTANCE, metric: SYSTEM_METRICS_INDEX) -> HICON {
    unsafe {
        let size = GetSystemMetrics(metric);
        LoadImageW(
            Some(instance),
            windows::core::PCWSTR(1 as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default()
    }
}
fn gdi_color(c: Color) -> COLORREF {
    COLORREF(c.r() as u32 | (c.g() as u32) << 8 | (c.b() as u32) << 16)
}
unsafe fn gdi_region(hdc: HDC, frame: Option<&Frame>, i: &Instance, r: Rect, model: &Model) {
    unsafe {
        let save = SaveDC(hdc);
        IntersectClipRect(
            hdc,
            r.x as i32,
            r.y as i32,
            r.right() as i32,
            r.bottom() as i32,
        );
        if let Some(f) = frame {
            let m = transform_matrix(i, r, f.width as f32, f.height as f32);
            SetGraphicsMode(hdc, GM_ADVANCED);
            let _ = SetWorldTransform(
                hdc,
                &XFORM {
                    eM11: m.M11,
                    eM12: m.M12,
                    eM21: m.M21,
                    eM22: m.M22,
                    eDx: m.M31,
                    eDy: m.M32,
                },
            );
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: f.width as i32,
                    biHeight: -(f.height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            SetStretchBltMode(hdc, COLORONCOLOR);
            StretchDIBits(
                hdc,
                0,
                0,
                f.width as i32,
                f.height as i32,
                0,
                0,
                f.width as i32,
                f.height as i32,
                Some(f.data.as_ptr() as *const _),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            let _ = SetWorldTransform(
                hdc,
                &XFORM {
                    eM11: 1.0,
                    eM12: 0.0,
                    eM21: 0.0,
                    eM22: 1.0,
                    eDx: 0.0,
                    eDy: 0.0,
                },
            );
            draw_ink(
                &mut GdiCanvas(hdc),
                i,
                r,
                f.width as f32,
                f.height as f32,
                None,
            );
        } else if i.source == Source::Live {
            model.draw_live_placeholder(&mut GdiCanvas(hdc), r);
        } else {
            GdiCanvas(hdc).text("正在读取照片…", r, 20.0, Color(0xFFAAAAAA));
        }
        let _ = RestoreDC(hdc, save);
    }
}

/// A pointer sample's device time in ms: the high-resolution counter when the
/// driver fills it, else the message tick.
fn pointer_ms(info: &POINTER_INFO) -> f64 {
    if info.PerformanceCount != 0 {
        let mut freq = 0i64;
        if unsafe { QueryPerformanceFrequency(&mut freq) }.is_ok() && freq > 0 {
            return info.PerformanceCount as f64 * 1000.0 / freq as f64;
        }
    }
    info.dwTime as f64
}

/// Direct2D drawn offscreen: ink checks and the frame cost benchmark.
#[cfg(test)]
mod d2d_tests {
    use super::*;
    use crate::theme::Metrics;

    struct Offscreen {
        ctx: ID2D1DeviceContext,
        target: ID2D1Bitmap1,
        write: IDWriteFactory,
        formats: HashMap<u32, IDWriteTextFormat>,
    }

    unsafe fn offscreen(driver: D3D_DRIVER_TYPE, w: u32, h: u32) -> Offscreen {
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
            )
            .unwrap();
            let dxgi: IDXGIDevice = device.unwrap().cast().unwrap();
            let factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
            let ctx = factory
                .CreateDevice(&dxgi)
                .unwrap()
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
                .unwrap();
            let target = ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                        ..Default::default()
                    },
                )
                .unwrap();
            ctx.SetTarget(&target);
            Offscreen {
                ctx,
                target,
                write: DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).unwrap(),
                formats: HashMap::new(),
            }
        }
    }

    /// The target's pixels, top-down BGRA rows.
    unsafe fn pixels(o: &Offscreen, w: u32, h: u32) -> Vec<u8> {
        unsafe {
            let read = o
                .ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: w,
                        height: h,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ
                            | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                        ..Default::default()
                    },
                )
                .unwrap();
            read.CopyFromBitmap(None, &o.target, None).unwrap();
            let map = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut out = Vec::with_capacity(w as usize * h as usize * 4);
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

    /// A frame of the ink of `i` shown in `r` over grey, from `layers` when
    /// given and drawn directly otherwise.
    unsafe fn ink_frame(
        o: &mut Offscreen,
        mut layers: Option<&mut InkLayers>,
        i: &Instance,
        r: Rect,
        size: (u32, u32),
    ) -> Vec<u8> {
        const IMAGE: (f32, f32) = (640.0, 480.0);
        unsafe {
            let mut c = D2dCanvas {
                ctx: &o.ctx,
                write: &o.write,
                formats: &mut o.formats,
            };
            if let Some(l) = layers.as_deref_mut() {
                l.update(&mut c, Some(&o.target), i, r, IMAGE).unwrap();
            }
            o.ctx.BeginDraw();
            o.ctx.Clear(Some(&D2D1_COLOR_F {
                r: 0.3,
                g: 0.4,
                b: 0.5,
                a: 1.0,
            }));
            o.ctx.PushAxisAlignedClip(
                &crate::render_canvas::rect(r),
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
            match layers {
                Some(l) => l.draw(&o.ctx, i.id),
                None => draw_ink(&mut c, i, r, IMAGE.0, IMAGE.1, None),
            }
            o.ctx.PopAxisAlignedClip();
            o.ctx.EndDraw(None, None).unwrap();
            pixels(o, size.0, size.1)
        }
    }

    fn max_difference(a: &[u8], b: &[u8]) -> u8 {
        a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
    }

    /// Ink from its layer looks the same as ink drawn afresh while strokes are
    /// added, undone, erased and cleared and the view changes, in a region
    /// that does not start on a whole pixel.
    #[test]
    fn layered_ink_matches_ink_drawn_directly() {
        unsafe {
            let size = (360, 260);
            let mut o = offscreen(D3D_DRIVER_TYPE_WARP, size.0, size.1);
            let r = Rect::new(10.5, 7.25, 330.0, 240.0);
            let mut s = Session::new();
            s.current_mut().transform.set_zoom(1.3);
            s.current_mut().transform.pan_x = 12.0;
            let blank = ink_frame(&mut o, None, s.current(), r, size);
            let stroke = |s: &mut Session, k: usize, color: u32| {
                let i = s.current_mut();
                let at = |n: usize| Point {
                    x: 40.0 + n as f32 * 9.0,
                    y: 60.0 + k as f32 * 70.0 + 35.0 * (n as f32 * 0.35 + k as f32).sin(),
                };
                i.pen_begin(at(0), color, 3.0 + k as f32);
                for n in 1..60 {
                    i.pen_append(at(n));
                }
                i.pen_end();
            };
            let mut layers = InkLayers::default();
            let mut check = |s: &Session, what: &str| {
                let direct = ink_frame(&mut o, None, s.current(), r, size);
                let layered = ink_frame(&mut o, Some(&mut layers), s.current(), r, size);
                let off = max_difference(&direct, &layered);
                assert!(off <= 3, "{what}: off by {off}");
                direct
            };
            for (k, color) in [0xFFFF1000, 0xFF326ED9, 0x8066D552].into_iter().enumerate() {
                stroke(&mut s, k, color);
            }
            let three = check(&s, "three strokes");
            assert!(max_difference(&three, &blank) > 100, "ink was drawn");
            stroke(&mut s, 3, 0xFF000000);
            check(&s, "one more, added to the layer");
            assert!(s.current_mut().undo());
            assert_eq!(check(&s, "undone"), three);
            let middle = s.current().strokes[1].points[30];
            assert_eq!(s.current_mut().erase_at(middle, 2.0), 1);
            check(&s, "erased");
            s.current_mut().transform.set_zoom(0.8);
            check(&s, "zoomed out");
            s.current_mut().clear();
            assert_eq!(check(&s, "cleared"), blank);
        }
    }

    /// 40 strokes of 400 samples each across a 1920x1080 picture: a full board.
    fn busy_session() -> Session {
        let mut s = Session::new();
        for k in 0..40 {
            let i = s.current_mut();
            let y0 = 40.0 + k as f32 * 25.0;
            i.pen_begin(Point { x: 50.0, y: y0 }, 0xFFFF1000, 3.0);
            for n in 1..400 {
                let x = 50.0 + n as f32 * 4.5;
                i.pen_append(Point {
                    x,
                    y: y0 + (x / 40.0).sin() * 12.0,
                });
            }
            i.pen_end();
        }
        s
    }

    fn time(label: &str, frames: u32, mut frame: impl FnMut()) {
        for _ in 0..10 {
            frame();
        }
        let start = Instant::now();
        for _ in 0..frames {
            frame();
        }
        let ms = start.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!("{label:40} {ms:7.3} ms/frame");
    }

    /// cargo test --release --lib render_cost -- --ignored --nocapture --test-threads=1
    #[test]
    #[ignore]
    fn render_cost() {
        unsafe {
            let (w, h) = (2560u32, 1440u32);
            let mut o = offscreen(D3D_DRIVER_TYPE_HARDWARE, w, h);
            let mut model = Model::new(Metrics::for_window(120, w));
            model.resize(w as f32, h as f32);
            model.has_frame = true;
            let session = busy_session();
            let rect = Rect::new(0.0, 0.0, w as f32, h as f32);
            let frame = vec![128u8; 1920 * 1080 * 4];
            let video = o
                .ctx
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: 1920,
                        height: 1080,
                    },
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: BGRA_IGNORE,
                        dpiX: 96.0,
                        dpiY: 96.0,
                        ..Default::default()
                    },
                )
                .unwrap();
            // Split the ink cost: smoothing alone, and stroking raw vs smoothed points.
            let screen: Vec<Vec<(f32, f32)>> = session
                .current()
                .visible_strokes()
                .map(|s| {
                    s.points
                        .iter()
                        .map(|p| (p.x * 2560.0 / 1920.0, p.y * 2560.0 / 1920.0))
                        .collect()
                })
                .collect();
            time("smooth() only (CPU)", 120, || {
                for p in &screen {
                    std::hint::black_box(crate::canvas::smooth(p, INK_TOLERANCE));
                }
            });
            let smoothed: Vec<_> = screen
                .iter()
                .map(|p| crate::canvas::smooth(p, INK_TOLERANCE))
                .collect();
            let count = |sets: &[Vec<(f32, f32)>]| sets.iter().map(Vec::len).sum::<usize>();
            println!("points: {} sampled, {} smoothed", count(&screen), count(&smoothed));
            for (label, sets) in [("stroke raw points", &screen), ("stroke smoothed points", &smoothed)] {
                time(label, 120, || {
                    o.ctx.BeginDraw();
                    o.ctx.Clear(None);
                    let mut c = D2dCanvas {
                        ctx: &o.ctx,
                        write: &o.write,
                        formats: &mut o.formats,
                    };
                    for p in sets.iter() {
                        c.stroke_path(p, Color(0xFFFF1000), 4.0);
                    }
                    o.ctx.EndDraw(None, None).unwrap();
                });
            }
            #[derive(Clone, Copy, PartialEq)]
            enum Ink {
                None,
                /// Every stroke tessellated each frame, as before the layers.
                Direct,
                /// From an up-to-date layer.
                Cached,
                /// The layer redrawn every frame, as while panning.
                Moving,
            }
            let mut layers = InkLayers::default();
            let mut moving = session.clone();
            let mut run = |label: &str, ui: bool, ink: Ink, upload: bool| {
                time(label, 120, || {
                    if upload {
                        video
                            .CopyFromMemory(None, frame.as_ptr() as *const _, 1920 * 4)
                            .unwrap();
                    }
                    let shown = if ink == Ink::Moving {
                        let t = &mut moving.current_mut().transform;
                        t.pan_x = 1.0 - t.pan_x;
                        moving.current()
                    } else {
                        session.current()
                    };
                    if matches!(ink, Ink::Cached | Ink::Moving) {
                        let mut c = D2dCanvas {
                            ctx: &o.ctx,
                            write: &o.write,
                            formats: &mut o.formats,
                        };
                        layers
                            .update(&mut c, Some(&o.target), shown, rect, (1920.0, 1080.0))
                            .unwrap();
                    }
                    o.ctx.BeginDraw();
                    o.ctx.Clear(None);
                    if upload {
                        o.ctx.DrawBitmap(
                            &video,
                            Some(&crate::render_canvas::rect(rect)),
                            1.0,
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            None,
                            None,
                        );
                    }
                    let mut c = D2dCanvas {
                        ctx: &o.ctx,
                        write: &o.write,
                        formats: &mut o.formats,
                    };
                    match ink {
                        Ink::Direct => draw_ink(&mut c, shown, rect, 1920.0, 1080.0, None),
                        Ink::Cached | Ink::Moving => layers.draw(&o.ctx, shown.id),
                        Ink::None => {}
                    }
                    if ui {
                        model.draw(&mut c);
                    }
                    o.ctx.EndDraw(None, None).unwrap();
                });
            };
            run("clear only", false, Ink::None, false);
            run("toolbar", true, Ink::None, false);
            run("ink: every stroke each frame", false, Ink::Direct, false);
            run("ink: from its layer", false, Ink::Cached, false);
            run("ink: layer redrawn (panning)", false, Ink::Moving, false);
            run("video upload + draw (1080p)", false, Ink::None, true);
            run("all, ink from its layer", true, Ink::Cached, true);
        }
    }
}
