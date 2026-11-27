//! Fault tests for the control-pipe server on a real named pipe of its own:
//! clients that send noise, stall, drip bytes or vanish, and whether a
//! launcher still gets through afterwards.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};
use crate::watchdog::{Probe, probe_on};
use std::io::{Read, Write};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// A server on a fresh pipe name whose main loop answers pings and keeps
/// every command it gets.
fn server(tag: &str) -> (String, Receiver<Command>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        r"\\.\pipe\easicam-fuzz-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let reservation = reserve_instance(&name).unwrap();
    let listener = bind(&name).unwrap();
    let (tx, rx) = channel::<Request>();
    thread::spawn(move || {
        let _reservation = reservation;
        listener.serve(tx);
    });
    let (seen_tx, seen) = channel();
    thread::spawn(move || {
        for req in rx {
            if matches!(req.cmd, Command::Ping | Command::Release) {
                let _ = req.reply.send(Command::Pong);
            }
            let _ = seen_tx.send(req.cmd);
        }
    });
    (name, seen)
}

fn connect(name: &str) -> io::Result<File> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
        {
            Ok(f) => return Ok(f),
            // All instances busy, or the next one not created yet.
            Err(e) if Instant::now() < deadline && e.raw_os_error() == Some(231) => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

fn ping(name: &str) -> Duration {
    let started = Instant::now();
    match probe_on(name, Duration::from_millis(200)).unwrap() {
        Probe::Alive(_) => started.elapsed(),
        other => panic!("server did not answer: {other:?}"),
    }
}

/// The commands a client's bytes stand for, up to the first frame the
/// server would close the connection on.
fn commands_in(mut data: &[u8]) -> Vec<Command> {
    let mut out = vec![];
    while let Ok(Some(Ok(c))) = ipc::read_frame(&mut data) {
        out.push(c);
    }
    out
}

/// Clients that send noise, damaged frames or half a frame and hang up:
/// the server passes on exactly the commands their bytes hold, never one
/// they do not, and keeps answering the launcher.
#[test]
fn noisy_clients_neither_inject_commands_nor_stop_the_server() {
    let (name, seen) = server("noise");
    for seed in seeds(iterations(60)) {
        let mut rng = Rng::new(seed);
        let mut data = vec![];
        for _ in 0..rng.below(5) {
            match rng.below(4) {
                // Leave out Quit, Release and Ping: they would end or block
                // the stand-in main loop, and none is special to the framing.
                0 => data.extend(ipc::encode(*rng.pick(&[Command::Show, Command::Hide]))),
                1 => {
                    let n = rng.below(9);
                    data.extend(rng.bytes(n));
                }
                2 => data.extend((rng.next_u64() as u32).to_le_bytes()),
                _ => {
                    let mut f = ipc::encode(Command::Show);
                    let i = rng.below(f.len());
                    f[i] ^= 1 << rng.below(8);
                    data.extend(f);
                }
            }
        }
        let want = commands_in(&data);
        if want
            .iter()
            .any(|c| !matches!(c, Command::Show | Command::Hide | Command::Pong))
        {
            // A damaged frame turned into a command that ends or blocks
            // the stand-in main loop.
            continue;
        }
        let mut f = connect(&name).unwrap();
        let _ = f.write_all(&data);
        drop(f);
        let mut got = vec![];
        while got.len() < want.len() {
            match seen.recv_timeout(Duration::from_secs(3)) {
                Ok(c) => got.push(c),
                Err(_) => break,
            }
        }
        assert_eq!(got, want, "seed {seed}: {data:02x?}");
        assert!(
            seen.recv_timeout(Duration::from_millis(20)).is_err(),
            "seed {seed}: a command that was not sent"
        );
    }
    let took = ping(&name);
    assert!(took < Duration::from_millis(200), "ping took {took:?}");
}

/// A client that connects and says nothing is dropped after the idle
/// timeout, and so is one that sends a frame a byte at a time too slowly.
#[test]
fn silent_and_dripping_clients_are_dropped() {
    let (name, _seen) = server("idle");
    let mut silent = connect(&name).unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 1];
    // The server hangs up: the read ends instead of blocking for ever.
    let _ = silent.read(&mut buf);
    let waited = started.elapsed();
    assert!(
        waited >= IDLE_TIMEOUT - Duration::from_millis(100)
            && waited < IDLE_TIMEOUT + Duration::from_secs(1),
        "idle client dropped after {waited:?}"
    );

    let mut drip = connect(&name).unwrap();
    let started = Instant::now();
    let served = ipc::encode(Command::Ping).iter().all(|b| {
        let sent = drip.write_all(&[*b]).is_ok();
        thread::sleep(Duration::from_millis(700));
        sent
    }) && matches!(ipc::read_frame(&mut drip), Ok(Some(Ok(Command::Pong))));
    assert!(
        !served,
        "a frame dripped over {:?} was served",
        started.elapsed()
    );
}

/// Every instance taken by clients that say nothing: the launcher's ping
/// does not get through until they time out. That is reported as busy, not
/// hung, so the process is neither killed nor replaced.
#[test]
fn idle_clients_on_every_instance_hold_the_launcher_off_until_they_time_out() {
    let (name, _seen) = server("full");
    let held: Vec<File> = (0..MAX_INSTANCES)
        .map(|_| connect(&name).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(100));
    let probe = probe_on(&name, Duration::from_millis(200)).unwrap();
    assert!(matches!(probe, Probe::Busy), "{probe:?}");
    let started = Instant::now();
    let answered = loop {
        if let Probe::Alive(_) = probe_on(&name, Duration::from_millis(200)).unwrap() {
            break started.elapsed();
        }
        assert!(started.elapsed() < Duration::from_secs(5), "never answered");
    };
    assert!(
        answered <= IDLE_TIMEOUT + Duration::from_millis(500),
        "{answered:?}"
    );
    drop(held);
}

/// The same with the launcher: while every instance is held by idle clients
/// the resident process is busy, not hung. The launcher must not start another
/// resident process, and shows the window once the idle clients time out.
#[test]
fn a_launch_waits_for_idle_clients_instead_of_starting_another_process() {
    use crate::watchdog::{Outcome, launch_on};
    use std::sync::atomic::AtomicUsize;

    let (name, seen) = server("launch-full");
    let held: Vec<File> = (0..MAX_INSTANCES)
        .map(|_| connect(&name).unwrap())
        .collect();
    thread::sleep(Duration::from_millis(100));
    let spawned = AtomicUsize::new(0);
    let outcome = launch_on(
        &name,
        || {
            spawned.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        Duration::from_millis(200),
        true,
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Shown);
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        Command::Ping
    );
    assert_eq!(
        seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        Command::ShowDebug
    );
    assert_eq!(
        spawned.load(Ordering::SeqCst),
        0,
        "a second process was started"
    );
    drop(held);
}

/// A client that sends a ping and never reads the pong does not hold up
/// the server for anyone else.
#[test]
fn a_client_that_never_reads_does_not_block_others() {
    let (name, _seen) = server("deaf");
    let mut deaf = vec![];
    for _ in 0..3 {
        let mut f = connect(&name).unwrap();
        for _ in 0..200 {
            if f.write_all(&ipc::encode(Command::Ping)).is_err() {
                break;
            }
        }
        deaf.push(f);
    }
    let took = ping(&name);
    assert!(took < Duration::from_millis(200), "ping took {took:?}");
    drop(deaf);
}
