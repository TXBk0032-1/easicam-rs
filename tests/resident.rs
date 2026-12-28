//! Main-loop tests with a recording platform. No device, window or pipe is involved.

use easicam::ipc::{Command, Request};
use easicam::resident::{Msg, Platform, Resident};
use easicam::state::{Effect, Event};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Effect>>>);

impl Platform for Recorder {
    fn perform(&mut self, effect: Effect) {
        self.0.lock().unwrap().push(effect);
    }
}

fn start() -> (Sender<Msg>, Recorder, JoinHandle<()>) {
    let (tx, rx) = channel();
    let rec = Recorder::default();
    let mut resident = Resident::new(rec.clone());
    let handle = thread::spawn(move || resident.run(&rx));
    (tx, rec, handle)
}

fn send(tx: &Sender<Msg>, cmd: Command) {
    let (reply, _answer) = channel();
    tx.send(Msg::Pipe(Request { cmd, reply })).unwrap();
}

/// A ping is answered only after everything sent before it has been processed,
/// so it doubles as a synchronisation point.
fn sync(tx: &Sender<Msg>) {
    let (reply, answer) = channel();
    tx.send(Msg::Pipe(Request {
        cmd: Command::Ping,
        reply,
    }))
    .unwrap();
    assert_eq!(
        answer.recv_timeout(Duration::from_secs(2)).unwrap(),
        Command::Pong
    );
}

#[test]
fn upgrade_leaves_the_class_open_and_only_stops_after_hide() {
    let (tx, rec, handle) = start();
    let ask = || {
        let (reply, rx) = channel();
        tx.send(Msg::Pipe(Request {
            cmd: Command::QuitIfIdle,
            reply,
        }))
        .unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap()
    };
    send(&tx, Command::ShowFromWhiteboard);
    sync(&tx);
    let before = rec.0.lock().unwrap().clone();
    assert_eq!(ask(), Command::ClassActive);
    sync(&tx);
    assert_eq!(*rec.0.lock().unwrap(), before);
    send(&tx, Command::Hide);
    assert_eq!(ask(), Command::Stopping);
    handle.join().unwrap();
}

#[test]
fn release_reply_waits_for_platform_confirmation() {
    struct Barrier {
        entered: Sender<Sender<Command>>,
    }
    impl Platform for Barrier {
        fn perform(&mut self, _: Effect) {}
        fn after_release(&mut self, reply: Sender<Command>) {
            self.entered.send(reply).unwrap();
        }
    }
    let (entered, entering) = channel();
    let (inbox, messages) = channel();
    let handle = thread::spawn(move || Resident::new(Barrier { entered }).run(&messages));
    let (reply, answer) = channel();
    inbox
        .send(Msg::Pipe(Request {
            cmd: Command::Release,
            reply,
        }))
        .unwrap();
    let complete = entering.recv_timeout(Duration::from_secs(1)).unwrap();
    // The loop still answers pings while the camera is being released.
    sync(&inbox);
    assert!(
        answer.try_recv().is_err(),
        "release acknowledged before the device barrier"
    );
    complete.send(Command::Pong).unwrap();
    assert_eq!(
        answer.recv_timeout(Duration::from_secs(1)).unwrap(),
        Command::Pong
    );
    send(&inbox, Command::Quit);
    handle.join().unwrap();
}

#[test]
fn show_ready_frame_then_quit_releases_everything() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceReady(1))).unwrap();
    tx.send(Msg::Event(Event::FirstFrame(1))).unwrap();
    sync(&tx);
    send(&tx, Command::Quit);
    handle.join().unwrap();

    assert_eq!(
        *rec.0.lock().unwrap(),
        vec![
            Effect::ShowWindow,
            Effect::ActivateDevice(1),
            Effect::StartStream,
            Effect::HideWindow,
            Effect::StopStream,
            Effect::DeactivateDevice,
        ]
    );
}

