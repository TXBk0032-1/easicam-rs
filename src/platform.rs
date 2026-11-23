//! The real platform layer: Media Foundation capture thread plus the presenter window.
//!
//! [`LivePlatform::perform`] never blocks. Device effects go to the capture thread,
//! which owns COM/MF, the [`Camera`] and the [`FramePool`]; window effects are posted
//! to the UI thread ([`crate::view`]). Results come back to the main loop as events
//! tagged with the activation epoch, so a stale result is ignored by the state machine.
//!
//! A watcher thread checks that the UI thread still takes messages; a ping is
//! answered only while it does ([`Platform::responsive`]).

use crate::device_control::PictureMode;
use crate::ipc::Command;
use crate::mf::{self, Camera, MfThread, Read};
use crate::pool::FramePool;
use crate::resident::{Heartbeat, Msg, Platform};
use crate::state::{Effect, Event};
use crate::view::{Frame, Shared, View, WM_APP_DEVICE, WM_APP_FRAME, WM_APP_HIDE, WM_APP_SHOW};
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;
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

enum Cmd {
    Activate(u32),
    Deactivate,
    Start,
    Stop,
    Quit,
    /// Answer Pong once everything queued before has been done.
    ReleaseBarrier(Sender<Command>),
    Control(DeviceCommand),
}

/// Per-session camera commands sent from the view to the capture owner thread.
#[derive(Debug, Clone)]
pub enum DeviceCommand {
    SelectCamera(String),
    Resolution(u32, u32),
    PreferHighFrameRate(bool),
    Light,
    Brightness(i32),
    AutoBrightness,
    TextMode,
    ImageMode,
    DynamicMode,
    /// true: automatic focus; false: lock the current focus.
    Focus(bool),
}

