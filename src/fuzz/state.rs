//! Fuzz tests for the device state machine: random events, stale and
//! current epochs, against a model of what the platform has been told to do.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

/// What the platform is doing after the effects so far.
#[derive(Debug, Default)]
struct Platform {
    window: bool,
    /// Epoch of the activation asked for, while the device is activated or
    /// activating.
    active: Option<u32>,
    streaming: bool,
    retry: bool,
}

impl Platform {
    /// What a device event says about the platform before the machine
    /// reacts: a failed activation leaves no device behind (the capture
    /// thread closes it before it reports the failure).
    fn observe(&mut self, before: &Machine, event: Event) {
        if event == Event::DeviceFailed(before.epoch) && before.device == Device::Activating {
            self.active = None;
        }
    }

    fn perform(&mut self, fx: &[Effect], at: &dyn Fn() -> String) {
        for &e in fx {
            match e {
                Effect::ShowWindow => {
                    assert!(!self.window, "{}: shown twice", at());
                    self.window = true;
                }
                Effect::HideWindow => {
                    assert!(self.window, "{}: hidden twice", at());
                    self.window = false;
                }
                Effect::ActivateDevice(epoch) => {
                    assert!(self.active.is_none(), "{}: activated twice", at());
                    assert!(!self.streaming, "{}: activated while streaming", at());
                    self.active = Some(epoch);
                }
                Effect::DeactivateDevice => {
                    assert!(self.active.is_some(), "{}: deactivated twice", at());
                    assert!(!self.streaming, "{}: deactivated while streaming", at());
                    self.active = None;
                }
                Effect::StartStream => {
                    assert!(self.active.is_some(), "{}: stream without device", at());
                    assert!(!self.streaming, "{}: stream started twice", at());
                    self.streaming = true;
                }
                Effect::StopStream => {
                    assert!(self.streaming, "{}: stream stopped twice", at());
                    self.streaming = false;
                }
                Effect::ScheduleRetry(after) => {
                    assert!(!self.retry, "{}: two retries pending", at());
                    assert!(after <= Duration::from_secs(15 * 60), "{}", at());
                    assert!(after >= Duration::from_millis(500), "{}", at());
                    self.retry = true;
                }
                Effect::CancelRetry => {
                    assert!(self.retry, "{}: cancelled no retry", at());
                    self.retry = false;
                }
            }
        }
    }
}

/// Any order of events, with device events from the current activation,
/// an older one or none at all, keeps the machine and the platform in step:
/// no effect is asked for twice or out of order, the window is open exactly
/// when the machine says so, and a window that is open is never left
/// without a device on its way.
#[test]
fn random_events_keep_machine_and_platform_in_step() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let mut m = Machine::default();
        let mut p = Platform::default();
        let mut log = vec![];
        for step in 0..80 {
            let epoch = match rng.below(4) {
                0 => m.epoch.wrapping_sub(1),
                1 => rng.below(5) as u32,
                _ => m.epoch,
            };
            let event = match rng.below(12) {
                0 => Event::Show,
                1 => Event::Hide,
                2 => Event::Release,
                3 => Event::DeviceReady(epoch),
                4 => Event::DeviceFailed(epoch),
                5 => Event::FirstFrame(epoch),
                6 => Event::DeviceLost(epoch),
                7 => Event::CameraSelected,
                8 => Event::CameraAvailable,
                9 => Event::StreamStable(epoch),
                // The timer fires only while a retry is pending.
                _ if p.retry => {
                    p.retry = false;
                    Event::RetryTimer
                }
                _ => Event::RetryTimer,
            };
            log.push(event);
            let before = m.clone();
            p.observe(&before, event);
            let fx = m.handle(event);
            let at =
                || format!("seed {seed} step {step}: {before:?} + {event:?} -> {fx:?}; {log:?}");
            p.perform(&fx, &at);

            assert_eq!(p.window, m.window, "{}", at());
            assert_eq!(p.retry, m.device == Device::Backoff, "{}", at());
            assert_eq!(
                p.streaming,
                matches!(m.device, Device::Starting | Device::Streaming),
                "{}",
                at()
            );
            assert_eq!(
                p.active.is_some(),
                matches!(
                    m.device,
                    Device::Activating | Device::Idle | Device::Starting | Device::Streaming
                ),
                "{}",
                at()
            );
            if let Some(epoch) = p.active {
                assert_eq!(epoch, m.epoch, "{}: platform on another epoch", at());
            }
            if m.window {
                assert!(
                    !matches!(m.device, Device::Off | Device::Idle),
                    "{}: window open without a device on its way",
                    at()
                );
            }
            let stale = match event {
                Event::DeviceReady(e)
                | Event::DeviceFailed(e)
                | Event::FirstFrame(e)
                | Event::StreamStable(e)
                | Event::DeviceLost(e) => e != before.epoch,
                _ => false,
            };
            if stale {
                assert!(fx.is_empty(), "{}: a stale event had effects", at());
                assert_eq!(m, before, "{}: a stale event changed the state", at());
            }
        }
    }
}