#[test]
fn repeated_show_raises_the_existing_session() {
    #[derive(Clone, Default)]
    struct Window {
        effects: Recorder,
        raises: Arc<Mutex<usize>>,
        launches: Arc<Mutex<Vec<bool>>>,
    }
    impl Platform for Window {
        fn perform(&mut self, effect: Effect) {
            self.effects.perform(effect);
        }
        fn raise_window(&mut self) {
            *self.raises.lock().unwrap() += 1;
        }
        fn set_whiteboard_launch(&mut self, from_whiteboard: bool) {
            self.launches.lock().unwrap().push(from_whiteboard);
        }
    }

    let window = Window::default();
    let (tx, inbox) = channel();
    let mut resident = Resident::new(window.clone());
    let run = thread::spawn(move || resident.run(&inbox));
    send(&tx, Command::ShowFromWhiteboard);
    tx.send(Msg::Event(Event::DeviceReady(1))).unwrap();
    tx.send(Msg::Event(Event::FirstFrame(1))).unwrap();
    send(&tx, Command::ShowFromWhiteboard);
    send(&tx, Command::ShowDebug);
    sync(&tx);
    assert_eq!(*window.raises.lock().unwrap(), 2);
    assert_eq!(*window.launches.lock().unwrap(), [true, true, false]);
    assert_eq!(
        *window.effects.0.lock().unwrap(),
        vec![
            Effect::ShowWindow,
            Effect::ActivateDevice(1),
            Effect::StartStream
        ]
    );
    send(&tx, Command::Quit);
    run.join().unwrap();
}

#[test]
fn failed_activation_retries_after_backoff() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceFailed(1))).unwrap();
    // Backoff for the first attempt is 500 ms; wait past it.
    thread::sleep(Duration::from_millis(700));
    sync(&tx);
    send(&tx, Command::Quit);
    handle.join().unwrap();

    assert_eq!(
        *rec.0.lock().unwrap(),
        vec![
            Effect::ShowWindow,
            Effect::ActivateDevice(1),
            Effect::ActivateDevice(2),
            Effect::HideWindow,
            Effect::DeactivateDevice,
        ]
    );
}

#[test]
fn release_cancels_pending_retry() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceFailed(1))).unwrap();
    send(&tx, Command::Release);
    thread::sleep(Duration::from_millis(700));
    sync(&tx);
    send(&tx, Command::Quit);
    handle.join().unwrap();

    // No second ActivateDevice: the retry was cancelled.
    assert_eq!(
        *rec.0.lock().unwrap(),
        vec![
            Effect::ShowWindow,
            Effect::ActivateDevice(1),
            Effect::HideWindow
        ]
    );
}

#[test]
fn closed_inbox_releases_device_and_returns() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceReady(1))).unwrap();
    sync(&tx);
    drop(tx);
    handle.join().unwrap();

    assert_eq!(
        *rec.0.lock().unwrap(),
        vec![
            Effect::ShowWindow,
            Effect::ActivateDevice(1),
            Effect::StartStream,
            Effect::HideWindow,
            Effect::StopStream,
            Effect::DeactivateDevice,
        ]
    );
}

#[test]
fn hide_keeps_device_resident() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceReady(1))).unwrap();
    tx.send(Msg::Event(Event::FirstFrame(1))).unwrap();
    send(&tx, Command::Hide);
    sync(&tx);
    send(&tx, Command::Quit);
    handle.join().unwrap();

    // After Hide the device is still active, so Quit only deactivates it once.
    let effects = rec.0.lock().unwrap().clone();
    assert_eq!(
        effects
            .iter()
            .filter(|e| **e == Effect::DeactivateDevice)
            .count(),
        1
    );
    assert!(effects.contains(&Effect::StopStream));
    assert_eq!(
        effects
            .iter()
            .filter(|e| matches!(e, Effect::ActivateDevice(_)))
            .count(),
        1
    );
}

#[test]
fn steady_pings_do_not_starve_retry() {
    let (tx, rec, handle) = start();
    send(&tx, Command::Show);
    tx.send(Msg::Event(Event::DeviceFailed(1))).unwrap();
    // A ping every 50 ms keeps the inbox busy across the 500 ms backoff.
    for _ in 0..20 {
        sync(&tx);
        thread::sleep(Duration::from_millis(50));
    }
    send(&tx, Command::Quit);
    handle.join().unwrap();

    assert!(
        rec.0.lock().unwrap().contains(&Effect::ActivateDevice(2)),
        "retry never fired"
    );
}
