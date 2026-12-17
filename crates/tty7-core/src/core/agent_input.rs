//! Bounded, private, on-disk input channel for virtual agent sessions.
//!
//! A host that reports the `input_channel` capability owns a small per-session
//! queue under the daemon's config directory. The daemon only writes here when
//! a session summary advertises that capability and the connection negotiated
//! [`crate::daemon::control::feature::AGENT_SESSION_INPUT`]. The queue is never
//! part of the machine tree, a session summary, a log ring, or any remote or
//! mobile payload.
//!
//! A queue file is a JSON document written atomically with mode `0600` inside
//! a directory with mode `0700`. Its file name is the canonical UUID of the
//! session, so no caller-controlled string reaches a path component. The host
//! extension consumes items and records acceptance in a separate ack file;
//! acceptance only means the host accepted the text, never that the agent
//! finished acting on it.

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::core::agent_session::AgentSessionId;

/// Directory created under the daemon's config directory.
pub const AGENT_SESSION_INPUT_DIR: &str = "agent-session-input";
/// Protocol version a host reports through its `input_channel` capability.
pub const AGENT_SESSION_INPUT_PROTOCOL_VERSION: u32 = 1;
/// Version of the queue and ack JSON documents.
pub const AGENT_SESSION_INPUT_FILE_VERSION: u32 = 1;

/// Maximum queued messages per virtual session.
pub const MAX_AGENT_SESSION_INPUT_ITEMS: usize = 8;
/// Maximum UTF-8 bytes of one input message. Longer text is rejected, never
/// truncated, so the host receives exactly what the user submitted.
pub const MAX_AGENT_SESSION_INPUT_ITEM_BYTES: usize = 16 * 1024;
/// Maximum serialized bytes of one queue file.
pub const MAX_AGENT_SESSION_INPUT_QUEUE_BYTES: usize = 192 * 1024;
/// Maximum accepted message ids retained in one ack file.
pub const MAX_AGENT_SESSION_INPUT_ACK_ENTRIES: usize = 64;
/// Maximum serialized bytes of one ack file.
pub const MAX_AGENT_SESSION_INPUT_ACK_BYTES: usize = 64 * 1024;
/// How long a queued message stays deliverable before it expires.
pub const AGENT_SESSION_INPUT_TTL_MS: u64 = 300_000;
/// How often the Pi extension polls while the input channel is enabled.
pub const AGENT_SESSION_INPUT_POLL_MS: u64 = 250;

/// Environment variables a traced process passes to the host extension.
pub const AGENT_SESSION_INPUT_ENV: &str = "TTY7_AGENT_INPUT";
pub const AGENT_SESSION_ID_ENV: &str = "TTY7_AGENT_SESSION_ID";
pub const AGENT_SESSION_INPUT_QUEUE_DIR_ENV: &str = "TTY7_AGENT_INPUT_QUEUE_DIR";

/// Special hook event emitted by the extension to report capability readiness.
pub const AGENT_SESSION_INPUT_CAPABILITY_EVENT: &str = "input-capability";

/// Limits reported back with a capability acknowledgement and documented in
/// the UI/PR. They are constants rather than config so every daemon and host
/// agrees on them without another wire negotiation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputLimits {
    pub max_items: usize,
    pub max_item_bytes: usize,
    pub max_queue_bytes: usize,
    pub ttl_ms: u64,
}

impl Default for AgentSessionInputLimits {
    fn default() -> Self {
        Self {
            max_items: MAX_AGENT_SESSION_INPUT_ITEMS,
            max_item_bytes: MAX_AGENT_SESSION_INPUT_ITEM_BYTES,
            max_queue_bytes: MAX_AGENT_SESSION_INPUT_QUEUE_BYTES,
            ttl_ms: AGENT_SESSION_INPUT_TTL_MS,
        }
    }
}

/// Ack returned when a host reports `input_channel` readiness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputCapabilityAck {
    pub id: AgentSessionId,
    pub revision: u64,
    pub enabled: bool,
    pub protocol_version: u32,
    pub queue_dir: String,
    pub limits: AgentSessionInputLimits,
}

