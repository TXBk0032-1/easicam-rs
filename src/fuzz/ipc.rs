//! Fuzz tests for the control-pipe framing: random and damaged byte
//! streams, delivered whole, a byte at a time or with interruptions, against
//! a plain reading of the format.

use super::*;
use crate::test_rng::{Rng, iterations, seeds};

const ALL: [Command; 12] = [
    Command::QuitIfIdle,
    Command::ClassActive,
    Command::Show,
    Command::ShowDebug,
    Command::ShowFromWhiteboard,
    Command::Hide,
    Command::Release,
    Command::Ping,
    Command::Pong,
    Command::Starting,
    Command::Stopping,
    Command::Quit,
];

/// A reader that hands out at most `chunk` bytes a call and now and then
/// reports `Interrupted` (a signal, a cancelled wait), as a pipe may.
struct Trickle<'a> {
    data: &'a [u8],
    at: usize,
    rng: Rng,
    chunk: usize,
    interrupts: bool,
    /// Bytes handed out, to check nothing reads past a frame.
    read: usize,
}

impl Read for Trickle<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.interrupts && self.rng.chance(0.2) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "signal"));
        }
        let n = buf
            .len()
            .min(self.data.len() - self.at)
            .min(1 + self.rng.below(self.chunk));
        buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
        self.at += n;
        self.read += n;
        Ok(n)
    }
}

#[derive(Debug, PartialEq)]
enum Expect {
    End,
    Frame(Result<Command, WireError>),
    /// The stream ends inside a frame.
    Broken,
}

/// The next frame of `data` from `at` as the format describes it, and
/// where the one after starts.
fn reference(data: &[u8], at: usize) -> (Expect, usize) {
    let rest = &data[at..];
    if rest.is_empty() {
        return (Expect::End, at);
    }
    if rest.len() < 4 {
        return (Expect::Broken, data.len());
    }
    let len = u32::from_le_bytes(rest[..4].try_into().unwrap());
    if len == 0 || len > MAX_FRAME_LEN {
        // The body is not read: what follows is not trusted.
        return (Expect::Frame(Err(WireError::BadLength(len))), at + 4);
    }
    let len = len as usize;
    if rest.len() < 4 + len {
        return (Expect::Broken, data.len());
    }
    let body = &rest[4..4 + len];
    let result = match body {
        [] | [_] => Err(WireError::Truncated),
        [v, ..] if *v != PROTOCOL_VERSION => Err(WireError::Version(*v)),
        [_, t, ..] => ALL
            .into_iter()
            .find(|c| encode(*c)[5] == *t)
            .ok_or(WireError::UnknownTag(*t)),
    };
    (Expect::Frame(result), at + 4 + len)
}

/// A stream of valid frames, damaged ones, odd lengths and noise.
fn stream(rng: &mut Rng) -> Vec<u8> {
    let mut out = vec![];
    for _ in 0..rng.below(8) {
        match rng.below(8) {
            0..=3 => out.extend(encode(*rng.pick(&ALL))),
            4 => {
                // A longer body: extra bytes after the tag are ignored.
                let n = rng.below(40) as u32 + 2;
                out.extend(n.to_le_bytes());
                out.push(PROTOCOL_VERSION);
                out.push(rng.below(8) as u8);
                out.extend(rng.bytes(n as usize - 2));
            }
            5 => {
                let len = *rng.pick(&[0, 1, MAX_FRAME_LEN, MAX_FRAME_LEN + 1, u32::MAX]);
                out.extend(len.to_le_bytes());
            }
            6 => {
                let mut f = encode(*rng.pick(&ALL));
                let i = rng.below(f.len());
                f[i] = rng.next_u64() as u8;
                out.extend(f);
            }
            _ => {
                let n = rng.below(7);
                out.extend(rng.bytes(n));
            }
        }
    }
    out
}

/// Whatever arrives, `read_frame` reads exactly the frame the format
/// describes, never past it and never more than it may allocate, however
/// the bytes are split up, and never panics.
#[test]
fn random_streams_read_as_the_format_says() {
    for seed in seeds(iterations(20000)) {
        let mut rng = Rng::new(seed);
        let data = stream(&mut rng);
        let mut r = Trickle {
            data: &data,
            at: 0,
            rng: Rng::new(seed ^ 0xABCD),
            chunk: *rng.pick(&[1, 2, 3, 64]),
            interrupts: rng.chance(0.5),
            read: 0,
        };
        let mut at = 0;
        for frame in 0.. {
            let (want, next) = reference(&data, at);
            let got = match read_frame(&mut r) {
                Ok(None) => Expect::End,
                Ok(Some(result)) => Expect::Frame(result),
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "seed {seed}");
                    Expect::Broken
                }
            };
            assert_eq!(got, want, "seed {seed} frame {frame}: {data:02x?}");
            if want == Expect::Broken || want == Expect::End {
                break;
            }
            assert_eq!(
                r.read, next,
                "seed {seed} frame {frame}: read past the frame"
            );
            at = next;
            if matches!(want, Expect::Frame(Err(WireError::BadLength(_)))) {
                // The server closes the connection here.
                break;
            }
        }
    }
}

/// Every command written is read back, whatever the stream does in between.
#[test]
fn written_commands_read_back_through_any_split() {
    for seed in seeds(iterations(5000)) {
        let mut rng = Rng::new(seed);
        let commands: Vec<Command> = (0..rng.below(20)).map(|_| *rng.pick(&ALL)).collect();
        let mut data = vec![];
        for &c in &commands {
            write_command(&mut data, c).unwrap();
        }
        let mut r = Trickle {
            data: &data,
            at: 0,
            rng: Rng::new(seed),
            chunk: 1 + rng.below(7),
            interrupts: true,
            read: 0,
        };
        for &c in &commands {
            assert_eq!(read_frame(&mut r).unwrap(), Some(Ok(c)), "seed {seed}");
        }
        assert_eq!(read_frame(&mut r).unwrap(), None, "seed {seed}");
    }
}
