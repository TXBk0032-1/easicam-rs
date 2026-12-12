//! EasiNote local action-protocol client, matching EasiCamera 2.1.0.4419.

use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const ADDRESS: &str = "127.0.0.1:3123";
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGES: usize = 64;
const MIN_NOTE_INFO2_VERSION: Version = Version {
    major: 2,
    minor: 1,
    build: 0,
    revision: 32,
};

const APP_HANDSHAKE: i32 = 1;
const SERVER_CONTACTED: i32 = 3;
#[cfg(any(windows, test))]
const ACTIVATE_EASINOTE: i32 = 31;
const INSERT_PICTURE: i32 = 65;
const RESPONSE: i32 = 20;
const REQUEST_SERVER_INFO: i32 = 95;
const RESPONSE_SERVER_INFO: i32 = 96;
const REQUEST_NOTE_INFO2: i32 = 251;
const RESPONSE_NOTE_INFO2: i32 = 252;

/// Sends photos through the local EasiNote action server. Success means the
/// local server returned a successful response for every photo insertion.
pub fn send(paths: &[PathBuf]) -> io::Result<()> {
    let paths = validate_paths(paths)?;
    let mut stream = connect()?;
    transact(&mut stream, &paths, Instant::now() + OPERATION_TIMEOUT)
}

/// 仅白板拉起的 Windows 窗口需要在插图后切回白板。
#[cfg(windows)]
pub(crate) fn send_and_return(paths: &[PathBuf]) -> io::Result<()> {
    let paths = validate_paths(paths)?;
    let mut stream = connect()?;
    insert_and_return(&mut stream, &paths, Instant::now() + OPERATION_TIMEOUT)
}

#[cfg(any(windows, test))]
fn insert_and_return(
    stream: &mut TcpStream,
    paths: &[String],
    deadline: Instant,
) -> io::Result<()> {
    transact(stream, paths, deadline)?;
    // 4419 的 ActivateEasiNoteMessage 未设置 Parameter，序列化后是 JSON null。
    // 插图已经确认，激活失败也不能回滚照片或提示用户重复插入。
    if let Err(error) = send_frame(stream, ACTIVATE_EASINOTE, b"null", deadline) {
        crate::diagnostic!("白板已接收照片，激活请求发送失败：{error}");
    }
    Ok(())
}

fn connect() -> io::Result<TcpStream> {
    let address = ADDRESS
        .parse::<SocketAddr>()
        .expect("static socket address");
    let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(|error| connect_error(error, ADDRESS))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

/// Checks the local receiver and active EasiNote before taking a live photo.
pub fn check_available() -> io::Result<()> {
    let mut stream = connect()?;
    negotiate(&mut stream, Instant::now() + OPERATION_TIMEOUT)
}
fn validate_paths(paths: &[PathBuf]) -> io::Result<Vec<String>> {
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no photos selected",
        ));
    }
    if paths.len() > MAX_IMAGES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many photos in one send",
        ));
    }
    let mut result = Vec::with_capacity(paths.len());
    for path in paths {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "photo path is not a file",
            ));
        }
        let path = path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "photo path cannot be represented as UTF-8",
            )
        })?;
        if path.len() > 32 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "photo path is too long",
            ));
        }
        result.push(path.to_owned());
    }
    Ok(result)
}

fn transact(stream: &mut TcpStream, paths: &[String], deadline: Instant) -> io::Result<()> {
    negotiate(stream, deadline)?;

    for path in paths {
        let body =
            serde_json::to_vec(&json!({ "Paras": [path, "EasiCamera"] })).map_err(json_error)?;
        send_frame(stream, INSERT_PICTURE, &body, deadline)?;
        let response = loop {
            let (id, body) = read_frame(stream, deadline)?;
            if id == RESPONSE {
                break body;
            }
        };
        if parse_response_code(&response)? != "1" {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "EasiNote did not accept the photo",
            ));
        }
    }
    stream.flush()?;
    Ok(())
}