/// One queued message. `text` is raw user input: never trimmed, parsed as a
/// slash command, or echoed into a log or error.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputItem {
    pub message_id: String,
    pub text: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

impl fmt::Debug for AgentSessionInputItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentSessionInputItem")
            .field("message_id", &self.message_id)
            .field(
                "text",
                &format_args!("<redacted: {} bytes>", self.text.len()),
            )
            .field("created_at_ms", &self.created_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// On-disk queue document for one virtual session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputQueue {
    pub version: u32,
    pub session_id: AgentSessionId,
    pub channel_id: String,
    pub items: Vec<AgentSessionInputItem>,
}

impl AgentSessionInputQueue {
    pub fn new(session_id: AgentSessionId) -> Self {
        Self {
            version: AGENT_SESSION_INPUT_FILE_VERSION,
            session_id,
            channel_id: uuid::Uuid::new_v4().to_string(),
            items: Vec::new(),
        }
    }
}

/// One message id the host accepted. No completion timestamp or outcome is
/// recorded here: ack means "accepted by the host", not "the agent finished".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputAckEntry {
    pub message_id: String,
    pub acked_at_ms: u64,
}

/// On-disk ack document for one virtual session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputAckFile {
    pub version: u32,
    pub session_id: AgentSessionId,
    pub channel_id: String,
    pub acked: Vec<AgentSessionInputAckEntry>,
}

/// Wire reply to `AgentSessionInput`: the message is now queued on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputAck {
    pub id: AgentSessionId,
    pub message_id: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub queue_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionInputState {
    Queued,
    Accepted,
    Expired,
    Unknown,
}

/// Wire reply to `AgentSessionInputStatus`. `Accepted` only means the host
/// consumed the item; it says nothing about task completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionInputStatusReply {
    pub id: AgentSessionId,
    pub message_id: String,
    pub state: AgentSessionInputState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

/// Why an item could not be queued. The text itself never appears in the
/// error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSessionInputQueueError {
    EmptyText,
    TextTooLong { bytes: usize, limit: usize },
    QueueFull { limit: usize },
    QueueTooLarge { bytes: usize, limit: usize },
}

impl fmt::Display for AgentSessionInputQueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyText => f.write_str("input text must not be empty"),
            Self::TextTooLong { bytes, limit } => {
                write!(f, "input text is {bytes} bytes; the limit is {limit} bytes")
            }
            Self::QueueFull { limit } => {
                write!(f, "the input queue is full ({limit} messages)")
            }
            Self::QueueTooLarge { bytes, limit } => {
                write!(
                    f,
                    "the input queue would be {bytes} bytes; the limit is {limit} bytes"
                )
            }
        }
    }
}

impl std::error::Error for AgentSessionInputQueueError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentInputFileKind {
    Queue,
    Ack,
}

pub fn input_queue_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(AGENT_SESSION_INPUT_DIR)
}

pub fn queue_file_name(id: AgentSessionId) -> String {
    format!("{id}.json")
}

pub fn ack_file_name(id: AgentSessionId) -> String {
    format!("{id}.ack.json")
}

pub fn queue_path(dir: &Path, id: AgentSessionId) -> PathBuf {
    dir.join(queue_file_name(id))
}

pub fn ack_path(dir: &Path, id: AgentSessionId) -> PathBuf {
    dir.join(ack_file_name(id))
}

/// Classify a file name made by this module. Unknown names and non-canonical
/// UUIDs return `None`; callers can safely remove them without ever treating
/// them as a path to follow.
pub fn parse_input_file_name(name: &str) -> Option<(AgentInputFileKind, AgentSessionId)> {
    if let Some(base) = name.strip_suffix(".ack.json") {
        let id = parse_canonical_session_id(base)?;
        return Some((AgentInputFileKind::Ack, id));
    }
    if let Some(base) = name.strip_suffix(".json") {
        let id = parse_canonical_session_id(base)?;
        return Some((AgentInputFileKind::Queue, id));
    }
    None
}

fn parse_canonical_session_id(base: &str) -> Option<AgentSessionId> {
    let id: AgentSessionId = base.parse().ok()?;
    (id.to_string() == base).then_some(id)
}

pub fn is_temp_input_file(name: &str) -> bool {
    name.starts_with(".tty7-input-")
}

