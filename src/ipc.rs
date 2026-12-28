//! Control-pipe wire format (design doc §4.3).
//!
//! Frame layout (all integers little-endian):
//!
//! ```text
//! u32 len      number of bytes that follow (version + tag + body)
//! u8  version  PROTOCOL_VERSION; a different value is rejected
//! u8  tag      command code, see [`Command`]
//! ...          body (empty for the current commands)
//! ```
//!
//! Raw frames are never sent through the pipe (§4.3); this module only carries commands.

use std::io::{self, Read, Write};
use std::sync::mpsc::Sender;

pub const PROTOCOL_VERSION: u8 = 1;

/// Upper bound for `len`. Any longer frame is treated as corrupt, so a bad peer
/// cannot make us allocate arbitrary memory.
pub const MAX_FRAME_LEN: u32 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Show the window (desktop icon).
    Show,
    /// 显示窗口并开启本次直播的性能统计。
    ShowDebug,
    /// 以白板调用场景显示窗口。
    ShowFromWhiteboard,
    /// Close the window and return to the resident state.
    Hide,
    /// Release the camera so the old application can use it (Q1).
    Release,
    /// Liveness probe; the resident process answers with [`Command::Pong`].
    Ping,
    Pong,
    /// 窗口尚未初始化。
    Starting,
    /// 常驻进程正在释放摄像头并收尾会话。
    Stopping,
    /// Exit the resident process.
    Quit,
    /// 仅当没有课堂窗口时退出。由常驻主循环一次完成判断与退出。
    QuitIfIdle,
    /// 展台仍在使用，升级程序须保留当前会话。
    ClassActive,
}

impl Command {
    fn tag(self) -> u8 {
        match self {
            Command::Show => 1,
            Command::Hide => 2,
            Command::Release => 3,
            Command::Ping => 4,
            Command::Pong => 5,
            Command::Quit => 6,
            Command::ShowDebug => 7,
            Command::Starting => 8,
            Command::Stopping => 9,
            Command::ShowFromWhiteboard => 10,
            Command::QuitIfIdle => 11,
            Command::ClassActive => 12,
        }
    }

    fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            1 => Command::Show,
            2 => Command::Hide,
            3 => Command::Release,
            4 => Command::Ping,
            5 => Command::Pong,
            6 => Command::Quit,
            7 => Command::ShowDebug,
            8 => Command::Starting,
            9 => Command::Stopping,
            10 => Command::ShowFromWhiteboard,
            11 => Command::QuitIfIdle,
            12 => Command::ClassActive,
            _ => return None,
        })
    }
}

/// A command received from a client. Ping and completed Release requests are
/// acknowledged with Pong; Release waits for the capture thread to close the device.
pub struct Request {
    pub cmd: Command,
    pub reply: Sender<Command>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    /// Length prefix is 0 or above [`MAX_FRAME_LEN`].
    BadLength(u32),
    /// Peer speaks another protocol version.
    Version(u8),
    /// Unknown command tag.
    UnknownTag(u8),
    /// Frame body is shorter than the version and tag bytes.
    Truncated,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::BadLength(n) => write!(f, "frame length {n} out of range"),
            WireError::Version(v) => write!(f, "protocol version {v}, expected {PROTOCOL_VERSION}"),
            WireError::UnknownTag(t) => write!(f, "unknown command tag {t}"),
            WireError::Truncated => write!(f, "truncated frame"),
        }
    }
}

impl std::error::Error for WireError {}

/// Encode one command as a complete frame, length prefix included.
pub fn encode(cmd: Command) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    out.extend_from_slice(&2u32.to_le_bytes());
    out.push(PROTOCOL_VERSION);
    out.push(cmd.tag());
    out
}

/// Decode a frame body (the bytes after the length prefix).
pub fn decode_body(body: &[u8]) -> Result<Command, WireError> {
    let [version, tag, ..] = body else {
        return Err(WireError::Truncated);
    };
    if *version != PROTOCOL_VERSION {
        return Err(WireError::Version(*version));
    }
    Command::from_tag(*tag).ok_or(WireError::UnknownTag(*tag))
}

/// Read one complete frame from a stream.
///
/// Returns `Ok(None)` on a clean end of stream before any byte of the next frame.
pub fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<Result<Command, WireError>>> {
    let mut len_buf = [0u8; 4];
    let mut got = 0;
    while got < len_buf.len() {
        match r.read(&mut len_buf[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            // EOF in the middle of the length prefix: the peer sent a broken frame.
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "end of stream inside frame length prefix",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(len_buf);
    if len == 0 || len > MAX_FRAME_LEN {
        return Ok(Some(Err(WireError::BadLength(len))));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    Ok(Some(decode_body(&body)))
}

/// Write one command as a complete frame.
pub fn write_command<W: Write>(w: &mut W, cmd: Command) -> io::Result<()> {
    w.write_all(&encode(cmd))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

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

    #[test]
    fn round_trip_every_command() {
        for cmd in ALL {
            let bytes = encode(cmd);
            let mut r = Cursor::new(bytes);
            let got = read_frame(&mut r).unwrap().unwrap();
            assert_eq!(got, Ok(cmd));
        }
    }

    #[test]
    fn stream_of_frames_then_eof() {
        let mut buf = Vec::new();
        for cmd in [Command::Release, Command::Show] {
            write_command(&mut buf, cmd).unwrap();
        }
        let mut r = Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap(), Some(Ok(Command::Release)));
        assert_eq!(read_frame(&mut r).unwrap(), Some(Ok(Command::Show)));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn rejects_wrong_version() {
        let mut bytes = encode(Command::Show);
        bytes[4] = PROTOCOL_VERSION + 1;
        let mut r = Cursor::new(bytes);
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some(Err(WireError::Version(2)))
        );
    }

    #[test]
    fn rejects_unknown_tag() {
        let mut bytes = encode(Command::Show);
        bytes[5] = 200;
        let mut r = Cursor::new(bytes);
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some(Err(WireError::UnknownTag(200)))
        );
    }

    #[test]
    fn rejects_oversized_and_zero_length() {
        let mut r = Cursor::new((MAX_FRAME_LEN + 1).to_le_bytes().to_vec());
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some(Err(WireError::BadLength(MAX_FRAME_LEN + 1)))
        );
        let mut r = Cursor::new(0u32.to_le_bytes().to_vec());
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some(Err(WireError::BadLength(0)))
        );
    }

    #[test]
    fn short_body_is_truncated_error() {
        assert_eq!(decode_body(&[PROTOCOL_VERSION]), Err(WireError::Truncated));
        assert_eq!(decode_body(&[]), Err(WireError::Truncated));
    }

    #[test]
    fn truncated_stream_is_io_error() {
        // Length says 2 bytes but only 1 follows.
        let mut r = Cursor::new(vec![2, 0, 0, 0, PROTOCOL_VERSION]);
        assert!(read_frame(&mut r).is_err());
    }

    #[test]
    fn partial_length_prefix_is_error() {
        let mut r = Cursor::new(vec![2, 0]);
        let err = read_frame(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[cfg(test)]
#[path = "fuzz/ipc.rs"]
mod fuzz;