fn negotiate(stream: &mut TcpStream, deadline: Instant) -> io::Result<()> {
    let handshake = serde_json::to_vec(&json!({ "Paras": ["EasiCamera"] })).map_err(json_error)?;
    send_frame(stream, APP_HANDSHAKE, &handshake, deadline)?;
    send_frame(stream, REQUEST_SERVER_INFO, b"{}", deadline)?;

    let server_version = loop {
        let (id, body) = read_frame(stream, deadline)?;
        if id == RESPONSE_SERVER_INFO || id == SERVER_CONTACTED {
            break parse_version(&body, "Version")?;
        }
    };

    if server_version >= MIN_NOTE_INFO2_VERSION {
        send_frame(
            stream,
            REQUEST_NOTE_INFO2,
            br#"{"SessionId":null}"#,
            deadline,
        )?;
        let note_version = loop {
            let (id, body) = read_frame(stream, deadline)?;
            if id == RESPONSE_NOTE_INFO2 {
                break parse_version(&body, "Version")?;
            }
        };
        if note_version.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "EasiNote is not running or cannot receive photos",
            ));
        }
    }

    Ok(())
}

fn send_frame(
    stream: &mut TcpStream,
    message_id: i32,
    body: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "EasiNote protocol response timed out",
        ));
    }
    stream.set_write_timeout(Some(remaining.min(Duration::from_secs(2))))?;
    let payload_len = 4usize.checked_add(body.len()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "protocol frame length overflow",
        )
    })?;
    if payload_len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "protocol frame exceeds size limit",
        ));
    }
    let mut frame = Vec::with_capacity(payload_len + 4);
    frame.extend_from_slice(&(payload_len as i32).to_le_bytes());
    frame.extend_from_slice(&message_id.to_le_bytes());
    frame.extend_from_slice(body);
    stream.write_all(&frame)?;
    Ok(())
}

fn read_frame(stream: &mut TcpStream, deadline: Instant) -> io::Result<(i32, Vec<u8>)> {
    let mut len = [0u8; 4];
    read_deadline(stream, &mut len, deadline)?;
    let len = i32::from_le_bytes(len);
    if !(4..=MAX_MESSAGE_BYTES as i32).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid EasiNote frame length",
        ));
    }
    let mut payload = vec![0u8; len as usize];
    read_deadline(stream, &mut payload, deadline)?;
    let id = i32::from_le_bytes(payload[..4].try_into().expect("four-byte message id"));
    Ok((id, payload[4..].to_vec()))
}

fn read_deadline(
    stream: &mut TcpStream,
    mut buffer: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buffer.is_empty() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "EasiNote protocol response timed out",
            ));
        }
        match stream.read(buffer) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "EasiNote closed the connection",
                ));
            }
            Ok(read) => buffer = &mut buffer[read..],
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn parse_version(body: &[u8], property: &str) -> io::Result<Version> {
    let value: Value = serde_json::from_slice(body).map_err(json_error)?;
    let version = value.get(property).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "EasiNote response is missing its version",
        )
    })?;
    if let Some(version) = version.as_str() {
        return Version::parse(version)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid EasiNote version"));
    }
    // DataContractJsonSerializer 写入 System.Version 的私有字段。
    // 版本未指定内部版本号或修订号时，对应字段为 -1。
    let part = |field, alias, optional| -> io::Result<u32> {
        match version.get(field).or_else(|| version.get(alias)) {
            Some(value) if optional && value.as_i64() == Some(-1) => Ok(0),
            None if optional => Ok(0),
            Some(value) => value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(invalid_version),
            None => Err(invalid_version()),
        }
    };
    Ok(Version {
        major: part("_Major", "Major", false)?,
        minor: part("_Minor", "Minor", false)?,
        build: part("_Build", "Build", true)?,
        revision: part("_Revision", "Revision", true)?,
    })
}

fn parse_response_code(body: &[u8]) -> io::Result<String> {
    let value: Value = serde_json::from_slice(body).map_err(json_error)?;
    value
        .get("Paras")
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid EasiNote response"))
}

fn invalid_version() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid EasiNote version")
}