pub fn is_valid_message_id(value: &str) -> bool {
    let Ok(id) = uuid::Uuid::parse_str(value) else {
        return false;
    };
    id.to_string() == value
}

fn now_component() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "agent input queue directory must not be a symlink",
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "agent input queue path is not a directory",
                ));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            // `DirBuilder`'s mode is subject to umask; set it explicitly.
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "agent input queue directory must not be a symlink",
                ));
            }
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "agent input queue path is not a directory",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new().recursive(true).create(dir)?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Ensure the queue directory exists and has private permissions.
pub fn prepare_queue_dir(dir: &Path) -> io::Result<()> {
    ensure_private_dir(dir)
}

#[cfg(unix)]
fn check_private_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "agent input file must not be a symlink",
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent input path is not a regular file",
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "agent input file is not private (expected mode 0600)",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private_file(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "agent input file must not be a symlink",
        ));
    }
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent input path is not a regular file",
        ));
    }
    Ok(())
}

fn read_private_bytes(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    check_private_file(path)?;
    let meta = fs::metadata(path)?;
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent input file exceeds its size limit",
        ));
    }
    let mut file = fs::File::open(path)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::by_ref(&mut file)
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent input file exceeds its size limit",
        ));
    }
    Ok(bytes)
}

fn write_private_atomic(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    ensure_private_dir(dir)?;
    let tmp = dir.join(format!(
        ".tty7-input-tmp-{}-{}",
        std::process::id(),
        now_component()
    ));
    let mut open = OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    let write_result = (|| -> io::Result<()> {
        let mut file = open.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        let _ = file.sync_all();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn load_queue(dir: &Path, id: AgentSessionId) -> io::Result<Option<AgentSessionInputQueue>> {
    let path = queue_path(dir, id);
    let bytes = match read_private_bytes(&path, MAX_AGENT_SESSION_INPUT_QUEUE_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let queue: AgentSessionInputQueue = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid input queue: {e}"),
        )
    })?;
    validate_queue(&queue, id)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(queue))
}

fn validate_queue(queue: &AgentSessionInputQueue, id: AgentSessionId) -> io::Result<()> {
    if queue.version != AGENT_SESSION_INPUT_FILE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported input queue version",
        ));
    }
    if queue.session_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input queue belongs to another session",
        ));
    }
    if !is_valid_message_id(&queue.channel_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input queue has an invalid channel id",
        ));
    }
    if queue.items.len() > MAX_AGENT_SESSION_INPUT_ITEMS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input queue exceeds its item limit",
        ));
    }
    let mut seen = HashSet::new();
    for item in &queue.items {
        if !is_valid_message_id(&item.message_id) || !seen.insert(item.message_id.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "input queue has an invalid message id",
            ));
        }
        if item.text.is_empty() || item.text.len() > MAX_AGENT_SESSION_INPUT_ITEM_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "input queue item text is out of bounds",
            ));
        }
        if item.expires_at_ms <= item.created_at_ms {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "input queue item has an invalid lifetime",
            ));
        }
    }
    Ok(())
}

pub fn write_queue(dir: &Path, queue: &AgentSessionInputQueue) -> io::Result<()> {
    validate_queue(queue, queue.session_id)?;
    let bytes = serde_json::to_vec(queue)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > MAX_AGENT_SESSION_INPUT_QUEUE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input queue exceeds its size limit",
        ));
    }
    write_private_atomic(dir, &queue_path(dir, queue.session_id), &bytes)
}

pub fn load_ack(dir: &Path, id: AgentSessionId) -> io::Result<Option<AgentSessionInputAckFile>> {
    let path = ack_path(dir, id);
    let bytes = match read_private_bytes(&path, MAX_AGENT_SESSION_INPUT_ACK_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let ack: AgentSessionInputAckFile = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid input ack: {e}"),
        )
    })?;
    validate_ack(&ack, id)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(ack))
}

