//! Versioned, bounded protocol shared by the extension host and the resident.
//!
//! This module is deliberately standalone: the native host binary includes it
//! with `#[path]` so both sides parse and bound exactly the same messages.
//! Frames use the Chromium Native Messaging format: a 32-bit little-endian
//! length followed by UTF-8 JSON. Lengths are validated before allocation.
//!
//! The resident and the host binary each include this module, so each target
//! intentionally uses only a subset of the shared contract.
#![allow(dead_code)]

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The only protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 3;
/// Largest request frame accepted from the extension, including the envelope.
pub const MAX_INBOUND_FRAME: usize = 3 * 1024 * 1024;
/// Largest response frame written to the extension, below Chromium's 1 MiB cap.
pub const MAX_OUTBOUND_FRAME: usize = 768 * 1024;
/// Most live tabs one versioned snapshot message may carry.
pub const MAX_TABS_PER_MESSAGE: usize = 250;
/// Most optional live favicons one versioned batch message may carry.
pub const MAX_LIVE_FAVICONS_PER_MESSAGE: usize = 16;
/// Largest encoded live favicon raster accepted before base64.
pub const MAX_LIVE_FAVICON_BYTES: usize = 4 * 1024;
/// Upper bound for one base64-encoded live favicon.
pub const MAX_LIVE_FAVICON_BASE64_BYTES: usize = MAX_LIVE_FAVICON_BYTES.div_ceil(3) * 4;
/// Largest live favicon dimension accepted by the resident decoder.
pub const MAX_LIVE_FAVICON_DIMENSION: u32 = 64;
/// Character limit for one live tab title.
pub const MAX_TAB_TITLE_CHARS: usize = 1024;
/// Saved-link name limit shared with the catalog.
pub const MAX_LINK_NAME_CHARS: usize = 200;
/// URL byte limit shared with the catalog.
pub const MAX_URL_BYTES: usize = 4096;
/// Explicit icon byte limit before local normalization.
pub const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for the base64 text that carries icon bytes.
pub const MAX_ICON_BASE64_BYTES: usize = MAX_ICON_BYTES.div_ceil(3) * 4;
/// Default page size when listing saved links.
pub const DEFAULT_LIST_LIMIT: u16 = 50;
/// Largest page size accepted by the resident.
pub const MAX_LIST_LIMIT: u16 = 100;
/// Socket file name inside the private per-user directory.
pub const SOCKET_FILE_NAME: &str = "bridge.sock";

/// Why one native frame could not be read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    Empty,
    TooLarge,
    Truncated,
    Io,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("The message frame is empty"),
            Self::TooLarge => f.write_str("The message frame exceeds the allowed size"),
            Self::Truncated => f.write_str("The message frame ended early"),
            Self::Io => f.write_str("The message frame could not be read"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Why a JSON message was refused before any catalog work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    UnsupportedVersion(u32),
    InvalidMessage(String),
    Frame(FrameError),
    ResponseTooLarge,
    PathUnavailable,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => {
                write!(f, "Unsupported browser protocol version {version}")
            }
            Self::InvalidMessage(reason) => write!(f, "Invalid browser request: {reason}"),
            Self::Frame(error) => write!(f, "{error}"),
            Self::ResponseTooLarge => f.write_str("The browser response is too large"),
            Self::PathUnavailable => f.write_str("The private browser socket path is unavailable"),
        }
    }
}

impl std::error::Error for ProtocolError {}

impl From<FrameError> for ProtocolError {
    fn from(error: FrameError) -> Self {
        Self::Frame(error)
    }
}

/// One icon explicitly supplied by the extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum IconInput {
    /// Selected bytes, base64-encoded by the extension.
    Bytes { data: String },
    /// A direct public image URL, fetched only by the resident importer.
    Url { url: String },
}

/// One live normal-profile tab published by the extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabView {
    pub tab_id: i64,
    pub window_id: i64,
    pub title: String,
    pub url: String,
}

/// One optional favicon captured from the browser's local cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaviconView {
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub data: String,
}

/// What the user asked one live tab to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabActionKind {
    Switch,
    NewTab,
}

/// What the extension could confirm after revalidating a tab target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabActionOutcome {
    Switched,
    Opened,
    Stale,
    Failed,
}

/// What the extension could confirm after an explicit saved-URL opening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedUrlOutcome {
    Opened,
    Failed,
}

/// Requests the extension may send. There are no commands, paths, or profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserRequest {
    Ping,
    Status {
        url: String,
    },
    List {
        #[serde(default)]
        offset: u32,
        #[serde(default = "default_list_limit")]
        limit: u16,
    },
    Save {
        name: String,
        url: String,
        #[serde(default)]
        icon: Option<IconInput>,
    },
    Update {
        original_url: String,
        name: String,
        url: String,
        #[serde(default)]
        icon: Option<IconInput>,
    },
    Delete {
        url: String,
    },
    TabsSnapshot {
        generation: u64,
        sequence: u32,
        total: u32,
        #[serde(rename = "final")]
        final_page: bool,
        tabs: Vec<TabView>,
    },
    TabsClear {
        generation: u64,
        revoked: bool,
    },
    TabsPoll {
        generation: u64,
    },
    TabsFavicons {
        generation: u64,
        revision: u64,
        favicons: Vec<FaviconView>,
    },
    TabActionReport {
        generation: u64,
        action_id: u64,
        outcome: TabActionOutcome,
    },
    /// Command-only poll that works without the optional tab metadata access.
    SavedUrlPoll {},
    /// One explicit saved-URL opening outcome.
    SavedUrlReport {
        action_id: u64,
        outcome: SavedUrlOutcome,
    },
}