pub struct LivePlatform {
    capture: Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
    control_forwarder: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    /// When the UI thread last took a message from the watcher.
    ui_heartbeat: Arc<Heartbeat>,
    /// Hung up on drop to end the watcher.
    ui_watch_stop: Option<Sender<()>>,
    ui_watch: Option<JoinHandle<()>>,
    // Dropped after the capture thread is joined, so no frame is posted to a dead window.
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
        let (recycle_tx, recycle_rx) = channel();
        let view = View::spawn(inbox.clone(), shared.clone(), recycle_tx)?;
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
                while let Ok(control) = control_rx.recv() {
                    if control_capture.send(Cmd::Control(control)).is_err() {
                        break;
                    }
                }
            })?;
        let handle = view.handle();
        let capture_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("capture".into())
            .spawn(move || {
                Capture {
                    inbox,
                    shared: capture_shared,
                    recycle: recycle_rx,
                    view: handle,
                    cam: None,
                    epoch: 0,
                    pool: None,
                    perf: crate::perf::Meter::new("capture"),
                    // Every start opens an SC presenter by default; a saved choice
                    // is reused only if it is a presenter itself (§4.4).
                    selected_link: settings
                        .device_link
                        .filter(|link| crate::camera::presenter_model(link).is_some()),
                    resolution: settings.resolution,
                    prefer_high_frame_rate: settings.prefer_high_frame_rate,
                }
                .run(cmds)
            })?;
        Ok(Self {
            capture,
            thread: Some(thread),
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
            Effect::ShowWindow => return self.view.handle().post(WM_APP_SHOW),
            Effect::HideWindow => return self.view.handle().post(WM_APP_HIDE),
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
            let _ = t.join();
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

struct Capture {
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    recycle: Receiver<Vec<u8>>,
    view: crate::view::ViewHandle,
    cam: Option<Camera>,
    /// Epoch of the open camera.
    epoch: u32,
    pool: Option<FramePool>,
    /// How long reading (waiting, decoding) and converting each frame takes.
    perf: crate::perf::Meter,
    selected_link: Option<String>,
    resolution: Option<(u32, u32)>,
    prefer_high_frame_rate: bool,
}

impl Capture {
    fn send(&self, event: Event) {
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
        let mut streaming = false;
        let mut awaiting_first: Option<u32> = None;
        loop {
            // Block while idle; while streaming, poll between frames.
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
                    let _ = reply.send(Command::Pong);
                }
                Some(Cmd::Control(command)) => {
                    self.control(command, &mut streaming, &mut awaiting_first);
                }
                Some(Cmd::Activate(e)) => {
                    streaming = false;
                    self.close();
                    if !mf_ok || !self.open(e) {
                        self.send(Event::DeviceFailed(e));
                    }
                }
                Some(Cmd::Deactivate) => {
                    streaming = false;
                    self.close();
                    self.update_status("展台已断开".into());
                }
                Some(Cmd::Start) => {
                    streaming = match &self.cam {
                        Some(cam) => match cam.resume() {
                            Ok(()) => true,
                            Err(e) => {
                                crate::diagnostic!("resume failed: {e}");
                                self.send(Event::DeviceLost(self.epoch));
                                false
                            }
                        },
                        None => false,
                    };
                    // Report the first frame of this start; give up after 300 empty reads.
                    awaiting_first = streaming.then_some(0);
                    self.perf.restart();
                }
                Some(Cmd::Stop) => {
                    streaming = false;
                    if let Some(cam) = &self.cam {
                        cam.pause();
                    }
                }
                None => match self.read_one() {
                    Read::Frame => {
                        if awaiting_first.take().is_some() {
                            self.send(Event::FirstFrame(self.epoch));
                        }
                    }
                    Read::Nothing => {
                        if let Some(n) = &mut awaiting_first {
                            *n += 1;
                            if *n >= 300 {
                                // A camera that never delivers counts as failed.
                                self.send(Event::DeviceLost(self.epoch));
                                self.update_status("展台未输出画面，正在重连…".into());
                                self.close();
                                awaiting_first = None;
                                streaming = false;
                            }
                        }
                    }
                    Read::Lost => {
                        self.send(Event::DeviceLost(self.epoch));
                        self.update_status("展台已断开，正在重连…".into());
                        self.close();
                        if let Ok(devices) = mf::enumerate() {
                            *self.shared.devices.lock().unwrap() =
                                devices.into_iter().map(|d| (d.name, d.link)).collect();
                            self.view.post(WM_APP_DEVICE);
                        }
                        awaiting_first = None;
                        streaming = false;
                    }
                },
            }
        }
        self.close();
    }

    fn open(&mut self, epoch: u32) -> bool {
        // Every camera is listed and can be chosen in the sidebar.
        let devices = match mf::enumerate() {
            Ok(devs) => devs,
            Err(e) => {
                crate::diagnostic!("enumerate failed: {e}");
                self.update_status(format!("无法获取展台列表：{e}"));
                return false;
            }
        };
        let ui_devices = devices
            .iter()
            .map(|d| (d.name.clone(), d.link.clone()))
            .collect::<Vec<_>>();
        *self.shared.devices.lock().unwrap() = ui_devices;
        self.view.post(WM_APP_DEVICE);
        // The camera the teacher picked, else a Seewo presenter. Never another
        // camera on our own: the board camera faces the students (§4.4).
        let index = self
            .selected_link
            .as_ref()
            .and_then(|link| {
                devices
                    .iter()
                    .position(|d| crate::camera::same_link(link, &d.link))
            })
            .or_else(|| devices.iter().position(|d| d.model.is_some()));
        let any_camera = !devices.is_empty();
        let Some(dev) = index.and_then(|i| devices.into_iter().nth(i)) else {
            *self.shared.formats.lock().unwrap() = Vec::new();
            self.update_status(if any_camera {
                "未找到希沃展台，可在侧栏“展台”页选择摄像头".into()
            } else {
                "未连接 SC06 展台，请检查 USB 连接".into()
            });
            return false;
        };
        let cam = match Camera::open(&dev, self.resolution, self.prefer_high_frame_rate) {
            Ok(c) => c.with_light_state(self.shared.light.clone()),
            Err(e) => {
                crate::diagnostic!("open {} failed: {e}", dev.name);
                self.update_status(format!("无法打开 {}，请检查设备是否被占用：{e}", dev.name));
                return false;
            }
        };
        // Opened streaming; stay paused until StartStream.
        cam.pause();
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
        self.pool = Some(FramePool::new(POOL_FRAMES, cam.frame_len()));
        let mut sizes = cam
            .formats
            .iter()
            .map(|f| (f.width, f.height))
            .collect::<Vec<_>>();
        sizes.sort_unstable_by_key(|&(w, h)| std::cmp::Reverse((w as u64) * (h as u64)));
        sizes.dedup();
        *self.shared.formats.lock().unwrap() = sizes;
        self.selected_link = Some(dev.link.clone());
        self.update_status(format!(
            "已连接 {}（{} × {}）",
            dev.name, cam.width, cam.height
        ));
        *self.shared.link.lock().unwrap() = Some((dev.link.clone(), epoch));
        self.epoch = epoch;
        self.cam = Some(cam);
        self.view.post(WM_APP_DEVICE);
        self.send(Event::DeviceReady(epoch));
        true
    }

    fn close(&mut self) {
        *self.shared.link.lock().unwrap() = None;
        let pending = self.shared.frame.lock().unwrap().take();
        if let Some(f) = pending {
            self.give_back(f.data);
        }
        self.cam = None;
        self.pool = None;
        *self.shared.formats.lock().unwrap() = Vec::new();
        self.view.post(WM_APP_DEVICE);
    }

    fn give_back(&mut self, buf: Vec<u8>) {
        if let Some(p) = &mut self.pool {
            p.release(buf);
        }
    }

    fn drain_recycled(&mut self) {
        while let Ok(buf) = self.recycle.try_recv() {
            self.give_back(buf);
        }
    }

    /// Read one sample into a pool buffer and hand it to the window.
    fn read_one(&mut self) -> Read {
        self.drain_recycled();
        let (Some(cam), Some(pool)) = (&self.cam, &mut self.pool) else {
            return Read::Lost;
        };
        let Some(mut buf) = pool.acquire() else {
            // Every buffer is queued or on screen: the UI is behind. Wait for one back
            // instead of dropping the device's frames into a fresh allocation.
            let started = std::time::Instant::now();
            if let Ok(b) = self
                .recycle
                .recv_timeout(std::time::Duration::from_millis(100))
            {
                self.give_back(b);
            }
            self.perf.add("waiting for the window", started.elapsed());
            return Read::Nothing;
        };
        let converted = cam.convert_time.get();
        let started = std::time::Instant::now();
        let r = cam.read(&mut buf);
        let took = started.elapsed();
        let (width, height) = (cam.width, cam.height);
        if r != Read::Frame {
            pool.release(buf);
            return r;
        }
        let convert = cam.convert_time.get() - converted;
        self.perf.add("read", took - convert);
        self.perf.add("convert", convert);
        let old = self.shared.frame.lock().unwrap().replace(Frame {
            data: buf,
            width,
            height,
        });
        if let Some(f) = old {
            // The window had not taken the last frame yet.
            self.perf.count("replaced before shown");
            self.give_back(f.data);
        }
        self.view.post(WM_APP_FRAME);
        self.perf.tick();
        Read::Frame
    }

    fn update_status(&self, status: String) {
        *self.shared.status.lock().unwrap() = status;
        self.view.post(WM_APP_DEVICE);
    }

    fn control(
        &mut self,
        command: DeviceCommand,
        streaming: &mut bool,
        awaiting_first: &mut Option<u32>,
    ) {
        match command {
            DeviceCommand::SelectCamera(link) => {
                self.selected_link = Some(link);
                self.reopen_with_current_stream(streaming, awaiting_first);
            }
            DeviceCommand::Resolution(w, h) => {
                self.resolution = Some((w, h));
                self.reopen_with_current_stream(streaming, awaiting_first);
            }
            DeviceCommand::PreferHighFrameRate(value) => {
                self.prefer_high_frame_rate = value;
                self.reopen_with_current_stream(streaming, awaiting_first);
            }
            DeviceCommand::Brightness(step) => {
                self.apply_control(|cam| cam.set_brightness(step), "亮度")
            }
            DeviceCommand::AutoBrightness => {
                self.apply_control(Camera::set_auto_brightness, "自动亮度")
            }
            DeviceCommand::TextMode => {
                self.apply_control(|cam| cam.set_picture_mode(PictureMode::Text), "文字模式")
            }
            DeviceCommand::ImageMode => {
                self.apply_control(|cam| cam.set_picture_mode(PictureMode::Image), "图像模式")
            }
            DeviceCommand::DynamicMode => {
                self.apply_control(|cam| cam.set_picture_mode(PictureMode::Dynamic), "动态模式")
            }
            DeviceCommand::Light => self.apply_control(Camera::toggle_light, "展台灯"),
            DeviceCommand::Focus(auto) => self.apply_control(|cam| cam.set_focus(auto), "对焦"),
        }
    }

    fn reopen_with_current_stream(
        &mut self,
        streaming: &mut bool,
        awaiting_first: &mut Option<u32>,
    ) {
        let was_streaming = *streaming;
        *streaming = false;
        *awaiting_first = None;
        let epoch = self.epoch;
        self.close();
        if !self.open(epoch) {
            self.send(Event::DeviceLost(epoch));
            return;
        }
        if was_streaming {
            match self.cam.as_ref().unwrap().resume() {
                Ok(()) => {
                    *streaming = true;
                    *awaiting_first = Some(0);
                }
                Err(e) => {
                    self.update_status(format!("无法恢复展台画面：{e}"));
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
    ) {
        let result = self
            .cam
            .as_ref()
            .ok_or_else(|| {
                windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32))
            })
            .and_then(operation);
        self.update_status(match result {
            Ok(()) => format!("{name}已更新"),
            Err(e) => {
                crate::diagnostic!("device control {name} failed: {e}");
                format!("无法设置{name}，请检查 USB 连接或设备是否支持此操作")
            }
        });
    }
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
