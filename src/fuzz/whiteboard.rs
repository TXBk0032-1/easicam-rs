//! Fuzz tests for the EasiNote client against a stand-in receiver on a port
//! of its own that answers with random, damaged, endless or missing frames.
//! (The real receiver's port, 3123, is never touched.)

use super::*;
use crate::test_rng::{Rng, iterations, seeds};
use std::net::TcpListener;
use std::thread;

fn frame(id: i32, body: &[u8]) -> Vec<u8> {
    let mut f = ((body.len() + 4) as i32).to_le_bytes().to_vec();
    f.extend(id.to_le_bytes());
    f.extend(body);
    f
}

/// One thing the stand-in receiver sends.
fn reply(rng: &mut Rng) -> Vec<u8> {
    let versions: [&[u8]; 9] = [
        br#"{"Version":"3.0.0.0"}"#,
        br#"{"Version":"2.1.0.31"}"#,
        br#"{"Version":"0.0.0.0"}"#,
        br#"{"Version":{"Major":5,"Minor":2}}"#,
        br#"{"Version":{"Major":-1,"Minor":99999999999}}"#,
        br#"{"Version":"1.2.3.4.5"}"#,
        br#"{"Version":null}"#,
        br#"{}"#,
        b"\xff\xfe not json",
    ];
    let responses: [&[u8]; 6] = [
        br#"{"Paras":["1"]}"#,
        br#"{"Paras":["0"]}"#,
        br#"{"Paras":[1]}"#,
        br#"{"Paras":[]}"#,
        br#"{"Paras":"1"}"#,
        b"[",
    ];
    match rng.below(10) {
        0 => frame(
            *rng.pick(&[SERVER_CONTACTED, RESPONSE_SERVER_INFO]),
            rng.pick(&versions),
        ),
        1 => frame(RESPONSE_NOTE_INFO2, rng.pick(&versions)),
        2 | 3 => frame(RESPONSE, rng.pick(&responses)),
        4 => {
            let n = rng.below(30);
            frame(rng.next_u64() as i32, &rng.bytes(n))
        }
        // Lengths out of range or lying.
        5 => (*rng.pick(&[0i32, 3, -1, i32::MIN, i32::MAX, 4 * 1024 * 1024 + 1]))
            .to_le_bytes()
            .to_vec(),
        6 => {
            let mut f = frame(RESPONSE, br#"{"Paras":["1"]}"#);
            f.truncate(rng.below(f.len()));
            f
        }
        7 => {
            let n = rng.below(9);
            rng.bytes(n)
        }
        _ => frame(RESPONSE_SERVER_INFO, br#"{"Version":"3.0.0.0"}"#),
    }
}

/// Whatever the receiver sends, a send or a check ends by itself shortly
/// after its deadline, never panics, and succeeds only if the receiver
/// said yes to every photo.
#[test]
fn any_receiver_reply_ends_the_exchange_in_time() {
    for seed in seeds(iterations(40)) {
        let mut rng = Rng::new(seed);
        let script: Vec<Vec<u8>> = (0..rng.below(8)).map(|_| reply(&mut rng)).collect();
        let hang_up = rng.chance(0.5);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sent = script.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            for part in &sent {
                if stream.write_all(part).is_err() {
                    return;
                }
            }
            if hang_up {
                return;
            }
            // Read what the client sends until it goes away.
            let mut sink = [0u8; 4096];
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                match stream.read(&mut sink) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(e)
                        if e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => return,
                }
            }
        });
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let paths: Vec<String> = (0..rng.below(3) + 1)
            .map(|i| format!("C:\\p\\{i}.jpg"))
            .collect();
        let check = rng.chance(0.3);
        let started = Instant::now();
        let deadline = started + Duration::from_millis(400);
        let result = if check {
            negotiate(&mut stream, deadline)
        } else {
            transact(&mut stream, &paths, deadline)
        };
        let took = started.elapsed();
        assert!(
            took < Duration::from_millis(400 + 450),
            "seed {seed}: took {took:?} with {script:02x?}"
        );
        if result.is_ok() && !check {
            let yes = frame(RESPONSE, br#"{"Paras":["1"]}"#);
            let yeses = script.iter().filter(|p| **p == yes).count();
            assert!(
                yeses >= paths.len(),
                "seed {seed}: sent without a yes for every photo"
            );
        }
        drop(stream);
        server.join().unwrap();
    }
}

/// Version strings of any shape parse or fail, and parsing is consistent
/// with the order of the numbers.
#[test]
fn version_strings_parse_safely() {
    let parts = [
        "0",
        "1",
        "2",
        "32",
        "4294967295",
        "4294967296",
        "-1",
        "",
        " 1",
        "x",
        "01",
    ];
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let s = (0..rng.below(6))
            .map(|_| *rng.pick(&parts))
            .collect::<Vec<_>>()
            .join(".");
        if let Some(v) = Version::parse(&s) {
            let numbers: Vec<u32> = s.split('.').filter_map(|p| p.parse().ok()).collect();
            assert_eq!(v.major, numbers[0], "{s}");
            assert!(
                v >= Version {
                    major: v.major,
                    minor: 0,
                    build: 0,
                    revision: 0
                }
            );
        }
        let body = serde_json::to_vec(&json!({ "Version": s })).unwrap();
        let _ = parse_version(&body, "Version");
    }
}
