//! Native Messaging host for the Turbo Launcher Brave companion.
//!
//! Chromium starts this process over stdio and passes one extension origin as
//! its only argument. The host validates that origin, validates every bounded
//! request envelope, and relays it to the resident's private Unix socket. It
//! never runs commands, follows browser-supplied paths, or writes the catalog.

#[path = "../browser_protocol.rs"]
mod browser_protocol;

use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use browser_protocol::{
    default_socket_path, read_frame, write_frame, ErrorCode, FrameError, ProtocolError,
    RequestEnvelope, ResponseEnvelope, MAX_INBOUND_FRAME, MAX_OUTBOUND_FRAME, PROTOCOL_VERSION,
};

const SOCKET_TIMEOUT: Duration = Duration::from_secs(35);

/// Why the host stopped.
#[derive(Debug)]
enum HostError {
    Frame(FrameError),
    Protocol(ProtocolError),
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(error) => write!(f, "{error}"),
            Self::Frame(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for HostError {}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let origin = match browser_protocol::validate_host_arguments(&arguments) {
        Ok(origin) => origin,
        Err(error) => {
            eprintln!("turbo-launcher-native-host: {error}");
            std::process::exit(2);
        }
    };

    let socket = match default_socket_path() {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("turbo-launcher-native-host: {error}");
            std::process::exit(2);
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    if let Err(error) = run(&origin, stdin.lock(), stdout.lock(), &socket) {
        eprintln!("turbo-launcher-native-host: {error}");
        std::process::exit(1);
    }
}

/// Relays framed requests until the browser closes stdin.
fn run<R: Read, W: Write>(
    origin: &str,
    mut input: R,
    mut output: W,
    socket: &Path,
) -> Result<(), HostError> {
    let mut relay = HostRelay::default();
    loop {
        let frame = match read_frame(&mut input, MAX_INBOUND_FRAME) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(FrameError::TooLarge) | Err(FrameError::Empty) => {
                write_failure(
                    &mut output,
                    0,
                    ErrorCode::InvalidRequest,
                    "The browser message frame is invalid",
                )?;
                return Err(HostError::Frame(FrameError::TooLarge));
            }
            Err(error) => return Err(HostError::Frame(error)),
        };

        let mut envelope = match RequestEnvelope::parse(&frame) {
            Ok(envelope) => envelope,
            Err(error) => {
                let id = serde_json::from_slice::<serde_json::Value>(&frame)
                    .ok()
                    .and_then(|value| value.get("id").and_then(|id| id.as_u64()))
                    .unwrap_or(0);
                write_failure(
                    &mut output,
                    id,
                    ErrorCode::InvalidRequest,
                    &error.to_string(),
                )?;
                continue;
            }
        };

        let request_id = envelope.id;
        // The browser-enforced manifest allowlist is authoritative; the host
        // still records the one real origin so the resident can recheck shape.
        envelope.origin = Some(origin.to_string());
        let forwarded = match envelope.to_bytes() {
            Ok(bytes) => bytes,
            Err(error) => {
                write_failure(
                    &mut output,
                    request_id,
                    ErrorCode::InvalidRequest,
                    &error.to_string(),
                )?;
                continue;
            }
        };

        let response = match relay.send(&forwarded, socket) {
            Ok(response) => response,
            Err(RelayError::Unavailable) => ResponseEnvelope::failure(
                request_id,
                ErrorCode::Unavailable,
                "The launcher is not running",
            ),
            Err(RelayError::Timeout) => ResponseEnvelope::failure(
                request_id,
                ErrorCode::Internal,
                "The launcher did not answer in time",
            ),
            Err(RelayError::Invalid) => {
                write_failure(
                    &mut output,
                    request_id,
                    ErrorCode::Internal,
                    "The launcher response was invalid",
                )?;
                continue;
            }
        };

        let bytes = match response.to_frame_bytes() {
            Ok(bytes) => bytes,
            Err(_) => {
                write_failure(
                    &mut output,
                    request_id,
                    ErrorCode::Internal,
                    "The browser response is too large",
                )?;
                continue;
            }
        };
        write_frame(&mut output, &bytes[4..], MAX_OUTBOUND_FRAME).map_err(HostError::Frame)?;
    }
}

enum RelayError {
    Unavailable,
    Timeout,
    Invalid,
}

#[derive(Default)]
struct HostRelay {
    stream: Option<UnixStream>,
}

impl HostRelay {
    /// Keeps one private socket for this browser port so the resident can
    /// clear live tabs the moment the connection closes.
    fn send(&mut self, request: &[u8], socket: &Path) -> Result<ResponseEnvelope, RelayError> {
        if self.stream.is_none() {
            let stream = UnixStream::connect(socket).map_err(|_| RelayError::Unavailable)?;
            stream
                .set_read_timeout(Some(SOCKET_TIMEOUT))
                .map_err(|_| RelayError::Unavailable)?;
            stream
                .set_write_timeout(Some(SOCKET_TIMEOUT))
                .map_err(|_| RelayError::Unavailable)?;
            self.stream = Some(stream);
        }
        let stream = self.stream.as_mut().expect("connected above");
        let result = relay_once(stream, request);
        if result.is_err() {
            // Never retry a request that may already have reached the resident;
            // the next browser request starts a fresh connection.
            self.stream = None;
        }
        result
    }
}

/// Sends one request over the private socket and validates the reply.
fn relay_once(stream: &mut UnixStream, request: &[u8]) -> Result<ResponseEnvelope, RelayError> {
    write_frame(stream, request, MAX_INBOUND_FRAME).map_err(|_| RelayError::Unavailable)?;
    let frame = read_frame(stream, MAX_OUTBOUND_FRAME)
        .map_err(|_| RelayError::Timeout)?
        .ok_or(RelayError::Invalid)?;
    let response: ResponseEnvelope =
        serde_json::from_slice(&frame).map_err(|_| RelayError::Invalid)?;
    if response.protocol != PROTOCOL_VERSION {
        return Err(RelayError::Invalid);
    }
    // The socket serves one request at a time, so the id is a hard check.
    let request_id = serde_json::from_slice::<serde_json::Value>(request)
        .ok()
        .and_then(|value| value.get("id").and_then(|id| id.as_u64()))
        .unwrap_or(0);
    if response.id != request_id {
        return Err(RelayError::Invalid);
    }
    Ok(response)
}

fn write_failure<W: Write>(
    output: &mut W,
    id: u64,
    code: ErrorCode,
    message: &str,
) -> Result<(), HostError> {
    let response = ResponseEnvelope::failure(id, code, message);
    let bytes = response
        .to_frame_bytes()
        .map_err(|_| HostError::Protocol(ProtocolError::ResponseTooLarge))?;
    write_frame(output, &bytes[4..], MAX_OUTBOUND_FRAME).map_err(HostError::Frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    const ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "turbo-launcher-host-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("test directory");
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn framed(message: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, message, MAX_INBOUND_FRAME).expect("frame");
        bytes
    }

    fn request_json(id: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": id,
            "request": {"type": "ping"},
        }))
        .expect("request")
    }

    #[test]
    fn one_host_process_reuses_one_private_socket_connection() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let resident = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept once");
            for expected in [5u64, 6u64] {
                let frame = read_frame(&mut stream, MAX_INBOUND_FRAME)
                    .expect("read")
                    .expect("frame");
                let envelope: RequestEnvelope = serde_json::from_slice(&frame).expect("envelope");
                assert_eq!(envelope.id, expected);
                let response =
                    ResponseEnvelope::success(envelope.id, browser_protocol::ResponsePayload::Pong);
                let bytes = response.to_frame_bytes().expect("response");
                write_frame(&mut stream, &bytes[4..], MAX_OUTBOUND_FRAME).expect("write");
            }
        });

        let mut input = Vec::new();
        input.extend(framed(&request_json(5)));
        input.extend(framed(&request_json(6)));
        let mut output = Vec::new();
        run(ORIGIN, Cursor::new(input), &mut output, &socket).expect("host run");
        resident.join().expect("resident");

        let mut cursor = Cursor::new(output);
        for expected in [5u64, 6u64] {
            let frame = read_frame(&mut cursor, MAX_OUTBOUND_FRAME)
                .expect("read output")
                .expect("output frame");
            let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
            assert!(response.ok);
            assert_eq!(response.id, expected);
        }
    }

    #[test]
    fn origin_argument_must_be_one_exact_extension_origin() {
        assert!(browser_protocol::validate_host_arguments(&[ORIGIN.to_string()]).is_ok());
        assert!(browser_protocol::validate_host_arguments(&[]).is_err());
        assert!(browser_protocol::validate_host_arguments(&[
            ORIGIN.to_string(),
            ORIGIN.to_string()
        ])
        .is_err());
        assert!(browser_protocol::validate_host_arguments(&[
            "chrome-extension://short/".to_string()
        ])
        .is_err());
    }

    #[test]
    fn forwards_one_framed_request_and_checks_the_reply_id() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let resident = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let frame = read_frame(&mut stream, MAX_INBOUND_FRAME)
                .expect("read")
                .expect("frame");
            let envelope: RequestEnvelope = serde_json::from_slice(&frame).expect("envelope");
            assert_eq!(envelope.origin.as_deref(), Some(ORIGIN));
            let response =
                ResponseEnvelope::success(envelope.id, browser_protocol::ResponsePayload::Pong);
            let bytes = response.to_frame_bytes().expect("response");
            write_frame(&mut stream, &bytes[4..], MAX_OUTBOUND_FRAME).expect("write");
        });

        let input = framed(&request_json(5));
        let mut output = Vec::new();
        run(ORIGIN, Cursor::new(input), &mut output, &socket).expect("host run");
        resident.join().expect("resident");

        let frame = read_frame(&mut Cursor::new(output), MAX_OUTBOUND_FRAME)
            .expect("read output")
            .expect("output frame");
        let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
        assert!(response.ok);
        assert_eq!(response.id, 5);
    }

    #[test]
    fn missing_host_reports_unavailable_without_writing_anything() {
        let dir = TempDir::new();
        let socket = dir.path().join("missing.sock");
        let mut output = Vec::new();
        run(
            ORIGIN,
            Cursor::new(framed(&request_json(6))),
            &mut output,
            &socket,
        )
        .expect("host run");

        let frame = read_frame(&mut Cursor::new(output), MAX_OUTBOUND_FRAME)
            .expect("read output")
            .expect("output frame");
        let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
        assert!(!response.ok);
        assert_eq!(response.id, 6);
        assert_eq!(response.error.unwrap().code, ErrorCode::Unavailable);
    }

    #[test]
    fn oversized_input_is_refused_before_the_body_is_read() {
        let dir = TempDir::new();
        let socket = dir.path().join("missing.sock");
        let mut header = Vec::new();
        header.extend_from_slice(&((MAX_INBOUND_FRAME as u32) + 1).to_le_bytes());
        let mut output = Vec::new();
        let error =
            run(ORIGIN, Cursor::new(header), &mut output, &socket).expect_err("oversized input");
        assert!(matches!(error, HostError::Frame(FrameError::TooLarge)));

        let frame = read_frame(&mut Cursor::new(output), MAX_OUTBOUND_FRAME)
            .expect("read output")
            .expect("output frame");
        let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn malformed_requests_get_typed_errors_and_do_not_forward() {
        let dir = TempDir::new();
        let socket = dir.path().join("missing.sock");
        let invalid = serde_json::to_vec(&serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 9,
            "request": {"type": "command", "command": "sh"}
        }))
        .unwrap();
        let mut output = Vec::new();
        run(ORIGIN, Cursor::new(framed(&invalid)), &mut output, &socket).expect("host run");

        let frame = read_frame(&mut Cursor::new(output), MAX_OUTBOUND_FRAME)
            .expect("read output")
            .expect("output frame");
        let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
        assert!(!response.ok);
        assert_eq!(response.id, 9);
        assert_eq!(response.error.unwrap().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn a_mismatched_resident_reply_is_never_forwarded() {
        let dir = TempDir::new();
        let socket = dir.path().join("bridge.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let resident = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_frame(&mut stream, MAX_INBOUND_FRAME).expect("read");
            let response = ResponseEnvelope::success(999, browser_protocol::ResponsePayload::Pong);
            let bytes = response.to_frame_bytes().expect("response");
            write_frame(&mut stream, &bytes[4..], MAX_OUTBOUND_FRAME).expect("write");
        });

        let mut output = Vec::new();
        run(
            ORIGIN,
            Cursor::new(framed(&request_json(5))),
            &mut output,
            &socket,
        )
        .expect("host run");
        resident.join().expect("resident");

        let frame = read_frame(&mut Cursor::new(output), MAX_OUTBOUND_FRAME)
            .expect("read output")
            .expect("output frame");
        let response: ResponseEnvelope = serde_json::from_slice(&frame).expect("response json");
        assert!(!response.ok);
        assert_eq!(response.id, 5);
        assert_eq!(response.error.unwrap().code, ErrorCode::Internal);
    }
}
