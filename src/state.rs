//! Device lifecycle state machine (design doc §4.1, §5, Q1, Q2).
//!
//! The machine is a pure function: [`Machine::handle`] takes an event and returns the
//! effects the platform layer must perform. It never touches the device, a window or a
//! timer itself, so every transition can be tested without hardware.
//!
//! State is split into two independent parts:
//! - `device`: whether the camera is activated and/or streaming;
//! - `window`: whether the presenter window is open.
//!
//! Events that do not apply in the current state are ignored (no effects, no change).
//!
//! Every [`Effect::ActivateDevice`] carries a new epoch. Device events must carry the
//! epoch of the activation they belong to; events from an older activation (for
//! example a slow activation that finishes after `Release` and a new `Show`) are ignored.

use std::time::Duration;

/// Device-side state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    /// Camera not activated (released; the old app can use it).
    Off,
    /// Activation requested, waiting for the device to become ready.
    Activating,
    /// Activated and formats set, not streaming ("resident" state, §4.1).
    Idle,
    /// Stream requested, waiting for the first decoded frame.
    Starting,
    /// Frames are flowing to the window.
    Streaming,
    /// Device failed or was lost; a retry is scheduled.
    Backoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    pub device: Device,
    pub window: bool,
    /// 连续失败次数。只有稳定出流或主动释放设备才清零。
    pub attempt: u32,
    /// Epoch of the most recent activation. Device events with another epoch are stale.
    pub epoch: u32,
}

/// Events from the pipe, the window, the device and the retry timer.
///
/// Device events carry the epoch from the [`Effect::ActivateDevice`] they belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Control pipe: show the window (desktop icon / launcher).
    Show,
    /// Window closed by the user.
    Hide,
    /// Control pipe: release the camera (old app is being launched, Q1).
    Release,
    /// Device activation finished successfully.
    DeviceReady(u32),
    /// Device activation or stream start failed.
    DeviceFailed(u32),
    /// First frame decoded and rendered.
    FirstFrame(u32),
    /// 当前设备持续输出有效帧。
    StreamStable(u32),
    /// Device unplugged, removed (DEVICE_REMOVED / TDR) or taken by another app.
    DeviceLost(u32),
    /// 开窗后手动选择了信号源，允许立即结束重试退避。
    CameraSelected,
    /// 摄像头列表中出现可自动重连的设备。
    CameraAvailable,
    /// The backoff timer fired.
    RetryTimer,
}

/// Work the platform layer must do after a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    ShowWindow,
    HideWindow,
    /// Activate the device; tag the resulting device events with this epoch.
    ActivateDevice(u32),
    DeactivateDevice,
    StartStream,
    StopStream,
    /// Run [`Event::RetryTimer`] after this delay.
    ScheduleRetry(Duration),
    /// Cancel a pending [`Event::RetryTimer`].
    CancelRetry,
}

/// Backoff before retry `attempt` (0-based). The delay doubles from 0.5 s. While the
/// window is open it is capped at 8 s so recovery is quick for the user watching; while
/// the window is closed it keeps doubling up to 15 min and then retries every 15 min.
pub fn backoff_delay(attempt: u32, window_open: bool) -> Duration {
    let cap_ms = if window_open { 8_000 } else { 15 * 60 * 1_000 };
    let ms = 500u64 << attempt.min(16);
    Duration::from_millis(ms.min(cap_ms))
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            device: Device::Off,
            window: false,
            attempt: 0,
            epoch: 0,
        }
    }
}