/// Releasing always leaves the camera free and nothing pending, whatever
/// happened before; a show afterwards starts afresh with a new epoch.
#[test]
fn release_always_frees_the_camera() {
    for seed in seeds(iterations(5000)) {
        let mut rng = Rng::new(seed);
        let mut m = Machine::default();
        let mut p = Platform::default();
        for _ in 0..rng.below(40) {
            let epoch = if rng.chance(0.8) {
                m.epoch
            } else {
                rng.below(3) as u32
            };
            let event = *rng.pick(&[
                Event::Show,
                Event::Hide,
                Event::DeviceReady(epoch),
                Event::DeviceFailed(epoch),
                Event::FirstFrame(epoch),
                Event::DeviceLost(epoch),
                Event::RetryTimer,
            ]);
            if event == Event::RetryTimer && !p.retry {
                continue;
            }
            if event == Event::RetryTimer {
                p.retry = false;
            }
            p.observe(&m, event);
            let fx = m.handle(event);
            p.perform(&fx, &|| format!("seed {seed}"));
        }
        let fx = m.handle(Event::Release);
        p.perform(&fx, &|| format!("seed {seed}: release"));
        assert!(
            p.active.is_none() && !p.streaming && !p.retry && !p.window,
            "seed {seed}: {p:?}"
        );
        assert_eq!(m.device, Device::Off);
        assert_eq!(m.attempt, 0);
        let epoch = m.epoch;
        let fx = m.handle(Event::Show);
        assert_eq!(
            fx,
            vec![
                Effect::ShowWindow,
                Effect::ActivateDevice(epoch.wrapping_add(1))
            ]
        );
    }
}

/// The epoch wraps without the machine taking an old activation's events
/// for the new one's.
#[test]
fn epoch_wraps_around() {
    let mut m = Machine {
        epoch: u32::MAX,
        ..Machine::default()
    };
    assert_eq!(
        m.handle(Event::Show),
        vec![Effect::ShowWindow, Effect::ActivateDevice(0)]
    );
    assert!(m.handle(Event::DeviceReady(u32::MAX)).is_empty());
    assert_eq!(m.handle(Event::DeviceReady(0)), vec![Effect::StartStream]);
}

/// Backoff never shrinks while failures go on, and stays within its bounds
/// for every attempt count.
#[test]
fn backoff_is_monotonic_and_bounded() {
    for window in [false, true] {
        let mut last = Duration::ZERO;
        for attempt in (0..64).chain([u32::MAX - 1, u32::MAX]) {
            let d = backoff_delay(attempt, window);
            assert!(d >= last, "attempt {attempt}: {d:?} < {last:?}");
            assert!(d >= Duration::from_millis(500));
            assert!(d <= Duration::from_secs(if window { 8 } else { 900 }));
            last = d;
        }
    }
}