fn validate_ack(ack: &AgentSessionInputAckFile, id: AgentSessionId) -> io::Result<()> {
    if ack.version != AGENT_SESSION_INPUT_FILE_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported input ack version",
        ));
    }
    if ack.session_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input ack belongs to another session",
        ));
    }
    if !is_valid_message_id(&ack.channel_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input ack has an invalid channel id",
        ));
    }
    if ack.acked.len() > MAX_AGENT_SESSION_INPUT_ACK_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input ack exceeds its entry limit",
        ));
    }
    let mut seen = HashSet::new();
    for entry in &ack.acked {
        if !is_valid_message_id(&entry.message_id) || !seen.insert(entry.message_id.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "input ack has an invalid message id",
            ));
        }
    }
    Ok(())
}

pub fn write_ack(dir: &Path, ack: &AgentSessionInputAckFile) -> io::Result<()> {
    validate_ack(ack, ack.session_id)?;
    let bytes = serde_json::to_vec(ack)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > MAX_AGENT_SESSION_INPUT_ACK_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input ack exceeds its size limit",
        ));
    }
    write_private_atomic(dir, &ack_path(dir, ack.session_id), &bytes)
}

/// Merge the given message ids into an ack file, preserving existing valid
/// entries and bounding the list. This is the same contract the extension
/// implements in TypeScript.
pub fn record_ack(
    dir: &Path,
    id: AgentSessionId,
    channel_id: &str,
    message_ids: &[String],
    now_ms: u64,
) -> io::Result<AgentSessionInputAckFile> {
    let mut ack = match load_ack(dir, id) {
        Ok(Some(existing)) if existing.channel_id == channel_id => existing,
        Ok(Some(_existing)) => {
            // A stale file from another channel cannot be trusted; start fresh.
            remove_file_if_present(&ack_path(dir, id))?;
            AgentSessionInputAckFile {
                version: AGENT_SESSION_INPUT_FILE_VERSION,
                session_id: id,
                channel_id: channel_id.to_string(),
                acked: Vec::new(),
            }
        }
        Ok(None) => AgentSessionInputAckFile {
            version: AGENT_SESSION_INPUT_FILE_VERSION,
            session_id: id,
            channel_id: channel_id.to_string(),
            acked: Vec::new(),
        },
        Err(e)
            if e.kind() == io::ErrorKind::InvalidData
                || e.kind() == io::ErrorKind::PermissionDenied =>
        {
            remove_file_if_present(&ack_path(dir, id))?;
            AgentSessionInputAckFile {
                version: AGENT_SESSION_INPUT_FILE_VERSION,
                session_id: id,
                channel_id: channel_id.to_string(),
                acked: Vec::new(),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => AgentSessionInputAckFile {
            version: AGENT_SESSION_INPUT_FILE_VERSION,
            session_id: id,
            channel_id: channel_id.to_string(),
            acked: Vec::new(),
        },
        Err(e) => return Err(e),
    };
    for message_id in message_ids {
        if !is_valid_message_id(message_id) {
            continue;
        }
        if ack
            .acked
            .iter()
            .any(|entry| entry.message_id == *message_id)
        {
            continue;
        }
        ack.acked.push(AgentSessionInputAckEntry {
            message_id: message_id.clone(),
            acked_at_ms: now_ms,
        });
    }
    if ack.acked.len() > MAX_AGENT_SESSION_INPUT_ACK_ENTRIES {
        let excess = ack.acked.len() - MAX_AGENT_SESSION_INPUT_ACK_ENTRIES;
        ack.acked.drain(0..excess);
    }
    write_ack(dir, &ack)?;
    Ok(ack)
}

fn serialized_queue_len(queue: &AgentSessionInputQueue) -> io::Result<usize> {
    serde_json::to_vec(queue)
        .map(|bytes| bytes.len())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// Append one message, enforcing all bounds before mutating `queue`.
pub fn enqueue_item(
    queue: &mut AgentSessionInputQueue,
    text: &str,
    now_ms: u64,
) -> Result<AgentSessionInputItem, AgentSessionInputQueueError> {
    if text.is_empty() {
        return Err(AgentSessionInputQueueError::EmptyText);
    }
    if text.len() > MAX_AGENT_SESSION_INPUT_ITEM_BYTES {
        return Err(AgentSessionInputQueueError::TextTooLong {
            bytes: text.len(),
            limit: MAX_AGENT_SESSION_INPUT_ITEM_BYTES,
        });
    }
    if queue.items.len() >= MAX_AGENT_SESSION_INPUT_ITEMS {
        return Err(AgentSessionInputQueueError::QueueFull {
            limit: MAX_AGENT_SESSION_INPUT_ITEMS,
        });
    }
    let item = AgentSessionInputItem {
        message_id: uuid::Uuid::new_v4().to_string(),
        text: text.to_string(),
        created_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(AGENT_SESSION_INPUT_TTL_MS),
    };
    let mut candidate = queue.clone();
    candidate.items.push(item.clone());
    let bytes = serialized_queue_len(&candidate).map_err(|_| {
        AgentSessionInputQueueError::QueueTooLarge {
            bytes: MAX_AGENT_SESSION_INPUT_QUEUE_BYTES + 1,
            limit: MAX_AGENT_SESSION_INPUT_QUEUE_BYTES,
        }
    })?;
    if bytes > MAX_AGENT_SESSION_INPUT_QUEUE_BYTES {
        return Err(AgentSessionInputQueueError::QueueTooLarge {
            bytes,
            limit: MAX_AGENT_SESSION_INPUT_QUEUE_BYTES,
        });
    }
    *queue = candidate;
    Ok(item)
}

/// Remove expired items and return their ids.
pub fn purge_expired(queue: &mut AgentSessionInputQueue, now_ms: u64) -> Vec<String> {
    let mut removed = Vec::new();
    queue.items.retain(|item| {
        if now_ms >= item.expires_at_ms {
            removed.push(item.message_id.clone());
            false
        } else {
            true
        }
    });
    removed
}

/// Apply a validated ack file to a queue. A mismatched session or channel is
/// ignored completely; old message ids never match a newly queued id. Returns
/// `(removed_ids, acked_ids)` for receipt bookkeeping.
pub fn apply_ack(
    queue: &mut AgentSessionInputQueue,
    ack: &AgentSessionInputAckFile,
) -> (Vec<String>, Vec<(String, u64)>) {
    if ack.session_id != queue.session_id || ack.channel_id != queue.channel_id {
        return (Vec::new(), Vec::new());
    }
    let acked: Vec<(String, u64)> = ack
        .acked
        .iter()
        .map(|entry| (entry.message_id.clone(), entry.acked_at_ms))
        .collect();
    let mut removed = Vec::new();
    queue.items.retain(|item| {
        if acked.iter().any(|(id, _)| id == &item.message_id) {
            removed.push(item.message_id.clone());
            false
        } else {
            true
        }
    });
    (removed, acked)
}

/// Remove both queue and ack files for one session. Never follows symlinks;
/// directory entries are left alone.
pub fn remove_session_files(dir: &Path, id: AgentSessionId) -> io::Result<()> {
    remove_file_if_present(&queue_path(dir, id))?;
    remove_file_if_present(&ack_path(dir, id))?;
    Ok(())
}

pub fn remove_ack_file(dir: &Path, id: AgentSessionId) -> io::Result<()> {
    remove_file_if_present(&ack_path(dir, id))
}

/// Remove every regular file/symlink in the queue directory. Used at daemon
/// startup/recovery because every previously active session becomes lost.
pub fn clear_queue_dir(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            continue;
        }
        let _ = fs::remove_file(&path);
    }
    Ok(())
}

/// Sweep unknown files and files belonging to sessions not in `active`. Before
/// removing, this returns the names of active queue ids encountered so the
/// registry can reconcile their queues.
pub fn cleanup_inactive_files(
    dir: &Path,
    active: &HashSet<AgentSessionId>,
) -> io::Result<Vec<AgentSessionId>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut active_seen = HashSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir() || m.file_type().is_symlink())
            {
                let _ = fs::remove_file(&path);
            }
            continue;
        };
        if is_temp_input_file(name) {
            let path = entry.path();
            let _ = fs::remove_file(&path);
            continue;
        }
        let Some((kind, id)) = parse_input_file_name(name) else {
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir() || m.file_type().is_symlink())
            {
                let _ = fs::remove_file(&path);
            }
            continue;
        };
        if !active.contains(&id) {
            remove_session_files(dir, id)?;
            continue;
        }
        if kind == AgentInputFileKind::Queue {
            active_seen.insert(id);
        }
    }
    Ok(active_seen.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(n: u128) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{n:012x}").parse().unwrap()
    }

    #[test]
    fn filenames_are_canonical_uuids_and_never_paths() {
        let id = session(1);
        assert_eq!(queue_file_name(id), format!("{id}.json"));
        assert_eq!(ack_file_name(id), format!("{id}.ack.json"));
        assert_eq!(
            parse_input_file_name(&queue_file_name(id)),
            Some((AgentInputFileKind::Queue, id))
        );
        assert_eq!(
            parse_input_file_name(&ack_file_name(id)),
            Some((AgentInputFileKind::Ack, id))
        );
        for bad in [
            "../x.json",
            "x/y.json",
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-00000000000A.json",
            ".json",
            "not-a-uuid.json",
            "00000000-0000-4000-8000-000000000001.json.bak",
        ] {
            assert!(parse_input_file_name(bad).is_none(), "{bad}");
        }
        assert!(is_temp_input_file(".tty7-input-tmp-1-2"));
    }

    #[test]
    fn enqueue_preserves_raw_text_and_rejects_bounds_without_truncating() {
        let id = session(2);
        let mut queue = AgentSessionInputQueue::new(id);
        let slash = "/model do not expand\n  trailing  ";
        let item = enqueue_item(&mut queue, slash, 1000).unwrap();
        assert_eq!(item.text, slash, "text is passed through verbatim");
        let shown = format!("{item:?}");
        assert!(!shown.contains("/model"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
        assert_eq!(item.created_at_ms, 1000);
        assert_eq!(item.expires_at_ms, 1000 + AGENT_SESSION_INPUT_TTL_MS);
        assert!(is_valid_message_id(&item.message_id));

        let too_long = "é".repeat(MAX_AGENT_SESSION_INPUT_ITEM_BYTES);
        assert!(matches!(
            enqueue_item(&mut queue, &too_long, 1000),
            Err(AgentSessionInputQueueError::TextTooLong { .. })
        ));
        assert_eq!(queue.items.len(), 1);

        while queue.items.len() < MAX_AGENT_SESSION_INPUT_ITEMS {
            enqueue_item(&mut queue, "x", 1000).unwrap();
        }
        assert!(matches!(
            enqueue_item(&mut queue, "one more", 1000),
            Err(AgentSessionInputQueueError::QueueFull { .. })
        ));
        assert!(matches!(
            enqueue_item(&mut queue, "", 1000),
            Err(AgentSessionInputQueueError::EmptyText)
        ));
    }

    #[test]
    fn expiry_and_ack_are_distinct_and_ack_cannot_forge_completion() {
        let id = session(3);
        let mut queue = AgentSessionInputQueue::new(id);
        let first = enqueue_item(&mut queue, "first", 1000).unwrap();
        let second = enqueue_item(&mut queue, "second", 2000).unwrap();

        let ack = AgentSessionInputAckFile {
            version: AGENT_SESSION_INPUT_FILE_VERSION,
            session_id: id,
            channel_id: queue.channel_id.clone(),
            acked: vec![AgentSessionInputAckEntry {
                message_id: first.message_id.clone(),
                acked_at_ms: 1234,
            }],
        };
        let (removed, acked) = apply_ack(&mut queue, &ack);
        assert_eq!(removed, vec![first.message_id.clone()]);
        assert_eq!(acked[0].0, first.message_id);
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.items[0].message_id, second.message_id);
        assert!(
            !serde_json::to_string(&ack).unwrap().contains("completed"),
            "ack is only acceptance, never a fabricated completion"
        );

        // Wrong channel or session is a no-op even when the ack names the
        // item still in the queue.
        let forged_entry = AgentSessionInputAckEntry {
            message_id: second.message_id.clone(),
            acked_at_ms: 2000,
        };
        let forged = AgentSessionInputAckFile {
            channel_id: uuid::Uuid::new_v4().to_string(),
            acked: vec![forged_entry.clone()],
            ..ack.clone()
        };
        let before = queue.clone();
        let (removed, _) = apply_ack(&mut queue, &forged);
        assert!(removed.is_empty());
        assert_eq!(queue, before);
        let wrong_session = AgentSessionInputAckFile {
            session_id: session(4),
            acked: vec![forged_entry],
            ..ack.clone()
        };
        let (removed, _) = apply_ack(&mut queue, &wrong_session);
        assert!(removed.is_empty());
        assert_eq!(queue, before);

        // Replaying the old ack does nothing.
        let (removed, _) = apply_ack(&mut queue, &ack);
        assert!(removed.is_empty());

        assert_eq!(
            purge_expired(&mut queue, 2000 + AGENT_SESSION_INPUT_TTL_MS),
            vec![second.message_id]
        );
        assert!(queue.items.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn queue_dir_is_0700_and_files_are_0600_and_atomic_writes_replace() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::TempDir::new().unwrap();
        let qdir = input_queue_dir(dir.path());
        let id = session(5);
        let mut queue = AgentSessionInputQueue::new(id);
        enqueue_item(&mut queue, "secret text", 10).unwrap();
        write_queue(&qdir, &queue).unwrap();
        assert_eq!(
            fs::metadata(&qdir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = queue_path(&qdir, id);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(&path).unwrap().contains("completed"));
        let loaded = load_queue(&qdir, id).unwrap().unwrap();
        assert_eq!(loaded, queue);

        record_ack(
            &qdir,
            id,
            &queue.channel_id,
            &[queue.items[0].message_id.clone()],
            100,
        )
        .unwrap();
        let ack = load_ack(&qdir, id).unwrap().unwrap();
        assert_eq!(ack.acked.len(), 1);
        assert_eq!(
            fs::metadata(ack_path(&qdir, id))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        // Reading loosened permissions is refused.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            load_queue(&qdir, id)
                .unwrap_err()
                .to_string()
                .contains("0600")
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_and_clear_remove_orphans_without_following_symlinks() {
        let dir = tempfile::TempDir::new().unwrap();
        let qdir = input_queue_dir(dir.path());
        prepare_queue_dir(&qdir).unwrap();
        let id = session(6);
        let mut queue = AgentSessionInputQueue::new(id);
        enqueue_item(&mut queue, "text", 10).unwrap();
        write_queue(&qdir, &queue).unwrap();
        record_ack(
            &qdir,
            id,
            &queue.channel_id,
            &[queue.items[0].message_id.clone()],
            20,
        )
        .unwrap();
        let junk = qdir.join("not-a-queue.json");
        std::fs::write(&junk, b"x").unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"keep").unwrap();
        let link = qdir.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let seen = cleanup_inactive_files(&qdir, &HashSet::new()).unwrap();
        assert!(seen.is_empty());
        assert!(!queue_path(&qdir, id).exists());
        assert!(!ack_path(&qdir, id).exists());
        assert!(!junk.exists());
        assert!(!link.exists());
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");

        // A directory in place of the queue root is refused, not followed.
        let linkdir = dir.path().join("linked-input");
        std::os::unix::fs::symlink(&qdir, &linkdir).unwrap();
        assert!(prepare_queue_dir(&linkdir).is_err());

        clear_queue_dir(&qdir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ack_entries_are_bounded_and_replayed_ids_are_ignored() {
        let dir = tempfile::TempDir::new().unwrap();
        let qdir = input_queue_dir(dir.path());
        let id = session(7);
        let mut queue = AgentSessionInputQueue::new(id);
        let channel = queue.channel_id.clone();
        enqueue_item(&mut queue, "text", 10).unwrap();
        write_queue(&qdir, &queue).unwrap();
        let ids: Vec<String> = (0..MAX_AGENT_SESSION_INPUT_ACK_ENTRIES + 4)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        let ack = record_ack(&qdir, id, &channel, &ids, 50).unwrap();
        assert_eq!(ack.acked.len(), MAX_AGENT_SESSION_INPUT_ACK_ENTRIES);
        let replay = record_ack(&qdir, id, &channel, &ids[..2], 60).unwrap();
        assert_eq!(replay.acked.len(), MAX_AGENT_SESSION_INPUT_ACK_ENTRIES);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