impl Machine {
    /// Apply `event` and return the effects to perform, in order.
    pub fn handle(&mut self, event: Event) -> Vec<Effect> {
        use Device::*;
        use Effect::*;
        let mut fx = Vec::new();
        let epoch = self.epoch;

        match (event, self.device) {
            (Event::Show, _) => {
                if !self.window {
                    self.window = true;
                    fx.push(ShowWindow);
                }
                match self.device {
                    Off => self.activate(&mut fx),
                    Idle => {
                        self.device = Starting;
                        fx.push(StartStream);
                    }
                    // The user is now watching: retry right away instead of waiting
                    // out a backoff that may have grown long while the window was closed.
                    Backoff => {
                        fx.push(CancelRetry);
                        self.activate(&mut fx);
                    }
                    // Already activating, starting or streaming.
                    Activating | Starting | Streaming => {}
                }
            }

            (Event::Hide, _) => {
                if self.window {
                    self.window = false;
                    fx.push(HideWindow);
                }
                // Stop streaming; device stays activated (resident state).
                if matches!(self.device, Starting | Streaming) {
                    self.device = Idle;
                    fx.push(StopStream);
                }
            }

            (Event::Release, _) => {
                if self.window {
                    self.window = false;
                    fx.push(HideWindow);
                }
                match self.device {
                    Off => {}
                    Backoff => {
                        self.device = Off;
                        fx.push(CancelRetry);
                    }
                    Starting | Streaming => {
                        self.device = Off;
                        fx.push(StopStream);
                        fx.push(DeactivateDevice);
                    }
                    Activating | Idle => {
                        self.device = Off;
                        fx.push(DeactivateDevice);
                    }
                }
                self.attempt = 0;
            }

            (Event::DeviceReady(e), Activating) if e == epoch => {
                if self.window {
                    self.device = Starting;
                    fx.push(StartStream);
                } else {
                    self.device = Idle;
                }
            }

            (Event::DeviceFailed(e), Activating) if e == epoch => {
                self.schedule_retry(&mut fx);
            }
            (Event::DeviceFailed(e), Starting) if e == epoch => {
                fx.push(StopStream);
                fx.push(DeactivateDevice);
                self.schedule_retry(&mut fx);
            }

            (Event::FirstFrame(e), Starting) if e == epoch => {
                self.device = Streaming;
            }
            (Event::StreamStable(e), Streaming) if e == epoch => {
                self.attempt = 0;
            }

            (Event::DeviceLost(e), Starting | Streaming) if e == epoch => {
                fx.push(StopStream);
                fx.push(DeactivateDevice);
                self.schedule_retry(&mut fx);
            }
            (Event::DeviceLost(e), Idle | Activating) if e == epoch => {
                fx.push(DeactivateDevice);
                self.schedule_retry(&mut fx);
            }

            (Event::CameraSelected, Backoff) if self.window => {
                fx.push(CancelRetry);
                self.activate(&mut fx);
            }
            (Event::CameraAvailable, Backoff) => {
                fx.push(CancelRetry);
                self.activate(&mut fx);
            }
            (Event::RetryTimer, Backoff) => self.activate(&mut fx),

            // Anything else does not apply in this state, or is stale.
            _ => {}
        }

        fx
    }

    fn activate(&mut self, fx: &mut Vec<Effect>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.device = Device::Activating;
        fx.push(Effect::ActivateDevice(self.epoch));
    }

