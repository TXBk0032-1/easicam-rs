#![cfg(windows)]
//! End-to-end tests of the control pipe and the watchdog probe, using private pipe
//! names so they never touch a real resident process.

use easicam::ipc::{self, Command, Request};
use easicam::pipe::{IDLE_TIMEOUT, bind, reserve_instance};
use easicam::watchdog::{Outcome, Probe, launch_on, prepare_upgrade_on, probe_on, quit_on};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_millis(200);

/// Start a server on `name`. Returns the receiver for the "main loop" side.
fn start_server(name: &'static str) -> Receiver<Request> {
    let (tx, rx) = channel();
    // Bind synchronously so the pipe exists before the test connects.
    let listener = bind(name).unwrap();
    thread::spawn(move || listener.serve(tx));
    rx
}

#[test]
fn no_server_reports_no_server() {
    let probe = probe_on(r"\\.\pipe\easicam-test-none-1", TIMEOUT).unwrap();
    assert!(matches!(probe, Probe::NoServer), "got {probe:?}");
}

#[test]
fn responsive_main_loop_answers_ping_and_receives_show() {
    let name = r"\\.\pipe\easicam-test-alive-1";
    let rx = start_server(name);

    // Main loop: answer pings, record everything else.
    let main_loop = thread::spawn(move || {
        let mut seen = Vec::new();
        while let Ok(req) = rx.recv_timeout(Duration::from_secs(3)) {
            if req.cmd == Command::Ping {
                let _ = req.reply.send(Command::Pong);
            }
            let done = req.cmd == Command::Show;
            seen.push(req.cmd);
            if done {
                break;
            }
        }
        seen
    });

    let mut file = match probe_on(name, TIMEOUT).unwrap() {
        Probe::Alive(f) => f,
        other => panic!("expected Alive, got {other:?}"),
    };
    ipc::write_command(&mut file, Command::Show).unwrap();

    let seen = main_loop.join().unwrap();
    assert_eq!(seen, vec![Command::Ping, Command::Show]);
}

#[test]
fn hung_main_loop_is_detected_within_timeout() {
    let name = r"\\.\pipe\easicam-test-hung-1";
    // Keep the receiver alive but never answer: this models a stalled UI thread.
    let _rx = start_server(name);

    let started = Instant::now();
    let probe = probe_on(name, TIMEOUT).unwrap();
    let elapsed = started.elapsed();

    match probe {
        Probe::Unresponsive(process) => {
            // The server runs in this test process, so the pid must be ours.
            assert_eq!(process.id(), std::process::id());
        }
        other => panic!("expected Unresponsive, got {other:?}"),
    }
    assert!(elapsed < Duration::from_secs(1), "probe took {elapsed:?}");
}

#[test]
fn launch_waits_until_the_platform_is_ready() {
    let name = r"\\.\pipe\easicam-test-starting-1";
    let (tx, requests) = channel();
    let listener = bind(name).unwrap();
    let lifecycle = listener.lifecycle();
    lifecycle.starting();
    thread::spawn(move || listener.serve(tx));

    assert!(matches!(
        probe_on(name, TIMEOUT).unwrap(),
        Probe::Starting(_)
    ));
    let launch =
        thread::spawn(move || launch_on(name, || panic!("already starting"), TIMEOUT, true));
    assert!(requests.recv_timeout(TIMEOUT).is_err());
    lifecycle.ready();
    let ping = requests.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(ping.cmd, Command::Ping);
    ping.reply.send(Command::Pong).unwrap();
    assert_eq!(
        requests.recv_timeout(TIMEOUT).unwrap().cmd,
        Command::ShowDebug
    );
    assert_eq!(launch.join().unwrap().unwrap(), Outcome::Shown);
    lifecycle.stopping();
    assert!(matches!(
        probe_on(name, TIMEOUT).unwrap(),
        Probe::Stopping(_)
    ));
}

#[test]
fn instance_reservation_outlives_the_pipe() {
    let name = r"\\.\pipe\easicam-test-instance-reservation";
    let guard = reserve_instance(name).unwrap();
    let listener = bind(name).unwrap();
    drop(listener);
    assert!(reserve_instance(name).is_err());
    assert!(matches!(probe_on(name, TIMEOUT).unwrap(), Probe::Busy));
    drop(guard);
    assert!(matches!(probe_on(name, TIMEOUT).unwrap(), Probe::NoServer));
    assert!(reserve_instance(name).is_ok());
}

