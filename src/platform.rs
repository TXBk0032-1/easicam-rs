//! The real platform layer: Media Foundation capture thread plus the presenter window.
//!
//! [`LivePlatform::perform`] never blocks. Device effects go to the capture thread,
//! which owns COM/MF, the [`Camera`] and the [`FramePool`]; window effects are posted
//! to the UI thread ([`crate::view`]). Results come back to the main loop as events
//! tagged with the activation epoch, so a stale result is ignored by the state machine.

use crate::device_control::PictureMode;
use crate::ipc::Command;
use crate::mf::{self, Camera, MfThread, Read};
use crate::pool::FramePool;
use crate::resident::{Msg, Platform};
use crate::state::{Effect, Event};
use crate::view::{Frame, Shared, View, WM_APP_DEVICE, WM_APP_FRAME, WM_APP_HIDE, WM_APP_SHOW};
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};

/// Frames in flight: one being filled, one waiting in [`Shared::frame`], one on screen.
const POOL_FRAMES: usize = 3;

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

struct Capture {
    inbox: Sender<Msg>,
    shared: Arc<Shared>,
    recycle: Receiver<Vec<u8>>,
    view: crate::view::ViewHandle,
    cam: Option<Camera>,
    /// Epoch of the open camera.
    epoch: u32,
    pool: Option<FramePool>,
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
            if let Ok(b) = self
                .recycle
                .recv_timeout(std::time::Duration::from_millis(100))
            {
                self.give_back(b);
            }
            return Read::Nothing;
        };
        let r = cam.read(&mut buf);
        let (width, height) = (cam.width, cam.height);
        if r != Read::Frame {
            pool.release(buf);
            return r;
        }
        let old = self.shared.frame.lock().unwrap().replace(Frame {
            data: buf,
            width,
            height,
        });
        if let Some(f) = old {
            self.give_back(f.data);
        }
        self.view.post(WM_APP_FRAME);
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
