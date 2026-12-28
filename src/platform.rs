//! The real platform layer: Media Foundation capture thread plus the presenter window.
//!
//! [`LivePlatform::perform`] never blocks. Device effects go to the capture thread,
//! which owns COM/MF, the [`Camera`] and the [`FramePool`]; window effects are posted
//! to the UI thread ([`crate::view`]). Results come back to the main loop as events
//! tagged with the activation epoch, so a stale result is ignored by the state machine.
//!
//! A watcher thread checks that the UI thread still takes messages; a ping is
//! answered only while it does ([`Platform::responsive`]).

use crate::device_control::{FocusCommand, FocusState, LightState, PictureMode};
use crate::device_keys::{KeyReceiver, LightAction};
use crate::doc_scan::desk;
use crate::ipc::Command;
use crate::mf::{self, Camera, MfThread, Read};
use crate::pool::FramePool;
use crate::resident::{Heartbeat, Msg, Platform};
use crate::software_focus::{
    AutoWatch, Burst, CalibrationRun, Decision, Lens, SHUTTER_TIMEOUT, Search,
};
use crate::state::{Effect, Event};
use crate::still::{self, Calibration, Correction};
use crate::storage::{FocusChange, Pixels, SoftwareFocusSettings};
use crate::view::{LiveFrame, OpenCamera, Shared, View, WM_APP_DEVICE, WM_APP_FRAME, WM_APP_HIDE};
use crate::view::{SignalSource, WM_APP_FOCUS, WM_APP_KEYS};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL};

/// Frames in flight: one being filled, one waiting in [`Shared::frame`], one on screen.
const POOL_FRAMES: usize = 3;

/// How long the UI thread may take no message before a ping goes unanswered and
/// the launcher restarts the process. As long as Windows waits before it calls
/// a window 未响应, so a slow start, draw or dialog is not taken for a hang.
const UI_HANG: Duration = Duration::from_secs(5);
/// How often the watcher sends the UI thread a message, and how long it waits
/// for it to be taken.
const UI_CHECK_EVERY: Duration = Duration::from_millis(500);
const UI_CHECK_WAIT: Duration = Duration::from_secs(1);
/// How long a ping waits for the UI thread itself when the watcher has not seen
/// it for [`UI_HANG`] (after sleep, say), within the launcher's 200 ms.
const UI_CONFIRM_WAIT: Duration = Duration::from_millis(100);
/// 给采集线程留出关闭设备的时间，驱动卡死时进程仍可退出。
const CAPTURE_EXIT_WAIT: Duration = Duration::from_secs(3);
const HID_RELEASE_WAIT: Duration = Duration::from_secs(2);

enum Cmd {
    BeginSession(usize),
    EndSession,
    Activate(u32),
    Deactivate,
    Start,
    Stop,
    Quit,
    /// Answer Pong once everything queued before has been done.
    ReleaseBarrier(Sender<Command>),
    Control(usize, DeviceCommand),
}

/// Per-session camera commands sent from the view to the capture owner thread.
#[derive(Debug, Clone)]
pub enum DeviceCommand {
    SelectCamera(usize),
    /// 系统设备通知也在窗口隐藏时刷新列表。
    RefreshDevices(Option<String>),
    Video(String, crate::storage::VideoPreference),
    PreviewMinimized(bool),
    Light,
    Brightness(i32),
    AutoBrightness,
    TextMode,
    ImageMode,
    DynamicMode,
    /// 只对提交请求时打开的那一台设备读写。
    Focus(FocusCommand, Arc<LightState>),
    SoftwareFocus(SoftwareFocusSettings, Option<String>),
    MeasureDesk(Arc<LightState>),
    CompareDesk(Arc<LightState>),
    Fit(Arc<LightState>, u16, i32),
    Desk(String, Option<Calibration>),
    Still(Arc<LightState>, Sender<Shot>),
    /// 切换信号源或采集档位后清空切换前排队的帧。
    Boundary(Arc<std::sync::atomic::AtomicBool>),
}

pub struct LivePlatform {
    capture: Sender<Cmd>,
    window_session: usize,
    from_whiteboard: bool,
    thread: Option<JoinHandle<()>>,
    capture_done: Receiver<()>,
    control_forwarder: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    /// When the UI thread last took a message from the watcher.
    ui_heartbeat: Arc<Heartbeat>,
    /// Hung up on drop to end the watcher.
    ui_watch_stop: Option<Sender<()>>,
    ui_watch: Option<JoinHandle<()>>,
    // 先通知采集线程退出，再关闭窗口。
    view: View,
}

impl LivePlatform {
    pub fn new(inbox: Sender<Msg>) -> io::Result<Self> {
        Self::new_with_settings(inbox, crate::storage::Settings::default())
    }

    pub fn new_with_settings(
        inbox: Sender<Msg>,
        settings: crate::storage::Settings,
    ) -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        shared
            .enhancement
            .lock()
            .unwrap()
            .configure(settings.enhancement);
        shared
            .auto_denoise
            .store(settings.auto_denoise, Ordering::Release);
        shared
            .detailed_logging
            .store(settings.detailed_logging, Ordering::Relaxed);
        let view = View::spawn(inbox.clone(), shared.clone())?;
        let ui_heartbeat = Arc::new(Heartbeat::default());
        let (ui_watch_stop, stop) = channel();
        let window = view.handle().raw();
        let heart = ui_heartbeat.clone();
        let ui_watch = thread::Builder::new()
            .name("ui-watch".into())
            .spawn(move || {
                watch_window(window, &heart, &stop, UI_CHECK_EVERY, UI_CHECK_WAIT);
            })?;
        let (capture, cmds) = channel();
        let (controls, control_rx) = channel();
        *shared.controls.lock().unwrap() = Some(controls);
        let control_capture = capture.clone();
        let control_forwarder = thread::Builder::new()
            .name("device-controls".into())
            .spawn(move || {
                while let Ok((session, control)) = control_rx.recv() {
                    if control_capture
                        .send(Cmd::Control(session, control))
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        let handle = view.handle();
        let capture_shared = shared.clone();
        let light_shared = Arc::downgrade(&shared);
        let keys = match KeyReceiver::start(
            move || handle.post(WM_APP_KEYS),
            move |light, success| {
                if let Some(shared) = light_shared.upgrade() {
                    let active = shared.link.lock().unwrap();
                    if active
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(&active.light, light))
                    {
                        *shared.status.lock().unwrap() = light_status(success).into();
                        handle.post(WM_APP_DEVICE);
                    }
                }
            },
        ) {
            Ok(keys) => Some(Arc::new(keys)),
            Err(e) => {
                crate::diagnostic!("could not start physical-key worker: {e}");
                None
            }
        };
        *shared.camera_keys.lock().unwrap() = keys.clone();
        let (done, capture_done) = channel();
        let thread = thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                let _done = done;
                Capture {
                    inbox,
                    shared: capture_shared,
                    view: handle,
                    cam: None,
                    epoch: 0,
                    pool: None,
                    perf: crate::perf::Meter::new("capture"),
                    window_session: None,
                    keys,
                    source_ids: HashMap::new(),
                    selection: CameraSelection::new(settings.device_link.clone()),
                    settings,
                    picture_mode: None,
                    stalled: Default::default(),
                    desk_map: None,
                    measuring: None,
                    drift: Default::default(),
                    compare_until: None,
                    exposure: None,
                    lens: Default::default(),
                    denoise: Default::default(),
                    enhancer: Default::default(),
                    shutter: None,
                    focus_managed: false,
                    focus_search: None,
                    fit: None,
                    watch: None,
                    deferred_focus: None,
                    focus_restore: None,
                    preview_started: Instant::now(),
                }
                .run(cmds)
            })?;
        Ok(Self {
            capture,
            window_session: 0,
            from_whiteboard: false,
            thread: Some(thread),
            capture_done,
            control_forwarder: Some(control_forwarder),
            shared,
            ui_heartbeat,
            ui_watch_stop: Some(ui_watch_stop),
            ui_watch: Some(ui_watch),
            view,
        })
    }
}

