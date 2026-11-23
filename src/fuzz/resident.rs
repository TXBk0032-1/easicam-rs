//! Fault tests for the resident loop: what the launcher's watchdog sees
//! while the loop is busy, and random message orders against the camera.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

/// A platform that records effects and whose camera release takes `release`.
struct Slow {
    release: Duration,
    effects: Sender<Effect>,
}

impl Platform for Slow {
    fn perform(&mut self, effect: Effect) {
        let _ = self.effects.send(effect);
    }
    fn after_release(&mut self, reply: Sender<Command>) {
        let release = self.release;
        thread::spawn(move || {
            thread::sleep(release);
            let _ = reply.send(Command::Pong);
        });
    }
}

fn request(cmd: Command) -> (Request, Receiver<Command>) {
    let (reply, answer) = channel();
    (Request { cmd, reply }, answer)
}

/// The old application's launcher asks for the camera (Release), and a
/// moment later the teacher clicks the desktop icon: the launcher pings.
/// The loop used to wait for the capture thread to close the camera (up to
/// 3 s), so the ping went unanswered for longer than `PING_TIMEOUT`; the
/// launcher then took the resident process for hung, killed it and started
/// a new one, which threw the session away (only the last recovery snapshot
/// was left). Now the capture thread answers the release itself.
#[test]
fn ping_is_answered_while_the_camera_is_released() {
    let (inbox_tx, inbox) = channel();
    let (effects, _seen) = channel();
    let worker = thread::spawn(move || {
        Resident::new(Slow {
            release: Duration::from_millis(1500),
            effects,
        })
        .run(&inbox)
    });
    let (release, released) = request(Command::Release);
    inbox_tx.send(Msg::Pipe(release)).unwrap();
    thread::sleep(Duration::from_millis(50));
    let (ping, pong) = request(Command::Ping);
    inbox_tx.send(Msg::Pipe(ping)).unwrap();
    let answered = pong.recv_timeout(crate::watchdog::PING_TIMEOUT);
    assert_eq!(released.recv().ok(), Some(Command::Pong));
    let (quit, _) = request(Command::Quit);
    inbox_tx.send(Msg::Pipe(quit)).unwrap();
    worker.join().unwrap();
    assert_eq!(
        answered.ok(),
        Some(Command::Pong),
        "ping not answered in time"
    );
}

/// A platform that keeps the camera's state from the effects it gets.
#[derive(Default)]
struct Model {
    active: bool,
    streaming: bool,
    window: bool,
}

struct Recording(std::sync::Arc<std::sync::Mutex<Model>>);

impl Platform for Recording {
    fn perform(&mut self, effect: Effect) {
        let mut m = self.0.lock().unwrap();
        match effect {
            Effect::ShowWindow => m.window = true,
            Effect::HideWindow => m.window = false,
            Effect::ActivateDevice(_) => m.active = true,
            Effect::DeactivateDevice => {
                m.active = false;
                m.streaming = false;
            }
            Effect::StartStream => m.streaming = true,
            Effect::StopStream => m.streaming = false,
            Effect::ScheduleRetry(_) | Effect::CancelRetry => {
                panic!("the loop keeps the retry timer itself")
            }
        }
    }
}

/// Random pipe commands and device events, then Quit or every sender gone:
/// the loop ends with the window closed, the camera released and no retry
/// pending, and every ping and release is answered.
#[test]
fn the_loop_always_ends_with_the_camera_released() {
    for seed in seeds(iterations(500)) {
        let mut rng = Rng::new(seed);
        let state = std::sync::Arc::new(std::sync::Mutex::new(Model::default()));
        let (tx, inbox) = channel();
        let mut answers = vec![];
        let mut log = vec![];
        for _ in 0..rng.below(30) {
            let epoch = rng.below(4) as u32;
            let msg = match rng.below(8) {
                0 => Command::Show,
                1 => Command::Hide,
                2 => Command::Release,
                3 => Command::Ping,
                4 => Command::Pong,
                _ => {
                    let event = *rng.pick(&[
                        Event::DeviceReady(epoch),
                        Event::DeviceFailed(epoch),
                        Event::FirstFrame(epoch),
                        Event::DeviceLost(epoch),
                    ]);
                    log.push(format!("{event:?}"));
                    tx.send(Msg::Event(event)).unwrap();
                    continue;
                }
            };
            log.push(format!("{msg:?}"));
            let (req, answer) = request(msg);
            if matches!(msg, Command::Ping | Command::Release) {
                answers.push(answer);
            }
            tx.send(Msg::Pipe(req)).unwrap();
        }
        if rng.chance(0.5) {
            let (quit, _) = request(Command::Quit);
            tx.send(Msg::Pipe(quit)).unwrap();
        }
        drop(tx);
        let mut resident = Resident::new(Recording(state.clone()));
        resident.run(&inbox);
        let m = state.lock().unwrap();
        // A failed activation leaves no device behind on the real platform,
        // which this model does not see; the machine says what is left.
        assert!(
            !m.streaming && !m.window && resident.machine.device == crate::state::Device::Off,
            "seed {seed}: stream {} window {} device {:?} left on after {log:?}",
            m.streaming,
            m.window,
            resident.machine.device
        );
        assert!(
            resident.retry_at.is_none(),
            "seed {seed}: a retry outlives the loop"
        );
        for a in answers {
            assert_eq!(a.try_recv().ok(), Some(Command::Pong), "seed {seed}");
        }
    }
}

/// The window's thread hangs (a deadlock, a driver call that never returns)
/// while this loop runs on. The loop used to answer the ping all the same,
/// so the launcher sent Show to a dead window and reported it shown. Now the
/// ping goes unanswered, and the launcher sees the process as hung, with its
/// id to end it by and start a new one.
#[cfg(windows)]
#[test]
fn a_hung_window_thread_leaves_the_ping_unanswered() {
    use crate::watchdog::{PING_TIMEOUT, Probe, probe_on};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Window(Arc<AtomicBool>);
    impl Platform for Window {
        fn perform(&mut self, _: Effect) {}
        fn responsive(&mut self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let name = format!(r"\\.\pipe\easicam-fuzz-hung-window-{}", std::process::id());
    let listener = crate::pipe::bind(&name).unwrap();
    let (requests, from_pipe) = channel();
    thread::spawn(move || listener.serve(requests));
    let (inbox_tx, inbox) = channel();
    thread::spawn(move || forward_pipe(from_pipe, inbox_tx));
    let handling = Arc::new(AtomicBool::new(true));
    let window = Window(handling.clone());
    thread::spawn(move || Resident::new(window).run(&inbox));

    let alive = |probe: &Probe| matches!(probe, Probe::Alive(_));
    let probe = probe_on(&name, PING_TIMEOUT).unwrap();
    assert!(alive(&probe), "before the hang: {probe:?}");
    handling.store(false, Ordering::SeqCst);
    let probe = probe_on(&name, PING_TIMEOUT).unwrap();
    assert!(
        matches!(probe, Probe::Unresponsive { pid: Some(pid) } if pid == std::process::id()),
        "while the window hangs: {probe:?}"
    );
    handling.store(true, Ordering::SeqCst);
    let probe = probe_on(&name, PING_TIMEOUT).unwrap();
    assert!(alive(&probe), "after the hang: {probe:?}");
}