    fn schedule_retry(&mut self, fx: &mut Vec<Effect>) {
        self.device = Device::Backoff;
        fx.push(Effect::ScheduleRetry(backoff_delay(
            self.attempt,
            self.window,
        )));
        self.attempt = self.attempt.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Device::*;
    use Effect::*;

    fn run(m: &mut Machine, events: &[Event]) -> Vec<Effect> {
        events.iter().flat_map(|&e| m.handle(e)).collect()
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn cold_start_to_streaming() {
        let mut m = Machine::default();
        let fx = run(
            &mut m,
            &[Event::Show, Event::DeviceReady(1), Event::FirstFrame(1)],
        );
        assert_eq!(fx, vec![ShowWindow, ActivateDevice(1), StartStream]);
        assert_eq!(m.device, Streaming);
        assert!(m.window);
    }

    #[test]
    fn resident_show_is_fast_path() {
        // Device already activated in the resident state: Show only starts the stream.
        let mut m = Machine::default();
        run(
            &mut m,
            &[
                Event::Show,
                Event::DeviceReady(1),
                Event::FirstFrame(1),
                Event::Hide,
            ],
        );
        assert_eq!(m.device, Idle);
        let fx = m.handle(Event::Show);
        assert_eq!(fx, vec![ShowWindow, StartStream]);
    }

    #[test]
    fn close_window_returns_to_resident_state() {
        let mut m = Machine::default();
        run(
            &mut m,
            &[Event::Show, Event::DeviceReady(1), Event::FirstFrame(1)],
        );
        let fx = m.handle(Event::Hide);
        assert_eq!(fx, vec![HideWindow, StopStream]);
        assert_eq!(
            m,
            Machine {
                device: Idle,
                window: false,
                attempt: 0,
                epoch: 1
            }
        );
    }

    #[test]
    fn hide_while_activating_then_ready_goes_idle() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::Hide]);
        assert_eq!(m.device, Activating);
        let fx = m.handle(Event::DeviceReady(1));
        assert!(fx.is_empty());
        assert_eq!(m.device, Idle);
    }

    #[test]
    fn release_closes_window_and_device() {
        let mut m = Machine::default();
        run(
            &mut m,
            &[Event::Show, Event::DeviceReady(1), Event::FirstFrame(1)],
        );
        let fx = m.handle(Event::Release);
        assert_eq!(fx, vec![HideWindow, StopStream, DeactivateDevice]);
        assert_eq!(m.device, Off);
        assert!(!m.window);
    }

    #[test]
    fn release_during_backoff_cancels_retry() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::DeviceFailed(1)]);
        assert_eq!(m.device, Backoff);
        let fx = m.handle(Event::Release);
        assert_eq!(fx, vec![HideWindow, CancelRetry]);
        assert_eq!(m.device, Off);
    }

    #[test]
    fn failed_activation_retries_with_growing_backoff() {
        let mut m = Machine::default();
        let fx = run(&mut m, &[Event::Show, Event::DeviceFailed(1)]);
        assert_eq!(fx.last(), Some(&ScheduleRetry(ms(500))));
        let fx = run(&mut m, &[Event::RetryTimer, Event::DeviceFailed(2)]);
        assert_eq!(fx.last(), Some(&ScheduleRetry(secs(1))));
        let fx = run(&mut m, &[Event::RetryTimer, Event::DeviceFailed(3)]);
        assert_eq!(fx.last(), Some(&ScheduleRetry(secs(2))));
        assert_eq!(m.device, Backoff);
    }

    #[test]
    fn stream_start_failure_backs_off() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::DeviceReady(1)]);
        assert_eq!(m.device, Starting);
        let fx = m.handle(Event::DeviceFailed(1));
        assert_eq!(
            fx,
            vec![StopStream, DeactivateDevice, ScheduleRetry(ms(500))]
        );
        assert_eq!(m.device, Backoff);
    }

    #[test]
    fn activation_success_alone_does_not_reset_backoff() {
        // Device activates every time but the stream never delivers a frame.
        let mut m = Machine::default();
        let mut delays = Vec::new();
        m.handle(Event::Show);
        for epoch in 1..=4 {
            m.handle(Event::DeviceReady(epoch));
            delays.push(m.handle(Event::DeviceFailed(epoch)).pop().unwrap());
            m.handle(Event::RetryTimer);
        }
        assert_eq!(
            delays,
            vec![
                ScheduleRetry(ms(500)),
                ScheduleRetry(secs(1)),
                ScheduleRetry(secs(2)),
                ScheduleRetry(secs(4))
            ]
        );
    }

    #[test]
    fn closed_window_backoff_grows_to_fifteen_minutes() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::Hide]);
        let mut delays = Vec::new();
        for _ in 0..14 {
            let epoch = m.epoch;
            match m.handle(Event::DeviceFailed(epoch)).as_slice() {
                [ScheduleRetry(d)] => delays.push(d.as_secs_f64()),
                other => panic!("unexpected effects {other:?}"),
            }
            m.handle(Event::RetryTimer);
        }
        assert_eq!(
            delays,
            vec![
                0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 900.0, 900.0, 900.0
            ]
        );
    }

    #[test]
    fn show_during_backoff_retries_immediately() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::Hide, Event::DeviceFailed(1)]);
        assert_eq!(m.device, Backoff);
        let fx = m.handle(Event::Show);
        assert_eq!(fx, vec![ShowWindow, CancelRetry, ActivateDevice(2)]);
        assert_eq!(m.device, Activating);
    }

    #[test]
    fn selecting_a_camera_during_backoff_starts_the_new_stream() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::DeviceFailed(1)]);
        assert_eq!(
            m.handle(Event::CameraSelected),
            vec![CancelRetry, ActivateDevice(2)]
        );
        assert_eq!(m.handle(Event::DeviceReady(2)), vec![StartStream]);
        m.handle(Event::FirstFrame(2));
        assert_eq!(m.device, Streaming);
    }

    #[test]
    fn stale_activation_result_is_ignored() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::Release, Event::Show]);
        assert_eq!(m.epoch, 2);
        // The first activation finishes late; it must not drive the second one.
        assert!(m.handle(Event::DeviceReady(1)).is_empty());
        assert!(m.handle(Event::DeviceFailed(1)).is_empty());
        assert_eq!(m.device, Activating);
        assert_eq!(m.handle(Event::DeviceReady(2)), vec![StartStream]);
    }

    #[test]
    fn single_frames_do_not_reset_reconnect_backoff() {
        let mut m = Machine::default();
        m.handle(Event::Show);
        for delay in [500, 1000, 2000, 4000, 8000, 8000] {
            let e = m.epoch;
            m.handle(Event::DeviceReady(e));
            m.handle(Event::FirstFrame(e));
            assert_eq!(
                m.handle(Event::DeviceLost(e)).last(),
                Some(&ScheduleRetry(ms(delay)))
            );
            m.handle(Event::RetryTimer);
        }
        let e = m.epoch;
        run(
            &mut m,
            &[
                Event::DeviceReady(e),
                Event::FirstFrame(e),
                Event::StreamStable(e),
            ],
        );
        assert_eq!(
            m.handle(Event::DeviceLost(e)).last(),
            Some(&ScheduleRetry(ms(500)))
        );
    }

    #[test]
    fn device_lost_while_streaming_recovers() {
        let mut m = Machine::default();
        run(
            &mut m,
            &[Event::Show, Event::DeviceReady(1), Event::FirstFrame(1)],
        );
        let fx = m.handle(Event::DeviceLost(1));
        assert_eq!(
            fx,
            vec![StopStream, DeactivateDevice, ScheduleRetry(ms(500))]
        );
        assert_eq!(m.device, Backoff);
        assert!(m.window, "window stays open while the device reconnects");

        let fx = run(
            &mut m,
            &[
                Event::RetryTimer,
                Event::DeviceReady(2),
                Event::FirstFrame(2),
            ],
        );
        assert_eq!(fx, vec![ActivateDevice(2), StartStream]);
        assert_eq!(m.device, Streaming);
        assert_eq!(m.attempt, 1);
        m.handle(Event::StreamStable(1));
        assert_eq!(m.attempt, 1);
        m.handle(Event::StreamStable(2));
        assert_eq!(m.attempt, 0);
    }

    #[test]
    fn device_lost_while_resident_is_quiet_until_retry() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::DeviceReady(1), Event::Hide]);
        let fx = m.handle(Event::DeviceLost(1));
        assert_eq!(fx, vec![DeactivateDevice, ScheduleRetry(ms(500))]);
        assert_eq!(m.device, Backoff);
    }

    #[test]
    fn invalid_events_are_ignored() {
        let mut m = Machine::default();
        assert!(m.handle(Event::FirstFrame(0)).is_empty());
        assert!(m.handle(Event::RetryTimer).is_empty());
        assert!(m.handle(Event::DeviceReady(0)).is_empty());
        assert_eq!(m, Machine::default());
    }

    #[test]
    fn repeated_show_does_not_duplicate_effects() {
        let mut m = Machine::default();
        run(&mut m, &[Event::Show, Event::DeviceReady(1)]);
        assert_eq!(m.device, Starting);
        assert!(m.handle(Event::Show).is_empty());
        assert!(m.handle(Event::Show).is_empty());
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff_delay(0, true), ms(500));
        assert_eq!(backoff_delay(4, true), secs(8));
        assert_eq!(backoff_delay(1_000, true), secs(8));
        assert_eq!(backoff_delay(0, false), ms(500));
        assert_eq!(backoff_delay(1_000, false), secs(900));
    }
}

#[cfg(test)]
#[path = "fuzz/state.rs"]
mod fuzz;