fn default_list_limit() -> u16 {
    DEFAULT_LIST_LIMIT
}

impl BrowserRequest {
    /// Bounds every variable field before it reaches a catalog mutation.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Ping => Ok(()),
            Self::Status { url } | Self::Delete { url } => validate_url(url),
            Self::List { limit, .. } => {
                if !(1..=MAX_LIST_LIMIT).contains(limit) {
                    return Err(ProtocolError::InvalidMessage(
                        "The saved-link page is out of range".to_string(),
                    ));
                }
                Ok(())
            }
            Self::Save { name, url, icon } => {
                validate_name(name)?;
                validate_url(url)?;
                validate_icon(icon)
            }
            Self::Update {
                original_url,
                name,
                url,
                icon,
            } => {
                validate_url(original_url)?;
                validate_name(name)?;
                validate_url(url)?;
                validate_icon(icon)
            }
            Self::TabsSnapshot {
                generation,
                sequence,
                total,
                final_page: _,
                tabs,
            } => {
                validate_generation(*generation)?;
                if tabs.len() > MAX_TABS_PER_MESSAGE || *sequence > *total {
                    return Err(ProtocolError::InvalidMessage(
                        "The live-tab snapshot is out of range".to_string(),
                    ));
                }
                for tab in tabs {
                    validate_tab(tab)?;
                }
                Ok(())
            }
            Self::TabsClear { generation, .. } => validate_generation(*generation),
            Self::TabsPoll { generation } => validate_generation(*generation),
            Self::TabsFavicons {
                generation,
                revision,
                favicons,
            } => {
                validate_generation(*generation)?;
                validate_generation(*revision)?;
                if favicons.len() > MAX_LIVE_FAVICONS_PER_MESSAGE {
                    return Err(ProtocolError::InvalidMessage(
                        "The live-favicon batch is too large".to_string(),
                    ));
                }
                for favicon in favicons {
                    validate_favicon(favicon)?;
                }
                Ok(())
            }
            Self::TabActionReport {
                generation,
                action_id,
                ..
            } => {
                validate_generation(*generation)?;
                if *action_id == 0 {
                    return Err(ProtocolError::InvalidMessage(
                        "The live-tab action id is missing".to_string(),
                    ));
                }
                Ok(())
            }
            Self::SavedUrlPoll {} => Ok(()),
            Self::SavedUrlReport { action_id, .. } => {
                if *action_id == 0 {
                    return Err(ProtocolError::InvalidMessage(
                        "The saved-link action id is missing".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }
}

fn validate_generation(generation: u64) -> Result<(), ProtocolError> {
    if generation == 0 {
        return Err(ProtocolError::InvalidMessage(
            "The live-tab generation is missing".to_string(),
        ));
    }
    Ok(())
}

fn validate_tab(tab: &TabView) -> Result<(), ProtocolError> {
    if tab.tab_id <= 0 || tab.window_id <= 0 {
        return Err(ProtocolError::InvalidMessage(
            "The live-tab identity is invalid".to_string(),
        ));
    }
    if tab.title.chars().count() > MAX_TAB_TITLE_CHARS {
        return Err(ProtocolError::InvalidMessage(
            "The live-tab title is too long".to_string(),
        ));
    }
    if tab.url.len() > MAX_URL_BYTES || !looks_like_http_url(&tab.url) {
        return Err(ProtocolError::InvalidMessage(
            "The live-tab address is not supported".to_string(),
        ));
    }
    Ok(())
}

/// One optional live favicon for the exact tab identity it was captured for.
fn validate_favicon(favicon: &FaviconView) -> Result<(), ProtocolError> {
    if favicon.tab_id <= 0 || favicon.window_id <= 0 {
        return Err(ProtocolError::InvalidMessage(
            "The live favicon identity is invalid".to_string(),
        ));
    }
    if favicon.url.len() > MAX_URL_BYTES || !looks_like_http_url(&favicon.url) {
        return Err(ProtocolError::InvalidMessage(
            "The live favicon address is not supported".to_string(),
        ));
    }
    if favicon.data.is_empty() || favicon.data.len() > MAX_LIVE_FAVICON_BASE64_BYTES {
        return Err(ProtocolError::InvalidMessage(
            "The live favicon data is too large".to_string(),
        ));
    }
    decode_base64(&favicon.data, MAX_LIVE_FAVICON_BYTES)?;
    Ok(())
}

fn looks_like_http_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.is_some_and(|rest| !rest.is_empty())
}

fn validate_name(name: &str) -> Result<(), ProtocolError> {
    if name.chars().count() > MAX_LINK_NAME_CHARS {
        return Err(ProtocolError::InvalidMessage(
            "The saved link name is too long".to_string(),
        ));
    }
    Ok(())
}

fn validate_url(url: &str) -> Result<(), ProtocolError> {
    if url.len() > MAX_URL_BYTES {
        return Err(ProtocolError::InvalidMessage(
            "The web address is too long".to_string(),
        ));
    }
    Ok(())
}

fn validate_icon(icon: &Option<IconInput>) -> Result<(), ProtocolError> {
    match icon {
        None => Ok(()),
        Some(IconInput::Bytes { data }) => {
            if data.len() > MAX_ICON_BASE64_BYTES {
                return Err(ProtocolError::InvalidMessage(
                    "The icon data is too large".to_string(),
                ));
            }
            Ok(())
        }
        Some(IconInput::Url { url }) => {
            if url.len() > MAX_URL_BYTES {
                return Err(ProtocolError::InvalidMessage(
                    "The icon URL is too long".to_string(),
                ));
            }
            Ok(())
        }
    }
}

/// One versioned request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestEnvelope {
    pub protocol: u32,
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub request: BrowserRequest,
}

impl RequestEnvelope {
    /// Parses and bounds one request. The frame is already size-limited.
    pub fn parse(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let envelope: Self = serde_json::from_slice(bytes)
            .map_err(|_| ProtocolError::InvalidMessage("Malformed browser request".to_string()))?;
        if envelope.protocol != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(envelope.protocol));
        }
        if envelope.id == 0 {
            return Err(ProtocolError::InvalidMessage(
                "The request id is missing".to_string(),
            ));
        }
        if let Some(origin) = envelope.origin.as_deref() {
            parse_extension_origin(origin)?;
        }
        envelope.request.validate()?;
        Ok(envelope)
    }

    /// Canonical serialization used by the host before forwarding.
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        serde_json::to_vec(self)
            .map_err(|_| ProtocolError::InvalidMessage("Request serialization failed".to_string()))
    }
}

