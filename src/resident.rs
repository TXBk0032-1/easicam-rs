//! Resident main loop (design doc §4.1, §5).
//!
//! One thread owns the [`Machine`]. Pipe requests, device/window events and the
//! backoff timer all arrive in one inbox, so the state machine never runs concurrently.
//! Effects are performed through [`Platform`]; the retry timer is handled here because
//! it is loop state, not a platform action.
//!
//! `Ping` is answered by this loop, and only while [`Platform::responsive`] says the
//! window's thread handles its messages: a stalled loop or a hung window makes the
//! launcher's probe fail, and the launcher restarts the process (§5 看门狗).

use crate::ipc::{Command, Request};
use crate::state::{Effect, Event, Machine};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Platform actions (Win32, Media Foundation, D3D11). Implemented by the platform layer.
pub trait Platform {
    /// Perform one effect. Never called with `ScheduleRetry` or `CancelRetry`.
    fn perform(&mut self, effect: Effect);
    /// 恢复已有窗口，保留当前拍摄和批注会话。
    fn raise_window(&mut self) {}
    fn camera_retry(&self, _attempt: u32, _delay: Duration) {}
    fn set_perf_logging(&mut self, _enabled: bool) {}
    fn set_whiteboard_launch(&mut self, _from_whiteboard: bool) {}
    /// Answer `reply` with [`Command::Pong`] once the camera release queued
    /// before has finished. It must not wait for that here: the loop keeps
    /// answering pings meanwhile, or the launcher takes the resident process
    /// for hung and kills it.
    fn after_release(&mut self, reply: Sender<Command>) {
        let _ = reply.send(Command::Pong);
    }
    /// Whether the window's thread is still handling its messages. A ping is
    /// answered only then, so the launcher restarts a process whose window
    /// hangs instead of showing it.
    fn responsive(&mut self) -> bool {
        true
    }
    fn ready_for_upgrade(&mut self) -> bool {
        self.responsive()
    }
}

/// When a watched thread last showed it was handling its messages. Shared
/// between the thread that checks and the one that answers pings.
#[derive(Debug)]
pub struct Heartbeat {
    origin: Instant,
    /// Milliseconds from `origin` to the last beat.
    last: AtomicU64,
}

impl Default for Heartbeat {
    /// Counts as a beat now: a thread just started is taken to be alive.
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            last: AtomicU64::new(0),
        }
    }
}

impl Heartbeat {
    pub fn beat(&self) {
        let now = self.origin.elapsed().as_millis() as u64;
        self.last.fetch_max(now, Ordering::Relaxed);
    }

    /// How long ago the last beat was.
    pub fn since(&self) -> Duration {
        let last = Duration::from_millis(self.last.load(Ordering::Relaxed));
        self.origin.elapsed().saturating_sub(last)
    }
}

/// Everything that can wake the main loop.
pub enum Msg {
    /// A request from the control pipe.
    Pipe(Request),
    /// A device or window event from the platform layer.
    Event(Event),
}

/// Copy pipe requests into the main inbox. Returns when the pipe side hangs up.
pub fn forward_pipe(requests: Receiver<Request>, inbox: Sender<Msg>) {
    for req in requests {
        if inbox.send(Msg::Pipe(req)).is_err() {
            break;
        }
    }
}

pub struct Resident<P: Platform> {
    machine: Machine,
    platform: P,
    /// When the pending backoff retry fires, if one is scheduled.
    retry_at: Option<Instant>,
}

impl<P: Platform> Resident<P> {
    pub fn new(platform: P) -> Self {
        Self {
            machine: Machine::default(),
            platform,
            retry_at: None,
        }
    }

    /// Process messages until `Quit` arrives or every sender is gone.
    /// The camera and window are released before returning.
    pub fn run(&mut self, inbox: &Receiver<Msg>) {
        self.run_until_shutdown(inbox, || {});
    }

    /// 先公布退出状态，再通知平台释放窗口和设备。
    pub fn run_until_shutdown(&mut self, inbox: &Receiver<Msg>, stopping: impl FnOnce()) {
        loop {
            // Fire a due retry before taking another message, so a steady stream of
            // pings or events cannot starve the timer.
            if self.retry_at.is_some_and(|at| at <= Instant::now()) {
                self.retry_at = None;
                self.apply(Event::RetryTimer);
                continue;
            }
            let next = match self.retry_at {
                Some(at) => {
                    match inbox.recv_timeout(at.saturating_duration_since(Instant::now())) {
                        Ok(msg) => Some(msg),
                        Err(RecvTimeoutError::Timeout) => {
                            self.retry_at = None;
                            self.apply(Event::RetryTimer);
                            continue;
                        }
                        Err(RecvTimeoutError::Disconnected) => None,
                    }
                }
                None => inbox.recv().ok(),
            };
            let Some(msg) = next else { break };

            match msg {
                Msg::Event(event) => self.apply(event),
                Msg::Pipe(req) => match req.cmd {
                    // Left unanswered, the pipe closes the connection and the
                    // launcher ends this process and starts a new one.
                    Command::Ping => {
                        if self.platform.responsive() {
                            let _ = req.reply.send(Command::Pong);
                        }
                    }
                    Command::Pong
                    | Command::Starting
                    | Command::Stopping
                    | Command::ClassActive => {}
                    Command::QuitIfIdle => {
                        // 最小化仍属于正在使用。安装程序不替老师关闭课堂。
                        if self.machine.window || !self.platform.ready_for_upgrade() {
                            let _ = req.reply.send(Command::ClassActive);
                        } else if req.reply.send(Command::Stopping).is_ok() {
                            break;
                        }
                    }
                    Command::Show | Command::ShowDebug | Command::ShowFromWhiteboard => {
                        self.platform
                            .set_perf_logging(req.cmd == Command::ShowDebug);
                        self.platform
                            .set_whiteboard_launch(req.cmd == Command::ShowFromWhiteboard);
                        if self.machine.window {
                            self.platform.raise_window();
                        }
                        self.apply(Event::Show);
                    }
                    Command::Hide => self.apply(Event::Hide),
                    Command::Release => {
                        self.apply(Event::Release);
                        self.platform.after_release(req.reply);
                    }
                    Command::Quit => break,
                },
            }
        }
        stopping();
        self.apply(Event::Release);
    }

    fn apply(&mut self, event: Event) {
        if matches!(event, Event::Hide | Event::Release) {
            self.platform.set_perf_logging(false);
            self.platform.set_whiteboard_launch(false);
        }
        for effect in self.machine.handle(event) {
            match effect {
                Effect::ScheduleRetry(after) => {
                    self.retry_at = Some(Instant::now() + after);
                    self.platform.camera_retry(self.machine.attempt, after);
                }
                Effect::CancelRetry => self.retry_at = None,
                other => self.platform.perform(other),
            }
        }
    }
}

#[cfg(test)]
#[path = "fuzz/resident.rs"]
mod fuzz;