fn json_error(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn connect_error(error: io::Error, address: &str) -> io::Error {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::AddrNotAvailable
    ) {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("EasiNote receiver is not available at {address}"),
        )
    } else {
        error
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    major: u32,
    minor: u32,
    build: u32,
    revision: u32,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(str::parse::<u32>);
        let major = parts.next()?.ok()?;
        let minor = parts.next()?.ok()?;
        let build = parts.next().and_then(|part| part.ok()).unwrap_or(0);
        let revision = parts.next().and_then(|part| part.ok()).unwrap_or(0);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            build,
            revision,
        })
    }

    fn is_zero(self) -> bool {
        self == Self {
            major: 0,
            minor: 0,
            build: 0,
            revision: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn receive_frame(stream: &mut TcpStream) -> (i32, Vec<u8>) {
        let mut len = [0; 4];
        stream.read_exact(&mut len).unwrap();
        let len = i32::from_le_bytes(len) as usize;
        assert!((4..=MAX_MESSAGE_BYTES).contains(&len));
        let mut payload = vec![0; len];
        stream.read_exact(&mut payload).unwrap();
        (
            i32::from_le_bytes(payload[..4].try_into().unwrap()),
            payload[4..].to_vec(),
        )
    }

    fn send_test_frame(stream: &mut TcpStream, id: i32, body: &[u8]) {
        let len = 4 + body.len();
        stream.write_all(&(len as i32).to_le_bytes()).unwrap();
        stream.write_all(&id.to_le_bytes()).unwrap();
        stream.write_all(body).unwrap();
    }

    #[test]
    fn mock_receiver_validates_handshake_and_accepts_photo_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (id, body) = receive_frame(&mut stream);
            assert_eq!(id, APP_HANDSHAKE);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({ "Paras": ["EasiCamera"] })
            );
            let (id, body) = receive_frame(&mut stream);
            assert_eq!(id, REQUEST_SERVER_INFO);
            assert_eq!(body, b"{}");
            send_test_frame(
                &mut stream,
                RESPONSE_SERVER_INFO,
                br#"{"Version":{"_Build":-1,"_Major":3,"_Minor":0,"_Revision":-1}}"#,
            );
            let (id, body) = receive_frame(&mut stream);
            assert_eq!(id, REQUEST_NOTE_INFO2);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["SessionId"],
                Value::Null
            );
            send_test_frame(
                &mut stream,
                RESPONSE_NOTE_INFO2,
                br#"{"Version":{"_Build":2,"_Major":3,"_Minor":0,"_Revision":1}}"#,
            );
            let (id, body) = receive_frame(&mut stream);
            assert_eq!(id, INSERT_PICTURE);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({ "Paras": ["C:\\photos\\a.jpg", "EasiCamera"] })
            );
            send_test_frame(&mut stream, RESPONSE, br#"{"Paras":["1"]}"#);
            assert_eq!(receive_frame(&mut stream), (31, b"null".to_vec()));
        });

        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        insert_and_return(
            &mut stream,
            &[String::from(r"C:\photos\a.jpg")],
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn rejection_does_not_activate_the_whiteboard() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(receive_frame(&mut stream).0, APP_HANDSHAKE);
            assert_eq!(receive_frame(&mut stream).0, REQUEST_SERVER_INFO);
            send_test_frame(
                &mut stream,
                RESPONSE_SERVER_INFO,
                br#"{"Version":"2.1.0.31"}"#,
            );
            assert_eq!(receive_frame(&mut stream).0, INSERT_PICTURE);
            send_test_frame(&mut stream, RESPONSE, br#"{"Paras":["0"]}"#);
            assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        });
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let result = insert_and_return(
            &mut stream,
            &["x.jpg".into()],
            Instant::now() + Duration::from_secs(2),
        );
        assert!(result.is_err());
        drop(stream);
        server.join().unwrap();
    }

    #[test]
    fn modern_receiver_without_active_note_returns_not_connected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = receive_frame(&mut stream);
            let _ = receive_frame(&mut stream);
            send_test_frame(
                &mut stream,
                RESPONSE_SERVER_INFO,
                br#"{"Version":"3.0.0.0"}"#,
            );
            let _ = receive_frame(&mut stream);
            send_test_frame(
                &mut stream,
                RESPONSE_NOTE_INFO2,
                br#"{"Version":"0.0.0.0"}"#,
            );
        });
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let result = transact(
            &mut stream,
            &[String::from("x.jpg")],
            Instant::now() + Duration::from_secs(2),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotConnected);
        server.join().unwrap();
    }
}

#[cfg(test)]
#[path = "fuzz/whiteboard.rs"]
mod fuzz;