/// One saved-link view shared by status, list, and mutation replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkView {
    pub name: String,
    pub url: String,
    pub has_icon: bool,
}

/// Successful reply payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResponsePayload {
    Pong,
    Status {
        saved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<LinkView>,
    },
    Links {
        links: Vec<LinkView>,
        total: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u32>,
    },
    Saved {
        created: bool,
        link: LinkView,
    },
    Updated {
        link: LinkView,
    },
    Deleted {
        url: String,
    },
    TabsAccepted {
        generation: u64,
        total: u32,
        revision: u64,
    },
    FaviconsAccepted {
        accepted: u32,
    },
    TabsCleared {
        generation: u64,
        revoked: bool,
    },
    TabAction {
        action_id: u64,
        action: TabActionKind,
        tab_id: i64,
        window_id: i64,
        url: String,
    },
    TabsIdle {
        active: bool,
        generation: u64,
    },
    TabActionAcknowledged {
        action_id: u64,
        outcome: TabActionOutcome,
    },
    /// No command is waiting; the worker remains ready.
    SavedUrlIdle,
    /// One command-only opening of an exact saved URL.
    SavedUrlAction {
        action_id: u64,
        url: String,
    },
    /// The exact saved-URL opening was acknowledged once.
    SavedUrlAcknowledged {
        action_id: u64,
        outcome: SavedUrlOutcome,
    },
    Error {
        message: String,
    },
}

/// Stable machine-readable failure codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    NotFound,
    Duplicate,
    Busy,
    WriteFailed,
    IconInvalid,
    IconFetchFailed,
    Unavailable,
    Internal,
}

/// One failure body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

/// One versioned reply envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseEnvelope {
    pub protocol: u32,
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ResponsePayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl ResponseEnvelope {
    pub fn success(id: u64, result: ResponsePayload) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn failure(id: u64, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            protocol: PROTOCOL_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(ErrorBody {
                code,
                message: message.into(),
            }),
        }
    }

    /// Serializes a response frame, refusing to exceed the outbound ceiling.
    pub fn to_frame_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|_| ProtocolError::InvalidMessage("Response serialization failed".into()))?;
        if bytes.len() > MAX_OUTBOUND_FRAME {
            return Err(ProtocolError::ResponseTooLarge);
        }
        let mut framed = Vec::with_capacity(bytes.len() + 4);
        write_frame(&mut framed, &bytes, MAX_OUTBOUND_FRAME)?;
        Ok(framed)
    }
}

/// Reads one length-prefixed frame, checking the declared length first.
pub fn read_frame<R: Read>(reader: &mut R, max: usize) -> Result<Option<Vec<u8>>, FrameError> {
    let mut header = [0u8; 4];
    let mut filled = 0;
    while filled < header.len() {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(FrameError::Io),
        }
    }

    let length = u32::from_le_bytes(header) as usize;
    if length == 0 {
        return Err(FrameError::Empty);
    }
    if length > max {
        return Err(FrameError::TooLarge);
    }
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .map_err(|_| FrameError::Truncated)?;
    Ok(Some(body))
}