impl Platform for LivePlatform {
    fn ready_for_upgrade(&mut self) -> bool {
        // HideWindow 通过消息投递，原生对话框可能暂缓实际隐藏。
        let hwnd = HWND(self.view.handle().raw() as *mut _);
        self.responsive()
            && !self.shared.scanning.load(Ordering::Acquire)
            && !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) }.as_bool()
    }

    fn raise_window(&mut self) {
        self.view.handle().post_show(None, self.from_whiteboard);
    }

    fn set_perf_logging(&mut self, enabled: bool) {
        self.shared.perf_logging.store(enabled, Ordering::Relaxed);
    }

    fn camera_retry(&self, attempt: u32, delay: Duration) {
        if self.shared.logging_enabled() {
            crate::diagnostic!("camera retry attempt={attempt} delay={delay:?}");
        }
    }

    fn set_whiteboard_launch(&mut self, from_whiteboard: bool) {
        self.from_whiteboard = from_whiteboard;
    }

    fn after_release(&mut self, reply: Sender<Command>) {
        // The capture thread closes the camera in order; without it there is
        // no answer, and the pipe gives up on the release.
        let _ = self.capture.send(Cmd::ReleaseBarrier(reply));
    }
    fn responsive(&mut self) -> bool {
        let quiet = self.ui_heartbeat.since();
        if quiet < UI_HANG {
            return true;
        }
        // The watcher may itself have been held up, by sleep for one.
        if takes_messages(self.view.handle().raw(), UI_CONFIRM_WAIT) {
            self.ui_heartbeat.beat();
            return true;
        }
        crate::diagnostic!("UI thread took no message for {quiet:?}: ping left unanswered");
        false
    }
    fn perform(&mut self, effect: Effect) {
        let cmd = match effect {
            Effect::ShowWindow => {
                self.window_session = self.window_session.wrapping_add(1);
                let _ = self.capture.send(Cmd::BeginSession(self.window_session));
                return self
                    .view
                    .handle()
                    .post_show(Some(self.window_session), self.from_whiteboard);
            }
            Effect::HideWindow => {
                let _ = self.capture.send(Cmd::EndSession);
                return self.view.handle().post(WM_APP_HIDE);
            }
            Effect::ActivateDevice(e) => Cmd::Activate(e),
            Effect::DeactivateDevice => Cmd::Deactivate,
            Effect::StartStream => Cmd::Start,
            Effect::StopStream => Cmd::Stop,
            Effect::ScheduleRetry(_) | Effect::CancelRetry => return,
        };
        let _ = self.capture.send(cmd);
    }
}

impl Drop for LivePlatform {
    fn drop(&mut self) {
        self.ui_watch_stop = None;
        if let Some(t) = self.ui_watch.take() {
            let _ = t.join();
        }
        *self.shared.controls.lock().unwrap() = None;
        let _ = self.capture.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            if self.capture_done.recv_timeout(CAPTURE_EXIT_WAIT) == Err(RecvTimeoutError::Timeout) {
                crate::diagnostic!("capture thread did not shut down in {CAPTURE_EXIT_WAIT:?}");
            } else {
                let _ = t.join();
            }
        }
        if let Some(t) = self.control_forwarder.take() {
            let _ = t.join();
        }
    }
}

/// Whether the thread of `window` takes a message sent to it within `wait`. A
/// thread that looks for messages takes sent ones, in modal dialogs too.
fn takes_messages(window: isize, wait: Duration) -> bool {
    let wait = wait.as_millis().min(u32::MAX as u128) as u32;
    // SAFETY: a stale or destroyed handle only makes the call fail.
    let sent = unsafe {
        SendMessageTimeoutW(
            HWND(window as *mut _),
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            wait,
            None,
        )
    };
    sent.0 != 0
}

/// Beat `heart` each time the thread of `window` takes a message, checking
/// `every` so often, until `stop` hangs up.
fn watch_window(
    window: isize,
    heart: &Heartbeat,
    stop: &Receiver<()>,
    every: Duration,
    wait: Duration,
) {
    loop {
        if takes_messages(window, wait) {
            heart.beat();
        }
        if !matches!(stop.recv_timeout(every), Err(RecvTimeoutError::Timeout)) {
            return;
        }
    }
}

struct CameraSelection {
    presenter: Option<String>,
    manual: Option<String>,
}

impl CameraSelection {
    fn new(saved: Option<String>) -> Self {
        Self {
            presenter: saved.filter(|link| crate::camera::presenter_model(link).is_some()),
            manual: None,
        }
    }

    fn select(&mut self, link: String) {
        if crate::camera::presenter_model(&link).is_some() {
            self.presenter = Some(link);
            self.manual = None;
        } else {
            self.manual = Some(link);
        }
    }

    fn end_session(&mut self) {
        self.manual = None;
    }

    fn index<'a>(
        &self,
        mut devices: impl Iterator<Item = (&'a str, bool)> + Clone,
    ) -> Option<usize> {
        let find = |wanted: &String| {
            devices
                .clone()
                .position(|(link, _)| crate::camera::same_link(wanted, link))
        };
        self.manual
            .as_ref()
            .and_then(find)
            .or_else(|| self.presenter.as_ref().and_then(find))
            .or_else(|| devices.position(|(_, presenter)| presenter))
    }
}

pub enum Shot {
    Preview(Pixels, bool),
    Full(Pixels, Correction),
}
struct Shutter {
    tx: Sender<Shot>,
    started: Instant,
    burst: Burst,
    best: Option<Pixels>,
}
enum Exposure {
    Photo(Sender<Shot>, Correction),
    Calibrate(desk::Corners, desk::Reference),
}

struct Capture {
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    view: crate::view::ViewHandle,
    cam: Option<Camera>,
    /// Epoch of the open camera.
    epoch: u32,
    pool: Option<FramePool>,
    /// How long reading (waiting, decoding) and converting each frame takes.
    perf: crate::perf::Meter,
    window_session: Option<usize>,
    keys: Option<Arc<KeyReceiver>>,
    source_ids: HashMap<String, usize>,
    selection: CameraSelection,
    settings: crate::storage::Settings,
    picture_mode: Option<PictureMode>,
    stalled: (String, Vec<crate::camera::Format>),
    desk_map: Option<desk::DeskMap>,
    measuring: Option<desk::Reference>,
    drift: (f32, Option<f32>),
    compare_until: Option<Instant>,
    exposure: Option<Exposure>,
    shutter: Option<Shutter>,
    lens: Lens,
    denoise: crate::denoise::Temporal,
    enhancer: crate::enhance::Processor,
    focus_managed: bool,
    focus_search: Option<Search>,
    fit: Option<CalibrationRun>,
    watch: Option<AutoWatch>,
    deferred_focus: Option<(SoftwareFocusSettings, Option<String>)>,
    focus_restore: Option<i32>,
    preview_started: Instant,
}

#[derive(Default)]
struct PreviewDemand {
    requested: bool,
    minimized: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PreviewChange {
    Suspend,
    Resume,
}

impl PreviewDemand {
    fn active(&self) -> bool {
        self.requested && !self.minimized
    }

    fn set_minimized(&mut self, minimized: bool) -> Option<PreviewChange> {
        let was_active = self.active();
        self.minimized = minimized;
        match (was_active, self.active()) {
            (true, false) => Some(PreviewChange::Suspend),
            (false, true) => Some(PreviewChange::Resume),
            _ => None,
        }
    }
}

/// 暂停、重开和断流后的第一帧都会重建观察窗口，避免把暂停时间算作稳定出流。
struct StreamStability {
    start: Instant,
    last: Instant,
}

impl StreamStability {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            last: now,
        }
    }

    fn observe(&mut self, now: Instant) -> bool {
        if now.duration_since(self.last) > Duration::from_secs(1) {
            self.start = now;
        }
        self.last = now;
        now.duration_since(self.start) >= Duration::from_secs(5)
    }
}

#[test]
fn long_frame_gap_restarts_stability_window() {
    let t = Instant::now();
    let mut s = StreamStability::new(t);
    for second in [1, 2, 3, 4, 6, 7, 8, 9, 10] {
        assert!(!s.observe(t + Duration::from_secs(second)));
    }
    assert!(s.observe(t + Duration::from_secs(11)));
}

impl Capture {
    fn send(&self, event: Event) {
        if self.shared.logging_enabled() {
            crate::diagnostic!("camera epoch={} event={event:?}", self.epoch);
        }
        let _ = self.inbox.send(Msg::Event(event));
    }