#[test]
fn one_missed_ping_does_not_restart_the_resident() {
    let name = r"\\.\pipe\easicam-test-missed-ping-1";
    let requests = start_server(name);
    let main_loop = thread::spawn(move || {
        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.cmd, Command::Ping);
        drop(first);
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(second.cmd, Command::Ping);
        second.reply.send(Command::Pong).unwrap();
        assert_eq!(
            requests.recv_timeout(Duration::from_secs(2)).unwrap().cmd,
            Command::Show
        );
    });
    assert_eq!(
        launch_on(name, || panic!("second ping answers"), TIMEOUT, false).unwrap(),
        Outcome::Shown
    );
    main_loop.join().unwrap();
}

const QUIT_FIXTURE_PIPE: &str = "EASICAM_TEST_QUIT_PIPE";

#[test]
fn upgrade_never_sends_unconditional_quit_to_a_class() {
    let name = r"\\.\pipe\easicam-test-upgrade-active";
    let rx = start_server(name);
    let server = thread::spawn(move || {
        let req = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(req.cmd, Command::QuitIfIdle);
        req.reply.send(Command::ClassActive).unwrap();
        let req = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(req.cmd, Command::Ping);
        req.reply.send(Command::Pong).unwrap();
    });
    assert!(!prepare_upgrade_on(name, Duration::from_secs(2)).unwrap());
    assert!(matches!(probe_on(name, TIMEOUT).unwrap(), Probe::Alive(_)));
    server.join().unwrap();
}

#[test]
fn quit_fixture() {
    let Ok(name) = std::env::var(QUIT_FIXTURE_PIPE) else {
        return;
    };
    let (tx, requests) = channel();
    let listener = bind(&name).unwrap();
    listener.lifecycle().starting();
    thread::spawn(move || listener.serve(tx));
    assert_eq!(
        requests.recv_timeout(Duration::from_secs(5)).unwrap().cmd,
        Command::Quit
    );
    thread::sleep(Duration::from_millis(300));
}

#[test]
fn quit_waits_for_a_starting_resident_to_finish_cleanup() {
    let name = format!(r"\\.\pipe\easicam-test-quit-{}", std::process::id());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "quit_fixture"])
        .env(QUIT_FIXTURE_PIPE, &name)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(probe_on(&name, TIMEOUT).unwrap(), Probe::Starting(_)) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(prepare_upgrade_on(&name, TIMEOUT).is_err());
    let start = Instant::now();
    assert!(quit_on(&name, Duration::from_secs(3)).unwrap());
    assert!(start.elapsed() >= Duration::from_millis(250));
    assert!(child.try_wait().unwrap().unwrap().success());
    assert!(!quit_on(&name, TIMEOUT).unwrap());
    assert!(prepare_upgrade_on(&name, TIMEOUT).unwrap());
}

#[test]
fn second_server_on_same_name_is_refused() {
    let name = r"\\.\pipe\easicam-test-single-1";
    let _rx = start_server(name);

    let err = bind(name).err().expect("a second server must not start");
    assert!(err.raw_os_error().is_some());
}

/// Answer pings on `rx` until it closes.
fn answer_pings(rx: Receiver<Request>) {
    thread::spawn(move || {
        for req in rx {
            if req.cmd == Command::Ping {
                let _ = req.reply.send(Command::Pong);
            }
        }
    });
}

/// Open a raw client connection and send nothing.
fn idle_client(name: &str) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(name)
        .unwrap()
}

#[test]
fn idle_clients_do_not_lock_out_the_launcher() {
    let name = r"\\.\pipe\easicam-test-idle-1";
    answer_pings(start_server(name));

    // More silent clients than there are pipe instances.
    let mut idle = Vec::new();
    let mut blocked = false;
    for _ in 0..6 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
        {
            Ok(f) => idle.push(f),
            Err(_) => blocked = true,
        }
    }
    assert!(blocked || idle.len() == 6);

    // After the idle timeout the server drops them and a probe gets through.
    thread::sleep(IDLE_TIMEOUT + Duration::from_millis(500));
    let probe = probe_on(name, TIMEOUT).unwrap();
    assert!(matches!(probe, Probe::Alive(_)), "got {probe:?}");
    drop(idle);
}

#[test]
fn idle_client_is_disconnected() {
    use std::io::Read;
    let name = r"\\.\pipe\easicam-test-idle-2";
    answer_pings(start_server(name));

    let mut client = idle_client(name);
    let started = Instant::now();
    let mut buf = [0u8; 1];
    // The server closes the connection: read returns EOF or a broken-pipe error.
    let n = client.read(&mut buf).unwrap_or(0);
    assert_eq!(n, 0);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= IDLE_TIMEOUT - Duration::from_millis(200),
        "closed too early: {elapsed:?}"
    );
    assert!(
        elapsed < IDLE_TIMEOUT + Duration::from_secs(2),
        "closed too late: {elapsed:?}"
    );
}