/// Writes one length-prefixed frame.
pub fn write_frame<W: Write>(writer: &mut W, bytes: &[u8], max: usize) -> Result<(), FrameError> {
    if bytes.is_empty() {
        return Err(FrameError::Empty);
    }
    if bytes.len() > max || bytes.len() > u32::MAX as usize {
        return Err(FrameError::TooLarge);
    }
    writer
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .map_err(|_| FrameError::Io)?;
    writer.write_all(bytes).map_err(|_| FrameError::Io)?;
    writer.flush().map_err(|_| FrameError::Io)
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes bytes as standard padded base64.
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64_ALPHABET[(first >> 2) as usize] as char);
        out.push(BASE64_ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict bounded base64 decode; refuses before allocating past `max_bytes`.
pub fn decode_base64(input: &str, max_bytes: usize) -> Result<Vec<u8>, ProtocolError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let max_encoded = max_bytes.div_ceil(3) * 4;
    if bytes.len() > max_encoded {
        return Err(ProtocolError::InvalidMessage(
            "The icon data is too large".to_string(),
        ));
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(ProtocolError::InvalidMessage(
            "The icon data is not valid base64".to_string(),
        ));
    }

    let padding = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    let decoded_len = (bytes.len() / 4) * 3 - padding;
    if decoded_len > max_bytes {
        return Err(ProtocolError::InvalidMessage(
            "The icon data is too large".to_string(),
        ));
    }

    let mut out = Vec::with_capacity(decoded_len);
    let chunks = bytes.len() / 4;
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == chunks;
        let a = base64_value(chunk[0]).ok_or_else(invalid_base64)?;
        let b = base64_value(chunk[1]).ok_or_else(invalid_base64)?;
        let c = chunk[2];
        let d = chunk[3];
        let c_value = if c == b'=' {
            if !last || padding < 2 {
                return Err(invalid_base64());
            }
            0
        } else {
            base64_value(c).ok_or_else(invalid_base64)?
        };
        let d_value = if d == b'=' {
            if !last || padding < 1 {
                return Err(invalid_base64());
            }
            0
        } else {
            if last && padding > 0 {
                return Err(invalid_base64());
            }
            base64_value(d).ok_or_else(invalid_base64)?
        };
        out.push((a << 2) | (b >> 4));
        if c != b'=' {
            out.push(((b & 0x0f) << 4) | (c_value >> 2));
        }
        if d != b'=' {
            out.push(((c_value & 0x03) << 6) | d_value);
        }
    }
    if out.len() != decoded_len {
        return Err(invalid_base64());
    }
    Ok(out)
}

fn invalid_base64() -> ProtocolError {
    ProtocolError::InvalidMessage("The icon data is not valid base64".to_string())
}

/// Accepts one exact Chromium extension origin: `chrome-extension://<32 a-p>/`.
pub fn parse_extension_origin(argument: &str) -> Result<&str, ProtocolError> {
    let invalid = || ProtocolError::InvalidMessage("The browser origin is not allowed".to_string());
    let rest = argument
        .strip_prefix("chrome-extension://")
        .ok_or_else(invalid)?;
    let id = rest.strip_suffix('/').ok_or_else(invalid)?;
    if id.len() != 32 || !id.bytes().all(|byte| (b'a'..=b'p').contains(&byte)) {
        return Err(invalid());
    }
    Ok(argument)
}

/// The host is started with exactly one origin argument.
pub fn validate_host_arguments(arguments: &[String]) -> Result<String, ProtocolError> {
    if arguments.len() != 1 {
        return Err(ProtocolError::InvalidMessage(
            "The browser origin argument is missing or repeated".to_string(),
        ));
    }
    parse_extension_origin(&arguments[0]).map(str::to_string)
}

/// Resolves the private per-user socket path shared by the resident and host.
pub fn bridge_socket_path(
    runtime_dir: Option<&Path>,
    uid: Option<u32>,
) -> Result<PathBuf, ProtocolError> {
    if let Some(directory) = runtime_dir {
        if !directory.is_absolute() {
            return Err(ProtocolError::PathUnavailable);
        }
        return Ok(directory.join("turbo-launcher").join(SOCKET_FILE_NAME));
    }
    let uid = uid.ok_or(ProtocolError::PathUnavailable)?;
    Ok(std::env::temp_dir()
        .join(format!("turbo-launcher-{uid}"))
        .join(SOCKET_FILE_NAME))
}

/// Production socket path from the session environment.
pub fn default_socket_path() -> Result<PathBuf, ProtocolError> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if runtime.is_some() {
        return bridge_socket_path(runtime.as_deref(), None);
    }
    bridge_socket_path(None, current_uid())
}

fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::Path;

    fn envelope(request: BrowserRequest) -> String {
        serde_json::to_string(&serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 7,
            "request": request,
        }))
        .expect("serialize envelope")
    }

    #[test]
    fn frames_are_length_prefixed_and_refuse_oversized_lengths_before_allocating() {
        let mut framed = Vec::new();
        write_frame(&mut framed, b"hello", MAX_INBOUND_FRAME).expect("write frame");
        assert_eq!(&framed[..4], &5u32.to_le_bytes());
        let mut cursor = Cursor::new(framed);
        assert_eq!(
            read_frame(&mut cursor, MAX_INBOUND_FRAME).expect("read frame"),
            Some(b"hello".to_vec()),
        );
        assert_eq!(
            read_frame(&mut cursor, MAX_INBOUND_FRAME).expect("clean eof"),
            None,
        );

        let oversized = (MAX_INBOUND_FRAME as u32 + 1).to_le_bytes();
        let error = read_frame(&mut Cursor::new(oversized), MAX_INBOUND_FRAME)
            .expect_err("oversized frame");
        assert_eq!(error, FrameError::TooLarge);
        assert_eq!(
            read_frame(&mut Cursor::new(0u32.to_le_bytes()), MAX_INBOUND_FRAME)
                .expect_err("empty frame"),
            FrameError::Empty,
        );

        let mut short = Vec::new();
        short.extend_from_slice(&10u32.to_le_bytes());
        short.extend_from_slice(b"short");
        assert_eq!(
            read_frame(&mut Cursor::new(short), MAX_INBOUND_FRAME).expect_err("truncated frame"),
            FrameError::Truncated,
        );
    }

    #[test]
    fn envelopes_are_strict_versioned_and_typed() {
        let valid = RequestEnvelope::parse(
            envelope(BrowserRequest::Status {
                url: "https://example.com/a".to_string(),
            })
            .as_bytes(),
        )
        .expect("valid status");
        assert_eq!(valid.id, 7);
        assert_eq!(valid.protocol, PROTOCOL_VERSION);

        let unknown_type = br#"{"protocol":3,"id":1,"request":{"type":"command","command":"sh"}}"#;
        assert!(RequestEnvelope::parse(unknown_type).is_err());

        let unknown_field =
            br#"{"protocol":3,"id":1,"request":{"type":"status","url":"https://a.test","path":"/etc/passwd"}}"#;
        assert!(RequestEnvelope::parse(unknown_field).is_err());

        let future_version = br#"{"protocol":4,"id":1,"request":{"type":"ping"}}"#;
        assert_eq!(
            RequestEnvelope::parse(future_version).expect_err("future version"),
            ProtocolError::UnsupportedVersion(4),
        );

        let zero_id = br#"{"protocol":3,"id":0,"request":{"type":"ping"}}"#;
        assert!(RequestEnvelope::parse(zero_id).is_err());

        let bad_origin =
            br#"{"protocol":3,"id":1,"origin":"https://evil.test/","request":{"type":"ping"}}"#;
        assert!(RequestEnvelope::parse(bad_origin).is_err());

        let good_origin = br#"{"protocol":3,"id":1,"origin":"chrome-extension://abcdefghijklmnopabcdefghijklmnop/","request":{"type":"ping"}}"#;
        assert!(RequestEnvelope::parse(good_origin).is_ok());
    }

    #[test]
    fn list_offsets_accept_the_checked_wire_range_beyond_the_former_ceiling() {
        for offset in [0u32, 100_001, u32::MAX] {
            let request = serde_json::json!({
                "protocol": PROTOCOL_VERSION,
                "id": 1,
                "request": {"type": "list", "offset": offset, "limit": 50},
            });
            let parsed = RequestEnvelope::parse(request.to_string().as_bytes())
                .unwrap_or_else(|error| panic!("offset {offset}: {error}"));
            assert_eq!(parsed.request, BrowserRequest::List { offset, limit: 50 });
        }

        for offset in [4_294_967_296u64, u64::MAX] {
            let request = serde_json::json!({
                "protocol": PROTOCOL_VERSION,
                "id": 1,
                "request": {"type": "list", "offset": offset, "limit": 50},
            });
            assert!(
                RequestEnvelope::parse(request.to_string().as_bytes()).is_err(),
                "offset {offset} must be unrepresentable",
            );
        }
        let negative = br#"{"protocol":3,"id":1,"request":{"type":"list","offset":-1,"limit":50}}"#;
        assert!(RequestEnvelope::parse(negative).is_err());
    }

    #[test]
    fn request_strings_are_bounded_before_translation() {
        let long_name = "a".repeat(MAX_LINK_NAME_CHARS + 1);
        let save = serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 1,
            "request": {"type": "save", "name": long_name, "url": "https://a.test/"},
        });
        assert!(RequestEnvelope::parse(save.to_string().as_bytes()).is_err());

        let long_url = format!("https://a.test/{}", "x".repeat(MAX_URL_BYTES));
        let save = serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 1,
            "request": {"type": "save", "name": "A", "url": long_url},
        });
        assert!(RequestEnvelope::parse(save.to_string().as_bytes()).is_err());

        let oversized_icon = "A".repeat(MAX_ICON_BASE64_BYTES + 1);
        let save = serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 1,
            "request": {"type": "save", "name": "A", "url": "https://a.test/",
                        "icon": {"kind": "bytes", "data": oversized_icon}},
        });
        assert!(RequestEnvelope::parse(save.to_string().as_bytes()).is_err());

        let bad_limit =
            br#"{"protocol":3,"id":1,"request":{"type":"list","offset":0,"limit":101}}"#;
        assert!(RequestEnvelope::parse(bad_limit).is_err());
    }

    #[test]
    fn base64_round_trips_and_refuses_invalid_or_unbounded_input() {
        for bytes in [
            Vec::new(),
            vec![0u8],
            vec![0u8, 1, 2],
            vec![255u8, 254, 253, 252],
        ] {
            let encoded = encode_base64(&bytes);
            assert_eq!(decode_base64(&encoded, MAX_ICON_BYTES).unwrap(), bytes);
        }
        assert_eq!(decode_base64("", MAX_ICON_BYTES).unwrap(), Vec::<u8>::new());
        for bad in ["!!!!", "a", "abc", "ab=c", "a=bc", "YWJj$A=="] {
            assert!(decode_base64(bad, MAX_ICON_BYTES).is_err(), "{bad}");
        }
        let too_big = "A".repeat(MAX_ICON_BASE64_BYTES + 4);
        assert!(decode_base64(&too_big, MAX_ICON_BYTES).is_err());
        assert!(decode_base64("YQ==", 0).is_err());
    }

    #[test]
    fn origin_accepts_exactly_one_chromium_extension_origin() {
        let origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
        assert_eq!(parse_extension_origin(origin).unwrap(), origin);
        for bad in [
            "",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop",
            "chrome-extension://ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP/",
            "chrome-extension://short/",
            "https://example.com/",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/extra",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/ ",
        ] {
            assert!(parse_extension_origin(bad).is_err(), "{bad}");
        }
        assert_eq!(
            validate_host_arguments(&[origin.to_string()]).unwrap(),
            origin,
        );
        assert!(validate_host_arguments(&[]).is_err());
        assert!(validate_host_arguments(&[origin.to_string(), origin.to_string()]).is_err());
    }

    #[test]
    fn socket_paths_stay_private_and_match_the_host() {
        assert_eq!(
            bridge_socket_path(Some(Path::new("/run/user/1000")), Some(1000)).unwrap(),
            Path::new("/run/user/1000/turbo-launcher/bridge.sock"),
        );
        assert_eq!(
            bridge_socket_path(None, Some(1000)).unwrap(),
            std::env::temp_dir()
                .join("turbo-launcher-1000")
                .join("bridge.sock"),
        );
        assert!(bridge_socket_path(Some(Path::new("relative")), Some(1000)).is_err());
        assert!(bridge_socket_path(None, None).is_err());
    }

    #[test]
    fn favicon_batches_are_versioned_bounded_and_typed() {
        assert_eq!(PROTOCOL_VERSION, 3);
        let data = encode_base64(&[1, 2, 3]);
        let valid = format!(
            r#"{{"protocol":3,"id":1,"request":{{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[{{"tab_id":11,"window_id":2,"url":"https://example.com/a","data":"{data}"}}]}}}}"#
        );
        let parsed = RequestEnvelope::parse(valid.as_bytes()).expect("current favicon batch");
        assert_eq!(
            parsed.request,
            BrowserRequest::TabsFavicons {
                generation: 9,
                revision: 4,
                favicons: vec![FaviconView {
                    tab_id: 11,
                    window_id: 2,
                    url: "https://example.com/a".to_string(),
                    data: data.clone(),
                }],
            },
        );

        let accepted = ResponseEnvelope::success(
            2,
            ResponsePayload::TabsAccepted {
                generation: 9,
                total: 2,
                revision: 1,
            },
        );
        let json = serde_json::to_value(accepted).expect("serialize accepted");
        assert_eq!(json["result"]["revision"], 1);

        let favicons_accepted =
            ResponseEnvelope::success(3, ResponsePayload::FaviconsAccepted { accepted: 1 });
        let json = serde_json::to_value(favicons_accepted).expect("serialize favicon ack");
        assert_eq!(json["result"]["kind"], "favicons_accepted");
        assert_eq!(json["result"]["accepted"], 1);

        let overfull: Vec<String> = (0..MAX_LIVE_FAVICONS_PER_MESSAGE + 1)
            .map(|index| {
                format!(
                    r#"{{"tab_id":{},"window_id":2,"url":"https://example.com/{index}","data":"{data}"}}"#,
                    index + 1
                )
            })
            .collect();
        for (name, request) in [
            (
                "zero revision",
                r#"{"protocol":3,"id":1,"request":{"type":"tabs_favicons","generation":9,"revision":0,"favicons":[]}}"#.to_string(),
            ),
            (
                "zero generation",
                r#"{"protocol":3,"id":1,"request":{"type":"tabs_favicons","generation":0,"revision":4,"favicons":[]}}"#.to_string(),
            ),
            (
                "overfull batch",
                format!(
                    r#"{{"protocol":3,"id":1,"request":{{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[{}]}}}}"#,
                    overfull.join(",")
                ),
            ),
            (
                "invalid base64",
                r#"{"protocol":3,"id":1,"request":{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[{"tab_id":1,"window_id":2,"url":"https://a.test/","data":"!!!!"}]}}"#.to_string(),
            ),
            (
                "oversized data",
                format!(
                    r#"{{"protocol":3,"id":1,"request":{{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[{{"tab_id":1,"window_id":2,"url":"https://a.test/","data":"{}"}}]}}}}"#,
                    "A".repeat(MAX_LIVE_FAVICON_BASE64_BYTES + 4),
                ),
            ),
            (
                "unknown field",
                r#"{"protocol":3,"id":1,"request":{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[],"path":"/etc/passwd"}}"#.to_string(),
            ),
            (
                "former protocol",
                r#"{"protocol":2,"id":1,"request":{"type":"tabs_favicons","generation":9,"revision":4,"favicons":[]}}"#.to_string(),
            ),
        ] {
            assert!(
                RequestEnvelope::parse(request.as_bytes()).is_err(),
                "{name} must be refused",
            );
        }
    }

    fn tab(tab_id: i64, window_id: i64, title: &str, url: &str) -> TabView {
        TabView {
            tab_id,
            window_id,
            title: title.to_string(),
            url: url.to_string(),
        }
    }

    fn tab_snapshot(
        generation: u64,
        sequence: u32,
        total: u32,
        final_page: bool,
        tabs: Vec<TabView>,
    ) -> BrowserRequest {
        BrowserRequest::TabsSnapshot {
            generation,
            sequence,
            total,
            final_page,
            tabs,
        }
    }

    #[test]
    fn tab_snapshots_are_typed_bounded_and_chunkable() {
        let request = tab_snapshot(
            9,
            0,
            2,
            false,
            vec![
                tab(11, 2, "A", "https://example.com/a"),
                tab(12, 2, "B", "https://example.com/b"),
            ],
        );
        let parsed = RequestEnvelope::parse(&envelope(request.clone()).into_bytes())
            .expect("valid tab snapshot");
        assert_eq!(parsed.request, request);

        let empty = tab_snapshot(9, 0, 0, true, Vec::new());
        assert!(RequestEnvelope::parse(&envelope(empty).into_bytes()).is_ok());

        let full_page: Vec<TabView> = (0..MAX_TABS_PER_MESSAGE)
            .map(|index| {
                tab(
                    index as i64 + 1,
                    1,
                    "Tab",
                    &format!("https://example.com/{index}"),
                )
            })
            .collect();
        assert!(RequestEnvelope::parse(
            &envelope(tab_snapshot(9, 0, full_page.len() as u32, true, full_page)).into_bytes()
        )
        .is_ok());

        let overfull: Vec<TabView> = (0..MAX_TABS_PER_MESSAGE + 1)
            .map(|index| {
                tab(
                    index as i64 + 1,
                    1,
                    "Tab",
                    &format!("https://example.com/{index}"),
                )
            })
            .collect();
        assert!(RequestEnvelope::parse(
            &envelope(tab_snapshot(9, 0, overfull.len() as u32, true, overfull)).into_bytes()
        )
        .is_err());

        for (name, request) in [
            ("zero generation", tab_snapshot(0, 0, 0, true, Vec::new())),
            (
                "zero tab id",
                tab_snapshot(9, 0, 1, true, vec![tab(0, 2, "A", "https://a.test/")]),
            ),
            (
                "zero window id",
                tab_snapshot(9, 0, 1, true, vec![tab(1, 0, "A", "https://a.test/")]),
            ),
            (
                "overlong title",
                tab_snapshot(
                    9,
                    0,
                    1,
                    true,
                    vec![tab(
                        1,
                        2,
                        &"t".repeat(MAX_TAB_TITLE_CHARS + 1),
                        "https://a.test/",
                    )],
                ),
            ),
            (
                "sequence beyond total",
                tab_snapshot(9, 3, 2, true, Vec::new()),
            ),
        ] {
            assert!(
                RequestEnvelope::parse(&envelope(request).into_bytes()).is_err(),
                "{name} must be refused",
            );
        }

        let unknown =
            br#"{"protocol":3,"id":1,"request":{"type":"tabs_snapshot","generation":1,"sequence":0,"total":1,"final":true,"tabs":[{"tab_id":1,"window_id":2,"title":"A","url":"https://a.test/","script":"x"}]}}"#;
        assert!(RequestEnvelope::parse(unknown).is_err());
    }

    #[test]
    fn saved_url_commands_are_typed_bounded_and_versioned() {
        assert_eq!(PROTOCOL_VERSION, 3);
        let poll = RequestEnvelope::parse(&envelope(BrowserRequest::SavedUrlPoll {}).into_bytes())
            .expect("valid command-only poll");
        assert_eq!(poll.request, BrowserRequest::SavedUrlPoll {});

        for outcome in [SavedUrlOutcome::Opened, SavedUrlOutcome::Failed] {
            let report = BrowserRequest::SavedUrlReport {
                action_id: 4,
                outcome,
            };
            let parsed = RequestEnvelope::parse(&envelope(report.clone()).into_bytes())
                .expect("valid saved-url report");
            assert_eq!(parsed.request, report);
        }

        let zero_id = BrowserRequest::SavedUrlReport {
            action_id: 0,
            outcome: SavedUrlOutcome::Opened,
        };
        let value = serde_json::to_string(&serde_json::json!({
            "protocol": PROTOCOL_VERSION,
            "id": 7,
            "request": zero_id,
        }))
        .expect("serialize report");
        assert!(
            RequestEnvelope::parse(value.as_bytes()).is_err(),
            "a zero action id is refused",
        );

        let unknown_outcome = br#"{"protocol":3,"id":1,"request":{"type":"saved_url_report","action_id":4,"outcome":"switched"}}"#;
        assert!(RequestEnvelope::parse(unknown_outcome).is_err());
        let unknown_poll_field =
            br#"{"protocol":3,"id":1,"request":{"type":"saved_url_poll","url":"https://a.test"}}"#;
        assert!(RequestEnvelope::parse(unknown_poll_field).is_err());
        let old_protocol = br#"{"protocol":1,"id":1,"request":{"type":"saved_url_poll"}}"#;
        assert_eq!(
            RequestEnvelope::parse(old_protocol).expect_err("old protocol"),
            ProtocolError::UnsupportedVersion(1),
        );
    }

    #[test]
    fn tab_clear_poll_and_reports_validate_identity_and_generation() {
        for request in [
            BrowserRequest::TabsClear {
                generation: 3,
                revoked: true,
            },
            BrowserRequest::TabsPoll { generation: 3 },
            BrowserRequest::TabActionReport {
                generation: 3,
                action_id: 4,
                outcome: TabActionOutcome::Switched,
            },
        ] {
            let parsed = RequestEnvelope::parse(&envelope(request.clone()).into_bytes())
                .expect("valid tab lifecycle request");
            assert_eq!(parsed.request, request);
        }

        for request in [
            BrowserRequest::TabsClear {
                generation: 0,
                revoked: false,
            },
            BrowserRequest::TabsPoll { generation: 0 },
            BrowserRequest::TabActionReport {
                generation: 3,
                action_id: 0,
                outcome: TabActionOutcome::Stale,
            },
        ] {
            assert!(RequestEnvelope::parse(&envelope(request).into_bytes()).is_err());
        }
    }

    #[test]
    fn tab_responses_are_typed() {
        let action = ResponseEnvelope::success(
            4,
            ResponsePayload::TabAction {
                action_id: 8,
                action: TabActionKind::Switch,
                tab_id: 11,
                window_id: 2,
                url: "https://example.com/a".to_string(),
            },
        );
        let json = serde_json::to_value(action).expect("serialize tab action");
        assert_eq!(json["result"]["kind"], "tab_action");
        assert_eq!(json["result"]["action"], "switch");
        assert_eq!(json["result"]["tab_id"], 11);

        let idle = ResponseEnvelope::success(
            5,
            ResponsePayload::TabsIdle {
                active: false,
                generation: 9,
            },
        );
        let json = serde_json::to_value(idle).expect("serialize idle");
        assert_eq!(json["result"]["kind"], "tabs_idle");
        assert_eq!(json["result"]["active"], false);

        let acknowledged = ResponseEnvelope::success(
            6,
            ResponsePayload::TabActionAcknowledged {
                action_id: 8,
                outcome: TabActionOutcome::Opened,
            },
        );
        let json = serde_json::to_value(acknowledged).expect("serialize ack");
        assert_eq!(json["result"]["kind"], "tab_action_acknowledged");
        assert_eq!(json["result"]["outcome"], "opened");
    }

    #[test]
    fn saved_url_responses_are_typed() {
        let idle = ResponseEnvelope::success(4, ResponsePayload::SavedUrlIdle);
        let json = serde_json::to_value(idle).expect("serialize idle");
        assert_eq!(json["result"]["kind"], "saved_url_idle");

        let action = ResponseEnvelope::success(
            5,
            ResponsePayload::SavedUrlAction {
                action_id: 8,
                url: "https://example.com/a".to_string(),
            },
        );
        let json = serde_json::to_value(action).expect("serialize saved-url action");
        assert_eq!(json["result"]["kind"], "saved_url_action");
        assert_eq!(json["result"]["action_id"], 8);
        assert_eq!(json["result"]["url"], "https://example.com/a");

        let acknowledged = ResponseEnvelope::success(
            6,
            ResponsePayload::SavedUrlAcknowledged {
                action_id: 8,
                outcome: SavedUrlOutcome::Opened,
            },
        );
        let json = serde_json::to_value(acknowledged).expect("serialize saved-url ack");
        assert_eq!(json["result"]["kind"], "saved_url_acknowledged");
        assert_eq!(json["result"]["outcome"], "opened");
    }

    #[test]
    fn responses_are_typed_and_bounded() {
        let response = ResponseEnvelope::success(
            4,
            ResponsePayload::Saved {
                created: true,
                link: LinkView {
                    name: "A".to_string(),
                    url: "https://a.test/".to_string(),
                    has_icon: false,
                },
            },
        );
        let bytes = response.to_frame_bytes().expect("small response");
        assert!(bytes.len() <= MAX_OUTBOUND_FRAME + 4);

        let huge = ResponseEnvelope::success(
            4,
            ResponsePayload::Error {
                message: "x".repeat(MAX_OUTBOUND_FRAME + 1),
            },
        );
        assert_eq!(
            huge.to_frame_bytes().expect_err("oversized response"),
            ProtocolError::ResponseTooLarge,
        );

        let failure = ResponseEnvelope::failure(9, ErrorCode::WriteFailed, "disk full");
        let json = serde_json::to_value(&failure).expect("serialize failure");
        assert_eq!(json["ok"], false);
        assert_eq!(json["error"]["code"], "write_failed");
        assert_eq!(json["error"]["message"], "disk full");
    }
}