    fn run(mut self, cmds: Receiver<Cmd>) {
        let _mf = match MfThread::init() {
            Ok(m) => Some(m),
            Err(e) => {
                crate::diagnostic!("media foundation unavailable: {e}");
                None
            }
        };
        let mf_ok = _mf.is_some();
        let mut preview = PreviewDemand::default();
        let mut streaming = false;
        let mut awaiting_first = false;
        let mut stability = None;
        loop {
            // 空闲时等待命令，出流时在读帧的间隙处理命令。
            let cmd = if streaming {
                match cmds.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => Some(Cmd::Quit),
                }
            } else {
                Some(cmds.recv().unwrap_or(Cmd::Quit))
            };
            if cmd.is_none() && !streaming {
                continue;
            }
            match cmd {
                Some(Cmd::Quit) => break,
                Some(Cmd::ReleaseBarrier(reply)) => {
                    preview.requested = false;
                    if self.cam.is_some() {
                        streaming = false;
                        awaiting_first = false;
                        self.close();
                    }
                    if self
                        .keys
                        .as_ref()
                        .is_none_or(|keys| keys.wait_closed(HID_RELEASE_WAIT))
                    {
                        let _ = reply.send(Command::Pong);
                    } else {
                        crate::diagnostic!("camera HID did not close in {HID_RELEASE_WAIT:?}");
                    }
                }
                Some(Cmd::BeginSession(session)) => {
                    self.window_session = Some(session);
                    preview = PreviewDemand::default();
                }
                Some(Cmd::EndSession) => {
                    self.stop_measuring();
                    self.shared.scanning.store(false, Ordering::Release);
                    self.pause_focus();
                    self.window_session = None;
                    preview = PreviewDemand::default();
                    self.selection.end_session();
                    streaming = false;
                    awaiting_first = false;
                    let non_presenter =
                        self.shared
                            .link
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|active| {
                                crate::camera::presenter_model(&active.path).is_none()
                            });
                    if non_presenter {
                        self.close();
                        self.update_status("展台已断开".into());
                        self.send(Event::DeviceLost(self.epoch));
                    }
                }
                Some(Cmd::Control(_, DeviceCommand::RefreshDevices(removed))) => {
                    if mf_ok {
                        let had_camera = self.cam.is_some();
                        self.refresh_devices(
                            removed.as_deref(),
                            &mut streaming,
                            &mut awaiting_first,
                        );
                        if had_camera && self.cam.is_none() {
                            preview.requested = false;
                        }
                    }
                }
                Some(Cmd::Control(_, DeviceCommand::Desk(key, corners))) => {
                    still::save(&mut self.settings.desk_calibration, &key, corners);
                    if let Some(cam) = self.cam.as_ref()
                        && self
                            .shared
                            .link
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|c| c.desk_key() == Some(key.as_str()))
                    {
                        self.desk_map = corners
                            .and_then(|q| desk::DeskMap::build(cam.width, cam.height, q.preview));
                        self.desk_status(
                            if self.desk_map.is_some() && corners.is_some_and(|q| q.photo.is_some())
                            {
                                "已分别校正预览和高清照片。移动镜头后请重新标定。"
                            } else if self.desk_map.is_some() {
                                "已启用本分辨率的桌面校正。移动镜头后请重新标定。"
                            } else if corners.is_none() {
                                "已恢复原画。平放整张 A4 纸，四边留空后校正。"
                            } else {
                                "无法建立校正表，使用原画。"
                            },
                        );
                    }
                }
                Some(Cmd::Control(_, DeviceCommand::SoftwareFocus(settings, recalibrated))) => {
                    self.configure_software_focus(settings, recalibrated.as_deref());
                }
                Some(Cmd::Control(session, DeviceCommand::PreviewMinimized(minimized))) => {
                    if self.window_session == Some(session) {
                        match preview.set_minimized(minimized) {
                            Some(PreviewChange::Suspend) => {
                                streaming = false;
                                awaiting_first = false;
                                if !self.pause_preview() {
                                    preview.requested = false;
                                } else {
                                    crate::diagnostic!(
                                        "capture preview suspended; frame pool released"
                                    );
                                }
                            }
                            Some(PreviewChange::Resume) => {
                                streaming = self.start_preview(mf_ok);
                                awaiting_first = streaming;
                                preview.requested = streaming;
                                if streaming {
                                    crate::diagnostic!("capture preview resumed");
                                }
                            }
                            None => {}
                        }
                    }
                }
                Some(Cmd::Control(session, command)) => {
                    if self.window_session == Some(session) {
                        let had_camera = self.cam.is_some();
                        self.control(command, &mut streaming, &mut awaiting_first);
                        if had_camera && self.cam.is_none() {
                            preview.requested = false;
                        }
                    }
                }
                Some(Cmd::Activate(e)) => {
                    preview.requested = false;
                    streaming = false;
                    self.close();
                    self.epoch = e;
                    if !mf_ok || !self.open(e) {
                        self.send(Event::DeviceFailed(e));
                    }
                }
                Some(Cmd::Deactivate) => {
                    preview.requested = false;
                    streaming = false;
                    self.close();
                    self.update_status("展台已断开".into());
                }
                Some(Cmd::Start) => {
                    preview.requested = true;
                    if preview.active() {
                        streaming = self.start_preview(mf_ok);
                        awaiting_first = streaming;
                        preview.requested = streaming;
                    }
                }
                Some(Cmd::Stop) => {
                    preview.requested = false;
                    streaming = false;
                    awaiting_first = false;
                    self.pause_preview();
                }
                None => match self.read_one() {
                    Read::Frame => {
                        if std::mem::take(&mut awaiting_first) {
                            if self.shared.logging_enabled() {
                                crate::diagnostic!(
                                    "camera epoch={} preview_to_first_frame={:?}",
                                    self.epoch,
                                    self.preview_started.elapsed()
                                );
                            }
                            self.stalled.1.clear();
                            self.send(Event::FirstFrame(self.epoch));
                            stability = Some(StreamStability::new(Instant::now()));
                        } else if stability
                            .as_mut()
                            .is_some_and(|s| s.observe(Instant::now()))
                        {
                            stability = None;
                            self.send(Event::StreamStable(self.epoch));
                        }
                    }
                    Read::Nothing => {}
                    Read::Lost => {
                        if awaiting_first {
                            self.mark_stalled();
                        }
                        preview.requested = false;
                        self.send(Event::DeviceLost(self.epoch));
                        self.update_status("展台已断开，正在重连…".into());
                        self.close();
                        let _ = self.enumerate();
                        awaiting_first = false;
                        streaming = false;
                    }
                },
            }
        }
        self.close();
    }

    fn mark_stalled(&mut self) {
        if let Some(cam) = &self.cam {
            if self.stalled.1.len() >= cam.formats.len() || self.stalled.1.contains(&cam.native) {
                self.stalled.1.clear();
            }
            self.stalled.1.push(cam.native);
            crate::diagnostic!("档位 {:?} 未取得首帧，下轮优先尝试其他档位", cam.native);
        }
    }

    fn open(&mut self, epoch: u32) -> bool {
        let devices = match self.enumerate() {
            Ok(devs) => devs,
            Err(e) => {
                crate::diagnostic!("enumerate failed: {e}");
                self.update_status(format!("无法获取展台列表：{e}"));
                return false;
            }
        };
        // 本次会话可手动使用其他摄像头，自动选择只考虑展台。
        let index = self
            .selection
            .index(devices.iter().map(|d| (d.link.as_str(), d.model.is_some())));
        let any_camera = !devices.is_empty();
        let Some(dev) = index.and_then(|i| devices.into_iter().nth(i)) else {
            *self.shared.formats.lock().unwrap() = Vec::new();
            self.update_status(if any_camera {
                "未找到希沃展台，可在侧栏“展台”页选择摄像头".into()
            } else {
                "未连接展台，请检查 USB 连接".into()
            });
            return false;
        };
        if !crate::camera::presenter(&dev.link).is_some_and(|p| p.text.is_some()) {
            self.picture_mode = None;
        }
        let light = Arc::new(crate::device_control::LightState::default());
        if !crate::camera::same_link(&dev.link, &self.stalled.0) {
            self.stalled = (dev.link.clone(), Vec::new());
        }
        let pref = self.settings.video_for(&dev.link);
        let saved_focus = self.saved_focus(&dev.link);
        let opened = if is_dynamic(self.picture_mode) {
            Camera::open_dynamic(&dev, saved_focus, &self.stalled.1)
        } else {
            Camera::open_preview(
                &dev,
                pref.resolution,
                pref.high,
                saved_focus,
                &self.stalled.1,
            )
        };
        let cam = match opened.and_then(|cam| {
            // 打开后保持常驻，收到 StartStream 再出流。
            cam.pause()?;
            Ok(cam.with_light_state(light.clone()))
        }) {
            Ok(cam) => cam,
            Err(e) => {
                crate::diagnostic!("open {} failed: {e}", dev.name);
                self.update_status(format!("无法打开 {}，请检查设备是否被占用：{e}", dev.name));
                return false;
            }
        };
        crate::diagnostic!(
            "opened {} ({}): native {:?} {}x{} @ {}/{}, output {}x{}",
            dev.name,
            dev.model.unwrap_or("?"),
            cam.native.subtype,
            cam.native.width,
            cam.native.height,
            cam.native.fps_num,
            cam.native.fps_den,
            cam.width,
            cam.height
        );
        if self.shared.logging_enabled()
            && let Some(profile) = cam.presenter
        {
            let (vid, pid) = profile.video;
            crate::diagnostic!(
                "camera {} usb={vid:04X}:{pid:04X} resolution={:?} high={} dynamic={} formats={:?}",
                profile.name,
                pref.resolution,
                pref.high,
                is_dynamic(self.picture_mode),
                cam.formats
            );
        }
        let mut sizes = cam
            .formats
            .iter()
            .map(|f| (f.width, f.height))
            .collect::<Vec<_>>();
        sizes.sort_unstable_by_key(|&(w, h)| std::cmp::Reverse((u64::from(w) * u64::from(h), w)));
        sizes.dedup();
        *self.shared.formats.lock().unwrap() = sizes;
        let photo = cam
            .still_size()
            .map(|(w, h)| format!("，独立抓拍 {w} × {h}"))
            .unwrap_or_default();
        self.update_status(format!(
            "已连接 {}（{} × {}{photo}）",
            dev.name, cam.width, cam.height
        ));
        let focus = cam.read_focus().ok();
        self.focus_managed =
            focus.is_some_and(|state| saved_focus.is_some_and(|value| state.matches_manual(value)));
        // 部分驱动在开始出流时会重置模式。首帧后确认一次，再开始看画面。
        self.lens.moved(Instant::now(), saved_focus.is_none());
        self.focus_restore = saved_focus;
        let profile_key = desk::key(&dev.link, cam.width, cam.height);
        let can_correct = cam.presenter.is_some_and(|p| p.trapezoid);
        let desk_key = can_correct.then_some(profile_key.as_str());
        let saved = desk_key.and_then(|k| self.settings.desk_calibration.get(k));
        self.desk_map = saved.and_then(|q| desk::DeskMap::build(cam.width, cam.height, *q));
        let desk_status = if desk_key.is_none() {
            ""
        } else if self.desk_map.is_some() {
            match cam
                .still_size()
                .map(|size| still::correction(&self.settings.desk_calibration, desk_key, size))
            {
                Some(Correction::PreviewOnly) => {
                    "已校正预览。请重新用 A4 纸校正，启用独立高清拍照。"
                }
                Some(Correction::Apply(_)) => "已分别校正预览和高清照片。移动镜头后请重新标定。",
                _ => "已启用本分辨率的桌面校正。移动镜头后请重新标定。",
            }
        } else if saved.is_some() {
            "无法加载校正，请重新标定。"
        } else {
            "平放整张 A4 纸，四边留空、保持静止。仅应用于当前分辨率。"
        };
        *self.shared.link.lock().unwrap() = Some(OpenCamera {
            path: dev.link.clone(),
            profile_key,
            can_correct,
            desk_status,
            measuring: false,
            still_size: cam.still_size(),
            epoch,
            light: light.clone(),
            focus,
            focus_error: saved_focus.is_some() && !self.focus_managed,
        });
        if let Some(keys) = &self.keys
            && cam.presenter.is_some_and(|p| p.hid_pid.is_some())
        {
            keys.select(Some((&dev.link, light)));
        }
        self.epoch = epoch;
        self.shared
            .enhancement
            .lock()
            .unwrap()
            .open_stream(cam.native.fps_num, cam.native.fps_den);
        self.cam = Some(cam);
        if saved_focus.is_none() {
            self.wait_for_initial_focus(focus);
        }
        if let Some(mode) = self.picture_mode {
            self.apply_picture_mode(mode);
        }
        self.view.post(WM_APP_DEVICE);
        self.send(Event::DeviceReady(epoch));
        true
    }

    fn desk_status(&self, status: &'static str) {
        if let Some(c) = self.shared.link.lock().unwrap().as_mut() {
            c.desk_status = status;
            c.measuring = self.fit.is_some()
                || self.measuring.is_some()
                || matches!(self.exposure, Some(Exposure::Calibrate(..)));
        }
        self.view.post(WM_APP_DEVICE);
    }

    fn finish_measurement(&self, result: Result<Calibration, &'static str>) {
        if let Some(c) = self.shared.link.lock().unwrap().as_mut() {
            c.measuring = false;
            c.desk_status = match result {
                Ok(corners) => {
                    if let Some(key) = c.desk_key().map(str::to_owned) {
                        *self.shared.desk_sample.lock().unwrap() = Some(crate::view::DeskSample {
                            device: c.light.clone(),
                            key,
                            corners,
                            drift: self.drift,
                        });
                    }
                    "已检测到稳定纸张，正在保存。"
                }
                Err(msg) => msg,
            };
        }
        self.view.post(WM_APP_DEVICE);
    }

    // 两路样本互不等待。只有触发后的第一张静态样本能完成本请求。
    fn poll_exposure(&mut self) {
        if self.exposure.is_none() {
            return;
        }
        let Some(result) = self.cam.as_ref().and_then(Camera::poll_still) else {
            return;
        };
        let purpose = self.exposure.take().unwrap();
        match result {
            Err(e) => {
                crate::diagnostic!("独立抓拍超时或解码失败 {e}");
                if matches!(purpose, Exposure::Calibrate(..)) {
                    self.finish_measurement(Err("高清照片获取失败，保留原有校正。请重试。"));
                }
                if let Some(cam) = &self.cam
                    && let Some(active) = self.shared.link.lock().unwrap().as_mut()
                {
                    active.still_size = cam.still_size();
                }
            }
            Ok(pixels) => {
                let size = (pixels.width, pixels.height);
                match purpose {
                    Exposure::Photo(tx, mode) => {
                        crate::diagnostic!(
                            "独立抓拍 {}x{} 校正={}",
                            size.0,
                            size.1,
                            matches!(mode, Correction::Apply(_))
                        );
                        let _ = tx.send(Shot::Full(pixels, mode));
                    }
                    Exposure::Calibrate(preview, mut reference) => {
                        let result = if self.shared.scanning.load(Ordering::Acquire) {
                            Err("扫描已开始，取消本次标定。")
                        } else {
                            match reference.still(&pixels) {
                                Ok(None)
                                    if self
                                        .cam
                                        .as_ref()
                                        .is_some_and(|cam| cam.trigger().is_ok()) =>
                                {
                                    self.exposure = Some(Exposure::Calibrate(preview, reference));
                                    self.desk_status("正在复核第二张高清照片，请保持 A4 静止…");
                                    return;
                                }
                                Ok(None) => Err("第二次高清抓拍失败，保留旧校正。"),
                                Ok(Some(q)) => {
                                    self.drift.1 = Some(reference.drift_percent());
                                    Ok(Calibration {
                                        preview,
                                        photo: Some((size, q)),
                                    })
                                }
                                Err(msg) => Err(msg),
                            }
                        };
                        self.finish_measurement(result);
                    }
                }
            }
        }
    }

    fn stop_measuring(&mut self) {
        self.shutter = None;
        let calibrating = matches!(self.exposure.take(), Some(Exposure::Calibrate(..)));
        if self.measuring.take().is_some() || calibrating {
            self.desk_status("已取消标定，保留之前的设置。");
        }
    }

    fn close(&mut self) {
        self.shutter = None;
        self.exposure = None;
        self.measuring = None;
        self.desk_map = None;
        self.compare_until = None;
        self.cancel_focus_probe();
        self.focus_managed = false;
        self.focus_restore = None;
        *self.shared.link.lock().unwrap() = None;
        if let Some(keys) = &self.keys {
            keys.select(None);
        }
        self.clear_frames();
        self.cam = None;
        *self.shared.formats.lock().unwrap() = Vec::new();
        self.view.post(WM_APP_DEVICE);
    }

    fn enumerate(&mut self) -> windows::core::Result<Vec<mf::VideoDevice>> {
        let devices = mf::enumerate()?;
        let sources = devices
            .iter()
            .map(|d| {
                let next = self.source_ids.len();
                let id = *self
                    .source_ids
                    .entry(d.link.to_ascii_lowercase())
                    .or_insert(next);
                SignalSource {
                    id,
                    name: d
                        .model
                        .filter(|m| !d.name.contains(m))
                        .map_or_else(|| d.name.clone(), |m| format!("{m} · {}", d.name)),
                    link: d.link.clone(),
                }
            })
            .collect();
        *self.shared.devices.lock().unwrap() = sources;
        self.view.post(WM_APP_DEVICE);
        Ok(devices)
    }

    fn refresh_devices(
        &mut self,
        removed: Option<&str>,
        streaming: &mut bool,
        awaiting_first: &mut bool,
    ) {
        let devices = self.enumerate();
        let active = self.shared.link.lock().unwrap().clone();
        if let Some(active) = active {
            let gone = removed.is_some_and(|removed| {
                crate::layout::device_instance(removed)
                    == crate::layout::device_instance(&active.path)
            }) || devices.as_ref().is_ok_and(|devices| {
                !devices
                    .iter()
                    .any(|d| crate::camera::same_link(&d.link, &active.path))
            });
            if gone {
                *streaming = false;
                *awaiting_first = false;
                self.close();
                self.update_status("展台已断开，正在重连…".into());
                self.send(Event::DeviceLost(active.epoch));
            }
        } else if removed.is_none()
            && devices.is_ok_and(|devices| {
                self.selection
                    .index(devices.iter().map(|d| (d.link.as_str(), d.model.is_some())))
                    .is_some()
            })
        {
            self.send(Event::CameraAvailable);
        }
    }

    fn clear_frames(&mut self) {
        self.enhancer = Default::default();
        self.denoise = Default::default();
        self.pool = None;
        self.shared.frame.lock().unwrap().take();
    }

    fn pause_focus(&mut self) {
        // 隐藏或最小化时丢弃旧帧证据。恢复后仍可等待初次合焦，但不接管用户手选的自动模式。
        let bootstrap = self.watch.as_ref().is_some_and(|w| !w.blocking());
        self.cancel_focus_probe();
        if bootstrap {
            self.watch = Some(AutoWatch::initial(Instant::now()));
        }
    }

    fn pause_preview(&mut self) -> bool {
        self.stop_measuring();
        self.pause_focus();
        // 只恢复软件管理的焦点，不覆盖用户手动选择或已经交给硬件的自动模式。
        if self.focus_managed && self.focus_restore.is_none() {
            self.focus_restore = self
                .shared
                .link
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|active| active.focus)
                .filter(|state| state.matches_manual(state.value))
                .map(|state| state.value);
        }
        self.clear_frames();
        if let Some(cam) = &self.cam {
            if let Err(error) = cam.pause() {
                crate::diagnostic!("pause failed: {error}");
                self.close();
                self.send(Event::DeviceLost(self.epoch));
                return false;
            }
            if let Some(active) = self.shared.link.lock().unwrap().as_mut() {
                active.still_size = cam.still_size();
            }
        }
        true
    }

    fn start_preview(&mut self, mf_ok: bool) -> bool {
        // 非展台摄像头随窗口关闭而释放，重新显示时沿用会话的设备选择规则。
        if self.cam.is_none() && (!mf_ok || !self.open(self.epoch)) {
            self.send(Event::DeviceFailed(self.epoch));
            return false;
        }
        self.preview_started = Instant::now();
        if let Err(error) = self.cam.as_ref().unwrap().resume() {
            crate::diagnostic!("resume failed: {error}");
            self.mark_stalled();
            self.send(Event::DeviceLost(self.epoch));
            return false;
        }
        self.perf.restart();
        true
    }

    /// Read one sample into a pool buffer and hand it to the window.
    fn read_one(&mut self) -> Read {
        self.poll_exposure();
        if self.measuring.is_none()
            && self.exposure.is_none()
            && self.fit.is_none()
            && self.shutter.is_none()
            && let Some((settings, key)) = self.deferred_focus.take()
        {
            self.configure_software_focus(settings, key.as_deref());
        }
        let (Some(cam), Some(session)) = (&self.cam, self.window_session) else {
            return Read::Lost;
        };
        self.perf.set_enabled(self.shared.logging_enabled());
        let pool = self
            .pool
            .get_or_insert_with(|| FramePool::new(POOL_FRAMES, cam.frame_len()));
        let buffer = pool.acquire().or_else(|| {
            // 窗口来不及取帧时等待回收，限制同时在途的帧数。
            let started = self.perf.start_timing();
            let buffer = pool.wait_for_buffer(Duration::from_millis(100));
            if let Some(started) = started {
                self.perf.add("waiting for the window", started.elapsed());
            }
            buffer
        });
        let Some(buf) = buffer else {
            return Read::Nothing;
        };
        let mut frame = LiveFrame::new(
            buf,
            cam.width,
            cam.height,
            pool.recycler(),
            session,
            cam.light_state().clone(),
        );
        let started = self.perf.start_timing();
        let mut convert = Duration::ZERO;
        let r = cam.read(&mut frame.frame.data, started.map(|_| &mut convert));
        if r != Read::Frame {
            return r;
        }
        if let Some(started) = started {
            self.perf
                .add("read", started.elapsed().saturating_sub(convert));
            self.perf.add("convert", convert);
        }
        let now = Instant::now();
        let ready = self.lens.ready(now);
        // 独立引脚曝光期间禁止发起下一次试探。决策帧本身也不能用于快门备份。
        let scanning = self.shared.scanning.load(Ordering::Acquire);
        let calibration = self.fit.as_mut().and_then(|fit| {
            if scanning {
                Some(Decision::Finish(fit.origin()))
            } else if ready {
                fit.observe(&frame.data, frame.width, frame.height, now)
            } else {
                None
            }
        });
        let idle = self.fit.is_none() && self.exposure.is_none() && self.measuring.is_none();
        let active_watch = self.watch.as_ref().is_some_and(AutoWatch::blocking);
        let auto = if idle && ready && (active_watch || (!scanning && self.shutter.is_none())) {
            self.watch
                .as_mut()
                .and_then(|a| a.check(&frame.data, frame.width, frame.height, now))
        } else {
            None
        };
        let focus = if idle {
            self.focus_search
                .as_mut()
                .and_then(|search| search.observe(&frame.data, frame.width, frame.height, now))
        } else {
            None
        };
        if let Some(search) = &mut self.focus_search {
            if scanning || !idle {
                search.discard_learning();
            } else if self.shutter.is_none()
                && let Some((epoch, curve)) = search.take_learned()
                && cam.read_focus().is_ok_and(|s| {
                    s.matches_manual(curve.value) && s.range.is_some_and(|r| r.step == curve.step)
                })
                && let Some(c) = self.shared.link.lock().unwrap().as_ref()
            {
                if self.shared.logging_enabled() {
                    crate::diagnostic!(
                        "camera focus_observation={} step={} spread={:?}",
                        curve.value,
                        curve.step,
                        curve.spread
                    );
                }
                *self.shared.focus_point.lock().unwrap() = Some(crate::view::PointResult {
                    device: c.light.clone(),
                    change: FocusChange::Observed {
                        key: c.profile_key.clone(),
                        epoch,
                        curve,
                    },
                });
                self.view.post(WM_APP_DEVICE);
            }
        }
        // 对焦和 A4 标定永远观察原始图像。自动扫描另行按纸张裁剪，避免二次插值或误识别填充边缘。
        if scanning
            || self
                .shutter
                .as_ref()
                .is_some_and(|s| s.started.elapsed() >= SHUTTER_TIMEOUT)
        {
            self.shutter = None;
        }
        let (replace, finish) = self.shutter.as_mut().map_or((false, false), |s| {
            let stable = ready
                && !active_watch
                && focus.is_none()
                && self.focus_restore.is_none()
                && self
                    .focus_search
                    .as_ref()
                    .is_none_or(|search| !search.busy());
            s.burst
                .observe(&frame.data, frame.width, frame.height, stable)
        });
        if ready && let Some(reference) = self.measuring.as_mut() {
            let picture = crate::storage::Pixels {
                width: cam.width,
                height: cam.height,
                data: std::mem::take(&mut frame.frame.data),
            };
            let result = if scanning {
                Err("扫描已开始，取消本次标定。")
            } else {
                reference.observe(&picture)
            };
            frame.frame.data = picture.data;
            if !matches!(result, Ok(None)) {
                self.drift = (reference.drift_percent(), None);
                self.measuring = None;
                match result {
                    Ok(Some(preview)) if cam.still_size().is_some() => {
                        if let Err(e) = cam.trigger() {
                            crate::diagnostic!("高清标定触发失败 {e}");
                            self.finish_measurement(Err("高清抓拍失败，保留旧校正。请重试。"));
                        } else {
                            self.exposure =
                                Some(Exposure::Calibrate(preview, desk::Reference::default()));
                            self.desk_status("正在独立校正高清照片，请勿移动 A4 纸…");
                        }
                    }
                    Ok(Some(preview)) => self.finish_measurement(Ok(Calibration {
                        preview,
                        photo: None,
                    })),
                    Err(msg) => self.finish_measurement(Err(msg)),
                    Ok(None) => unreachable!(),
                }
            }
        }
        if !scanning
            && ready
            && focus.is_none()
            && self.focus_search.as_ref().is_none_or(|s| !s.busy())
            && self.shared.auto_denoise.load(Ordering::Acquire)
        {
            let start = self.perf.start_timing();
            self.denoise
                .apply(&mut frame.frame.data, cam.width as usize);
            if let Some(t) = start {
                self.perf.add("denoise", t.elapsed());
            }
        } else {
            self.denoise = Default::default();
        }
        let options = self.shared.enhancement.lock().unwrap().effective();
        if !scanning && options.enabled {
            let start = self.perf.start_timing();
            self.enhancer
                .apply(&mut frame.frame.data, cam.width as usize, options);
            if let Some(t) = start {
                self.perf.add("enhance", t.elapsed());
            }
        } else {
            self.enhancer = Default::default();
        }
        if !scanning && let Some(map) = self.desk_map.as_mut() {
            let started = self.perf.start_timing();
            if let Some(until) = self.compare_until.filter(|t| *t > now) {
                frame.comparison = Some((until, frame.frame.clone()));
            }
            map.apply(&mut frame.frame.data);
            frame.corrected = true;
            if let Some(t) = started {
                self.perf.add("desk correction", t.elapsed());
            }
        }
        if replace && let Some(s) = &mut self.shutter {
            s.best = Some(Pixels {
                width: frame.width,
                height: frame.height,
                data: frame.data.clone(),
            });
        }
        if self.shared.frame.lock().unwrap().replace(frame).is_some() {
            // The window had not taken the last frame yet.
            self.perf.count("replaced before shown");
        } else if !self.view.post_message(WM_APP_FRAME) {
            // 邮箱从空变为有帧时才唤醒窗口，卡顿时不会积压一串旧通知。
            // 投递失败时腾空邮箱，下一帧仍会尝试唤醒。
            self.shared.frame.lock().unwrap().take();
        }
        if let Some(line) = self.perf.take_report() {
            let frames = self.pool.as_ref().unwrap().allocated();
            crate::diagnostic!(
                "{line}; frame pool {frames}/{POOL_FRAMES} buffers {} bytes",
                frames * cam.frame_len()
            );
        }
        if let Some(decision) = calibration {
            self.advance_fit(decision);
        } else if let Some(lock) = auto {
            self.watch = None;
            if lock
                && let Some(state) = self.cam.as_ref().and_then(|cam| cam.read_focus().ok())
                && state.mode == Some(crate::device_control::FocusMode::Auto)
                && state
                    .range
                    .is_some_and(|r| r.manual && r.align(state.value) == state.value)
            {
                self.restore_software_focus(state.value);
            }
        } else if let Some(value) = self.focus_restore.take() {
            self.restore_software_focus(value);
        } else if let Some(decision) = focus {
            self.advance_focus(decision);
        } else if finish {
            self.finish_shutter();
        }
        Read::Frame
    }

    fn finish_shutter(&mut self) {
        let Some(Shutter {
            tx,
            started,
            best: Some(preview),
            ..
        }) = self.shutter.take()
        else {
            return;
        };
        let Some(cam) = self.cam.as_ref() else { return };
        if started.elapsed() >= SHUTTER_TIMEOUT || self.shared.scanning.load(Ordering::Acquire) {
            return;
        }
        let size = cam.still_size();
        if self.shared.logging_enabled() {
            crate::diagnostic!(
                "shutter ready_ms={} still={size:?}",
                started.elapsed().as_millis()
            );
        }
        // 先交付清晰的、已按预览参数校正的备份。窗口已取消时不再触发硬件。
        if tx.send(Shot::Preview(preview, size.is_some())).is_err() {
            return;
        }
        let Some(size) = size else { return };
        let key = self
            .shared
            .link
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|c| c.desk_key().map(str::to_owned));
        let mode = still::correction(&self.settings.desk_calibration, key.as_deref(), size);
        if mode == Correction::PreviewOnly {
            crate::diagnostic!("未标定当前高清尺寸，沿用已校正预览");
        } else if let Err(e) = cam.trigger() {
            crate::diagnostic!("独立抓拍触发失败，使用预览 {e}");
            if let Some(c) = self.shared.link.lock().unwrap().as_mut() {
                c.still_size = cam.still_size();
            }
        } else {
            self.exposure = Some(Exposure::Photo(tx, mode));
        }
    }

    fn update_status(&self, status: String) {
        *self.shared.status.lock().unwrap() = status;
        self.view.post(WM_APP_DEVICE);
    }

    fn control(&mut self, command: DeviceCommand, streaming: &mut bool, awaiting_first: &mut bool) {
        if matches!(
            command,
            DeviceCommand::Light
                | DeviceCommand::Brightness(_)
                | DeviceCommand::AutoBrightness
                | DeviceCommand::TextMode
                | DeviceCommand::ImageMode
                | DeviceCommand::DynamicMode
        ) && let Some(search) = &mut self.focus_search
        {
            search.discard_learning();
        }
        match command {
            DeviceCommand::Boundary(done) => {
                self.shared.frame.lock().unwrap().take();
                done.store(true, Ordering::Release);
            }
            DeviceCommand::SelectCamera(id) => {
                let link = self
                    .shared
                    .devices
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|device| device.id == id)
                    .map(|device| device.link.clone());
                let Some(link) = link else { return };
                if crate::camera::presenter(&link).is_some() {
                    self.settings.migrate_video();
                    self.settings.device_link = Some(link.clone());
                }
                self.selection.select(link);
                self.picture_mode = None;
                if self.cam.is_some() {
                    self.reopen_with_current_stream(streaming, awaiting_first);
                } else {
                    self.send(Event::CameraSelected);
                }
            }
            DeviceCommand::RefreshDevices(_)
            | DeviceCommand::PreviewMinimized(_)
            | DeviceCommand::Desk(..)
            | DeviceCommand::SoftwareFocus(..) => {
                unreachable!("设备与窗口生命周期独立处理")
            }
            DeviceCommand::Fit(device, cm, value) => {
                let run = self
                    .cam
                    .as_ref()
                    .filter(|cam| Arc::ptr_eq(&device, cam.light_state()))
                    .and_then(|cam| cam.read_focus().ok())
                    .filter(|s| s.matches_manual(value))
                    .and_then(|s| s.range)
                    .and_then(|range| {
                        CalibrationRun::new(
                            cm,
                            value,
                            range.min,
                            range.max,
                            range.step,
                            Instant::now(),
                        )
                    });
                if *streaming
                    && self.focus_free()
                    && self.shutter.is_none()
                    && self.settings.software_focus.enabled
                    && !self.shared.scanning.load(Ordering::Acquire)
                    && let Some(run) = run
                {
                    self.cancel_focus_probe();
                    self.fit = Some(run);
                    self.desk_status("正在标定焦点，请保持纸张静止…");
                } else {
                    self.update_status("无法标定，请选手动焦点并为两侧各留一个步长".into());
                }
            }
            DeviceCommand::Still(device, tx) => {
                if *streaming
                    && self.exposure.is_none()
                    && self.shutter.is_none()
                    && self.fit.is_none()
                    && self.measuring.is_none()
                    && !self.shared.scanning.load(Ordering::Acquire)
                    && self
                        .cam
                        .as_ref()
                        .is_some_and(|cam| Arc::ptr_eq(&device, cam.light_state()))
                {
                    if let Some(search) = &mut self.focus_search {
                        search.request_sample(Instant::now());
                    }
                    self.shutter = Some(Shutter {
                        tx,
                        started: Instant::now(),
                        burst: Default::default(),
                        best: None,
                    });
                }
            }
            DeviceCommand::CompareDesk(device) => {
                if *streaming
                    && self.desk_map.is_some()
                    && self
                        .cam
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c.light_state(), &device))
                {
                    self.compare_until = Some(Instant::now() + Duration::from_secs(3));
                }
            }
            DeviceCommand::MeasureDesk(device) => {
                if *streaming
                    && self.focus_free()
                    && self.shutter.is_none()
                    && self.cam.as_ref().is_some_and(|c| {
                        Arc::ptr_eq(c.light_state(), &device)
                            && c.presenter.is_some_and(|p| p.trapezoid)
                    })
                {
                    self.measuring = Some(desk::Reference::default());
                    self.compare_until = None;
                    self.desk_status("正在检测 A4 纸，请保持静止…");
                } else {
                    self.update_status("请等镜头和拍照稳定后再进行 A4 校正".into());
                }
            }
            DeviceCommand::Video(path, pref) => {
                self.settings.set_video(&path, pref);
                if self
                    .shared
                    .link
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|c| crate::camera::same_link(&c.path, &path))
                {
                    self.picture_mode = None;
                    self.reopen_with_current_stream(streaming, awaiting_first);
                }
            }
            DeviceCommand::Brightness(step) => {
                self.apply_control(|cam| cam.set_brightness(step), "亮度");
            }
            DeviceCommand::AutoBrightness => {
                self.apply_control(Camera::set_auto_brightness, "自动亮度");
            }
            DeviceCommand::TextMode => {
                self.set_picture_mode(PictureMode::Text, streaming, awaiting_first)
            }
            DeviceCommand::ImageMode => {
                self.set_picture_mode(PictureMode::Image, streaming, awaiting_first)
            }
            DeviceCommand::DynamicMode => {
                self.set_picture_mode(PictureMode::Dynamic, streaming, awaiting_first)
            }
            DeviceCommand::Light => self.light(LightAction::Toggle),
            DeviceCommand::Focus(command, camera) => self.focus(command, &camera),
        }
    }

    fn focus_free(&self) -> bool {
        self.measuring.is_none()
            && self.exposure.is_none()
            && self.fit.is_none()
            && !self.watch.as_ref().is_some_and(AutoWatch::blocking)
            && self.focus_restore.is_none()
            && self.focus_search.as_ref().is_none_or(|s| !s.busy())
    }

    fn advance_fit(&mut self, decision: Decision) {
        if let Decision::Probe(value) = decision
            && !self.write_focus(FocusCommand::Manual(value)).1
        {
            return;
        }
        let Some(fit) = self.fit.take() else { return };
        let (state, failed) = self.write_focus(FocusCommand::Manual(fit.origin()));
        self.report_software_focus(state, failed);
        if !failed && (fit.result.is_some() || self.focus_managed) {
            self.start_focus_check(Some(fit.origin()), state);
            self.update_prior();
        }
        if !failed
            && let Some(point) = fit.result
            && let Some(c) = self.shared.link.lock().unwrap().as_ref()
        {
            *self.shared.focus_point.lock().unwrap() = Some(crate::view::PointResult {
                device: c.light.clone(),
                change: FocusChange::Distance(c.profile_key.clone(), Some(point)),
            });
        }
        self.desk_status(if !failed && fit.result.is_some() {
            "已测得两侧焦点响应。"
        } else {
            "标定未通过，请检查手动焦点、光照和纸面细节。"
        });
    }

    fn focus(&mut self, command: FocusCommand, camera: &Arc<LightState>) {
        if self.fit.is_some()
            || self.measuring.is_some()
            || self.exposure.is_some()
            || self.shutter.is_some()
        {
            self.view.post(WM_APP_FOCUS);
            return;
        }
        let current = self.shared.link.lock().unwrap().clone();
        if current
            .as_ref()
            .is_some_and(|link| Arc::ptr_eq(&link.light, camera))
        {
            if command != FocusCommand::Read {
                self.cancel_focus_probe();
                self.focus_managed = false;
                self.focus_restore = None;
            }
            // 试探中的临时位置不会作为手动标定值显示。
            if command == FocusCommand::Read
                && self
                    .focus_search
                    .as_ref()
                    .is_some_and(|search| search.position != search.origin)
            {
                self.view.post(WM_APP_FOCUS);
                return;
            }
            let Some(cam) = self.cam.as_ref() else { return };
            let started = Instant::now();
            let result = if command == FocusCommand::Read {
                Ok(())
            } else {
                let result = cam.set_focus(command);
                self.lens
                    .moved(Instant::now(), command == FocusCommand::Auto);
                result
            };
            let readback = cam.read_focus();
            if self.shared.logging_enabled() {
                crate::diagnostic!(
                    "camera user_focus={command:?} readback={readback:?} elapsed={:?}",
                    started.elapsed()
                );
            }
            for error in [result.as_ref().err(), readback.as_ref().err()]
                .into_iter()
                .flatten()
            {
                crate::diagnostic!("对焦控制失败：{error}");
            }
            if let Some(link) = &mut *self.shared.link.lock().unwrap() {
                link.focus_error = result.is_err() || readback.is_err();
                link.focus = readback.ok();
            }
        }
        self.view.post(WM_APP_FOCUS);
    }

    fn saved_focus(&self, path: &str) -> Option<i32> {
        if self.settings.software_focus.enabled {
            self.settings.software_focus.saved_position(path)
        } else {
            None
        }
    }

    fn start_focus_check(&mut self, saved: Option<i32>, focus: Option<FocusState>) {
        let verified = focus.filter(|state| saved.is_some_and(|value| state.matches_manual(value)));
        self.focus_managed = verified.is_some();
        self.focus_search = verified.and_then(|state| {
            let range = state.range?;
            Search::new(
                state.value,
                range.min,
                range.max,
                range.step,
                Instant::now(),
            )
        });
    }

    fn update_prior(&mut self) {
        if let Some(s) = &mut self.focus_search
            && let Some(c) = self.shared.link.lock().unwrap().as_ref()
        {
            s.configure(&self.settings.software_focus, &c.profile_key);
        }
    }

    fn wait_for_initial_focus(&mut self, focus: Option<FocusState>) {
        if self.settings.software_focus.learning_enabled()
            && focus.is_some_and(|s| {
                s.mode == Some(crate::device_control::FocusMode::Auto)
                    && s.range
                        .is_some_and(|r| r.manual && r.auto && r.step > 0 && r.min < r.max)
            })
        {
            self.watch = Some(AutoWatch::initial(Instant::now()));
        }
    }

    fn configure_software_focus(
        &mut self,
        settings: SoftwareFocusSettings,
        recalibrated: Option<&str>,
    ) {
        // 合并等待期间的设置时保留显式桌面标定，避免稍后的开关变更吞掉恢复指令。
        let refresh_key = recalibrated
            .map(str::to_owned)
            .or_else(|| self.deferred_focus.take().and_then(|(_, key)| key));
        if self.measuring.is_some()
            || self.exposure.is_some()
            || self.fit.is_some()
            || self.shutter.is_some()
        {
            self.deferred_focus = Some((settings, refresh_key));
            return;
        }
        self.deferred_focus = None;
        let active = self.shared.link.lock().unwrap().clone();
        let learned_before = self.settings.software_focus.learning_enabled();
        let disabled = self.settings.software_focus.enabled && !settings.enabled;
        let before = active
            .as_ref()
            .and_then(|active| self.saved_focus(&active.path));
        self.settings.software_focus = settings;
        self.update_prior();
        let after = active
            .as_ref()
            .and_then(|active| self.saved_focus(&active.path));
        let refresh = refresh_key.as_deref().is_some_and(|key| {
            active
                .as_ref()
                .is_some_and(|camera| crate::layout::device_instance(&camera.path) == key)
        });
        let bootstrap_changed =
            after.is_none() && learned_before != self.settings.software_focus.learning_enabled();
        if before == after && !refresh && !bootstrap_changed && !disabled {
            return;
        }
        self.cancel_focus_probe();
        self.focus_restore = None;
        if let Some(value) = after {
            self.restore_software_focus(value);
        } else if self.settings.software_focus.learning_enabled() {
            self.wait_for_initial_focus(active.and_then(|c| c.focus));
        } else if self.focus_managed {
            self.focus_managed = false;
            let (focus, failed) = self.write_focus(FocusCommand::Auto);
            self.report_software_focus(focus, failed);
        }
    }

    fn restore_software_focus(&mut self, value: i32) {
        let current = self.cam.as_ref().and_then(|cam| cam.read_focus().ok());
        let (focus, failed) = if current.is_some_and(|state| state.matches_manual(value)) {
            (current, false)
        } else {
            self.write_focus(FocusCommand::Manual(value))
        };
        self.start_focus_check(Some(value), focus.filter(|_| !failed));
        self.update_prior();
        let mismatch = !self.focus_managed;
        let focus = if mismatch {
            self.write_focus(FocusCommand::Auto).0.or(focus)
        } else {
            focus
        };
        self.report_software_focus(focus, mismatch);
    }

    fn write_focus(&mut self, command: FocusCommand) -> (Option<FocusState>, bool) {
        let Some(cam) = self.cam.as_ref() else {
            return (None, true);
        };
        let started = Instant::now();
        let result = cam.set_focus(command);
        self.lens
            .moved(Instant::now(), command == FocusCommand::Auto);
        let state = cam.read_focus().ok();
        let failed = result.is_err()
            || state.is_none_or(|state| match command {
                FocusCommand::Manual(value) => !state.matches_manual(value),
                FocusCommand::Auto => state.mode != Some(crate::device_control::FocusMode::Auto),
                _ => false,
            });
        if self.shared.logging_enabled() {
            crate::diagnostic!(
                "camera focus={command:?} readback={state:?} elapsed={:?}",
                started.elapsed()
            );
        }
        if failed {
            crate::diagnostic!("软件对焦写入或回读失败：{command:?}，{result:?}，{state:?}");
        }
        (state, failed)
    }

    fn report_software_focus(&self, focus: Option<FocusState>, failed: bool) {
        if let Some(active) = &mut *self.shared.link.lock().unwrap() {
            active.focus = focus;
            active.focus_error = failed;
        }
        self.view.post(WM_APP_DEVICE);
    }

    fn cancel_focus_probe(&mut self) {
        self.watch = None;
        if let Some(fit) = self.fit.take() {
            let (focus, failed) = self.write_focus(FocusCommand::Manual(fit.origin()));
            self.report_software_focus(focus, failed);
            self.desk_status("已取消焦点标定");
        }
        if let Some(search) = self.focus_search.take()
            && search.position != search.origin
        {
            let (focus, failed) = self.write_focus(FocusCommand::Manual(search.origin));
            self.report_software_focus(focus, failed);
        }
    }

    fn advance_focus(&mut self, decision: Decision) {
        let Some(mut search) = self.focus_search.take() else {
            return;
        };
        if self.shared.logging_enabled() {
            crate::diagnostic!("camera software_focus={decision:?}");
        }
        match decision {
            Decision::Auto => {
                let current = self.cam.as_ref().and_then(|cam| cam.read_focus().ok());
                let supported = current.and_then(|s| s.range).is_some_and(|r| r.auto);
                let (state, failed) = if supported {
                    self.write_focus(FocusCommand::Auto)
                } else {
                    crate::diagnostic!("严重失焦，无法确认自动对焦支持，保留当前焦点");
                    (current, true)
                };
                if !failed {
                    self.focus_managed = false;
                    self.watch = Some(AutoWatch::new(Instant::now()));
                    self.report_software_focus(state, false);
                    return;
                }
                // 仅当驱动确认还在原位时恢复软件跟踪，避免一次接管失败后整节课无法再对焦。
                let restored = if supported {
                    self.write_focus(FocusCommand::Manual(search.origin)).0
                } else {
                    current
                };
                self.focus_managed = restored.is_some_and(|s| s.matches_manual(search.origin));
                if self.focus_managed {
                    search.auto_unavailable(Instant::now());
                    self.focus_search = Some(search);
                }
                self.report_software_focus(restored.or(state), !self.focus_managed);
            }
            Decision::Probe(value) | Decision::Finish(value) => {
                let (mut state, failed) = self.write_focus(FocusCommand::Manual(value));
                if !failed && matches!(decision, Decision::Probe(_)) {
                    self.focus_search = Some(search);
                    return;
                }
                // 写入失败的试探和回位共用恢复路径。只在确认原位后重新跟踪，
                // 不把失败前采集的曲线带入下一轮。
                let target = if failed { search.origin } else { value };
                if target != value {
                    state = self.write_focus(FocusCommand::Manual(target)).0.or(state);
                }
                self.focus_managed = state.is_some_and(|s| s.matches_manual(target));
                if self.focus_managed {
                    self.focus_search = Some(search.monitor(target, Instant::now()));
                    self.update_prior();
                }
                self.report_software_focus(state, failed);
            }
        }
    }

    fn set_picture_mode(
        &mut self,
        mode: PictureMode,
        streaming: &mut bool,
        awaiting_first: &mut bool,
    ) {
        let previous = self.picture_mode.replace(mode);
        if is_dynamic(previous) != is_dynamic(self.picture_mode) {
            // 动态模式覆盖采集档位。退出时沿用原分辨率和帧率偏好重新协商。
            self.reopen_with_current_stream(streaming, awaiting_first);
        } else {
            self.apply_picture_mode(mode);
        }
    }

    fn apply_picture_mode(&self, mode: PictureMode) {
        let name = match mode {
            PictureMode::Text => "文字模式",
            PictureMode::Image => "图像模式",
            PictureMode::Dynamic => "动态模式",
        };
        if self.apply_control(|cam| cam.set_picture_mode(mode), name)
            && is_dynamic(Some(mode))
            && self
                .cam
                .as_ref()
                .and_then(|cam| cam.presenter)
                .is_some_and(|p| p.lamp != crate::camera::Lamp::None)
        {
            self.light(LightAction::EnsureOn);
        }
    }

    fn reopen_with_current_stream(&mut self, streaming: &mut bool, awaiting_first: &mut bool) {
        self.stalled.1.clear();
        let was_streaming = *streaming;
        *streaming = false;
        *awaiting_first = false;
        let epoch = self.epoch;
        self.close();
        if !self.open(epoch) {
            self.send(Event::DeviceLost(epoch));
            return;
        }
        if was_streaming {
            self.preview_started = Instant::now();
            match self.cam.as_ref().unwrap().resume() {
                Ok(()) => {
                    *streaming = true;
                    *awaiting_first = true;
                }
                Err(e) => {
                    self.update_status(format!("无法恢复展台画面：{e}"));
                    self.mark_stalled();
                    self.close();
                    self.send(Event::DeviceLost(epoch));
                }
            }
        }
    }

    fn apply_control(
        &self,
        operation: impl FnOnce(&Camera) -> windows::core::Result<()>,
        name: &str,
    ) -> bool {
        let result = self
            .cam
            .as_ref()
            .ok_or_else(|| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32))
            })
            .and_then(operation);
        let success = result.is_ok();
        self.update_status(match result {
            Ok(()) => format!("{name}已更新"),
            Err(e) => {
                crate::diagnostic!("device control {name} failed: {e}");
                format!("无法设置{name}，请检查 USB 连接或设备是否支持此操作")
            }
        });
        success
    }

    fn light(&self, action: LightAction) {
        match self
            .cam
            .as_ref()
            .and_then(|cam| cam.presenter)
            .map(|p| p.lamp)
        {
            Some(crate::camera::Lamp::VideoProperty) => {
                self.apply_control(
                    |cam| cam.video_lamp(action == LightAction::EnsureOn),
                    "展台灯",
                );
                return;
            }
            Some(crate::camera::Lamp::Switch | crate::camera::Lamp::ThreeLevel) => {}
            _ => return,
        }
        if !self
            .cam
            .as_ref()
            .zip(self.keys.as_ref())
            .is_some_and(|(cam, keys)| keys.light(cam.light_state(), action))
        {
            self.update_status(light_status(false).into());
        }
    }
}

fn light_status(success: bool) -> &'static str {
    if success {
        "展台灯已更新"
    } else {
        "无法设置展台灯，请检查 USB 连接或设备是否支持此操作"
    }
}

fn is_dynamic(mode: Option<PictureMode>) -> bool {
    matches!(mode, Some(PictureMode::Dynamic))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
        PeekMessageW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    use windows::core::w;

    #[test]
    fn minimizing_suspends_preview_without_losing_the_start_request() {
        let mut demand = PreviewDemand::default();
        assert_eq!(demand.set_minimized(true), None);
        demand.requested = true;
        assert!(!demand.active());
        assert_eq!(demand.set_minimized(false), Some(PreviewChange::Resume));
        assert_eq!(demand.set_minimized(false), None);
        assert_eq!(demand.set_minimized(true), Some(PreviewChange::Suspend));
        assert_eq!(demand.set_minimized(true), None);
        // 关闭窗口或释放设备后，迟到的恢复消息不能重新打开流。
        demand.requested = false;
        assert_eq!(demand.set_minimized(false), None);
        assert!(!demand.active());
    }

    #[test]
    fn ordinary_camera_selection_expires_with_the_window_session() {
        let ordinary = r"\\?\usb#vid_1ff7&pid_0520#board";
        let first_presenter = r"\\?\usb#vid_1ff7&pid_0f51#sc06";
        let preferred_presenter = r"\\?\usb#vid_1ff7&pid_0f8d#sc06";
        let all = [
            (ordinary, false),
            (first_presenter, true),
            (preferred_presenter, true),
        ];

        let mut selection = CameraSelection::new(Some(ordinary.into()));
        assert_eq!(selection.index(all.into_iter()), Some(1));
        assert_eq!(selection.index(all[..1].iter().copied()), None);
        selection.select(preferred_presenter.into());
        selection.select(ordinary.into());
        assert_eq!(selection.index(all.into_iter()), Some(0));
        assert_eq!(selection.index(all[1..].iter().copied()), Some(1));
        assert_eq!(selection.index(all.into_iter()), Some(0));

        selection.end_session();
        assert_eq!(selection.index(all.into_iter()), Some(2));
        assert_eq!(selection.index(all[..1].iter().copied()), None);
    }

    /// A thread with a message-only window that handles its messages, except
    /// for as long as each duration sent to it.
    fn window_thread() -> (isize, Sender<Duration>, JoinHandle<()>) {
        let (made, window) = channel();
        let (stall, stalls) = channel::<Duration>();
        let thread = thread::spawn(move || unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .unwrap();
            made.send(hwnd.0 as isize).unwrap();
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                match stalls.recv_timeout(Duration::from_millis(2)) {
                    // Hung: busy elsewhere, taking no message.
                    Ok(d) => thread::sleep(d),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            let _ = DestroyWindow(hwnd);
        });
        (window.recv().unwrap(), stall, thread)
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The heartbeat a ping goes by stops while the window's thread takes no
    /// message (a deadlock, a driver call that never returns), and starts
    /// again once it does.
    #[test]
    fn the_heartbeat_stops_while_the_window_thread_takes_no_message() {
        let (window, stall, ui) = window_thread();
        let heart = Arc::new(Heartbeat::default());
        let (stop, stopped) = channel();
        let watched = heart.clone();
        let watch = thread::spawn(move || {
            let (every, wait) = (Duration::from_millis(10), Duration::from_millis(50));
            watch_window(window, &watched, &stopped, every, wait);
        });
        let fresh = || heart.since() < Duration::from_millis(100);
        eventually("no beat while the window takes messages", fresh);

        stall.send(Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(600));
        let quiet = heart.since();
        assert!(
            quiet >= Duration::from_millis(400),
            "a beat {quiet:?} ago, while the window took no message"
        );
        eventually("no beat after the window took messages again", fresh);

        drop(stop);
        watch.join().unwrap();
        drop(stall);
        ui.join().unwrap();
    }
}
