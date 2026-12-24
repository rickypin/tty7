//! Streaming JSONL adapters for headless agent output.
//!
//! This module is the pure Phase 2a adapter layer between an agent's stdout and
//! the normalized virtual-session event vocabulary in
//! [`crate::core::agent_session`]. It owns no process, file descriptor, clock,
//! pane, or daemon: callers tee stdout bytes into [`AgentStreamAdapter::feed`]
//! and translate the returned [`AgentStreamEvent`] values into reports.
//!
//! Framing is LF based with a 1 MiB line cap. Oversized lines are drained and
//! ignored, malformed and unknown records are skipped, and splitting a chunk
//! anywhere (including inside a UTF-8 character or a line) produces the same
//! events as feeding the whole stream at once.

use std::collections::{HashMap, HashSet};
use std::process::ExitStatus;

use serde_json::Value;

use crate::core::agent_session::{
    ActivityPhase, AgentSessionEvent, AgentSessionEventKind, MAX_AGENT_SESSION_PATH_BYTES,
    SessionOutcome, WaitingKind, normalize_activity_summary, normalize_agent_key,
    normalize_error_message, normalize_external_id, normalize_external_sub_id, normalize_prompt,
    normalize_reply, normalize_request_id, normalize_title, normalize_tool_name,
    normalize_waiting_summary, sanitize_single_line,
};

/// Maximum bytes in one JSONL line, excluding the terminating LF.
pub const MAX_AGENT_STREAM_LINE_BYTES: usize = 1024 * 1024;

/// Soft cap on per-stream bookkeeping maps (Claude pending tool uses and
/// Codex active/completed item ids). Past the cap new ids are still mapped to
/// events but are not retained, so a malformed stream cannot grow memory
/// without bound.
const MAX_TRACKED_KEYS: usize = 256;

/// The stream dialects the adapter understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStreamAdapterKind {
    Pi,
    Claude,
    Codex,
    Gemini,
    Qwen,
    OpenCode,
}

impl AgentStreamAdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Qwen => "qwen",
            Self::OpenCode => "opencode",
        }
    }
}

/// A raw exit result mapped to the virtual-session outcome vocabulary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStreamExit {
    Exited(i32),
    Signaled(i32),
    Unknown,
}

impl AgentStreamExit {
    pub fn from_code(code: Option<i32>) -> Self {
        match code {
            Some(code) => Self::Exited(code),
            None => Self::Unknown,
        }
    }

    pub fn outcome(self) -> SessionOutcome {
        match self {
            Self::Exited(0) => SessionOutcome::Succeeded,
            Self::Exited(_) => SessionOutcome::Failed,
            Self::Signaled(_) => SessionOutcome::Cancelled,
            Self::Unknown => SessionOutcome::Unknown,
        }
    }
}

/// Trace outcome mapping: exit 0 is succeeded, non-zero failed, a signal
/// cancelled, and a missing status unknown.
pub fn outcome_from_exit_code(code: Option<i32>) -> SessionOutcome {
    match code {
        Some(0) => SessionOutcome::Succeeded,
        Some(_) => SessionOutcome::Failed,
        None => SessionOutcome::Unknown,
    }
}

pub fn outcome_from_exit_status(status: ExitStatus) -> SessionOutcome {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if status.signal().is_some() {
            return SessionOutcome::Cancelled;
        }
    }
    outcome_from_exit_code(status.code())
}

/// An incremental LF framer with a bounded line buffer.
#[derive(Debug)]
pub struct LineFramer {
    max_line_bytes: usize,
    buf: Vec<u8>,
    discarding: bool,
}

impl Default for LineFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl LineFramer {
    pub fn new() -> Self {
        Self::with_max_line_bytes(MAX_AGENT_STREAM_LINE_BYTES)
    }

    pub fn with_max_line_bytes(max_line_bytes: usize) -> Self {
        Self {
            max_line_bytes: max_line_bytes.max(1),
            buf: Vec::new(),
            discarding: false,
        }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_discarding(&self) -> bool {
        self.discarding
    }

    /// Feed bytes, invoking `on_line` for each complete line that fit under
    /// the cap. An overlong line is drained silently up to and including LF.
    pub fn feed(&mut self, mut chunk: &[u8], mut on_line: impl FnMut(&[u8])) {
        while !chunk.is_empty() {
            if self.discarding {
                match memchr::memchr(b'\n', chunk) {
                    Some(pos) => {
                        chunk = &chunk[pos + 1..];
                        self.discarding = false;
                    }
                    None => break,
                }
                continue;
            }
            match memchr::memchr(b'\n', chunk) {
                Some(pos) => {
                    let part = &chunk[..pos];
                    if self.buf.len().saturating_add(part.len()) > self.max_line_bytes {
                        self.buf.clear();
                    } else {
                        self.buf.extend_from_slice(part);
                        let line = trim_trailing_cr(&self.buf);
                        on_line(line);
                        self.buf.clear();
                    }
                    chunk = &chunk[pos + 1..];
                }
                None => {
                    if self.buf.len().saturating_add(chunk.len()) > self.max_line_bytes {
                        self.buf.clear();
                        self.discarding = true;
                    } else {
                        self.buf.extend_from_slice(chunk);
                    }
                    break;
                }
            }
        }
    }

    /// Flush an unterminated final line, if there is one, and reset the framer.
    pub fn finish(&mut self, mut on_line: impl FnMut(&[u8])) {
        self.discarding = false;
        if self.buf.is_empty() {
            return;
        }
        let line = trim_trailing_cr(&self.buf);
        on_line(line);
        self.buf.clear();
    }
}

fn trim_trailing_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// New or changed native metadata for the main trace row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentStreamMetadata {
    pub external_id: Option<String>,
    pub cwd: Option<String>,
}

/// Which virtual row a normalized event belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStreamTarget {
    Main,
    Subagent { agent_id: String },
}

/// Output produced by feeding a chunk to an adapter.
///
/// Metadata and subagent start/stop are adapter-level reports around the exact
/// eight-variant normalized vocabulary in [`AgentSessionEventKind`]. No raw
/// source payload is carried in any variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStreamEvent {
    /// Native session metadata update for the main trace row.
    Metadata(AgentStreamMetadata),
    /// A normalized event for the main row or a Claude subagent row.
    Event {
        target: AgentStreamTarget,
        kind: AgentSessionEventKind,
    },
    /// A Claude subagent row appears (for example a `SubagentStart` hook).
    SubagentStart {
        session_id: Option<String>,
        agent_id: String,
        agent_type: Option<String>,
        cwd: Option<String>,
    },
    /// A Claude subagent row ends.
    SubagentStop {
        agent_id: String,
        outcome: SessionOutcome,
    },
}

impl AgentStreamEvent {
    pub fn main(kind: AgentSessionEventKind) -> Self {
        Self::Event {
            target: AgentStreamTarget::Main,
            kind,
        }
    }

    pub fn subagent(agent_id: impl Into<String>, kind: AgentSessionEventKind) -> Self {
        Self::Event {
            target: AgentStreamTarget::Subagent {
                agent_id: agent_id.into(),
            },
            kind,
        }
    }

    pub fn normalized_event(&self) -> Option<&AgentSessionEventKind> {
        match self {
            Self::Event { kind, .. } => Some(kind),
            _ => None,
        }
    }

    pub fn into_normalized_event(self) -> Option<AgentSessionEventKind> {
        match self {
            Self::Event { kind, .. } => Some(kind),
            _ => None,
        }
    }

    pub fn into_agent_session_event(self, at_ms: u64) -> Option<AgentSessionEvent> {
        self.into_normalized_event()
            .map(|kind| AgentSessionEvent::new(at_ms, kind))
    }
}

#[derive(Debug, Default)]
struct CommonState {
    external_id: Option<String>,
    cwd: Option<String>,
    turn_open: bool,
}

#[derive(Debug)]
struct PiState {
    metadata_seen: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolUseInfo {
    tool: Option<String>,
    target: AgentStreamTarget,
}

#[derive(Debug)]
struct ClaudeState {
    metadata_seen: bool,
    last_prompt: Option<String>,
    turn_had_reply: bool,
    /// The main session's last reply since its last prompt.
    last_reply: Option<String>,
    tool_uses: HashMap<String, ToolUseInfo>,
    /// The subagent that each tool use started, for as long as the stream goes
    /// on: one in the background is at work past the turn that started it.
    subagents: HashMap<String, String>,
}

#[derive(Debug)]
struct CodexState {
    metadata_seen: bool,
    active_items: HashSet<String>,
    completed_items: HashSet<String>,
}

#[derive(Debug)]
struct GeminiLikeState {
    metadata_seen: bool,
    tools: HashMap<String, String>,
    reply_buffer: String,
    had_reply: bool,
}

#[derive(Debug)]
struct OpenCodeState {
    metadata_seen: bool,
    started: HashSet<String>,
    completed: HashSet<String>,
}

impl ClaudeState {
    fn remember_tool_use(&mut self, id: String, info: ToolUseInfo) {
        if self.tool_uses.contains_key(&id) || self.tool_uses.len() < MAX_TRACKED_KEYS {
            self.tool_uses.insert(id, info);
        }
    }

    fn remember_subagent(&mut self, tool_use_id: String, agent_id: String) {
        if self.subagents.contains_key(&tool_use_id) || self.subagents.len() < MAX_TRACKED_KEYS {
            self.subagents.insert(tool_use_id, agent_id);
        }
    }
}

impl CodexState {
    /// Record an item start/update. Returns false for a duplicate start or
    /// update of an item that is already active.
    fn begin_item(&mut self, id: &str) -> bool {
        if self.active_items.contains(id) {
            return false;
        }
        self.completed_items.remove(id);
        if self.active_items.len() < MAX_TRACKED_KEYS {
            self.active_items.insert(id.to_string());
        }
        true
    }

    /// Record an item completion. Returns false for a duplicate completion of
    /// an item already completed in this stream.
    fn complete_item(&mut self, id: &str) -> bool {
        self.active_items.remove(id);
        if self.completed_items.contains(id) {
            return false;
        }
        if self.completed_items.len() < MAX_TRACKED_KEYS {
            self.completed_items.insert(id.to_string());
        }
        true
    }
}

#[derive(Debug)]
enum BackendState {
    Pi(PiState),
    Claude(ClaudeState),
    Codex(CodexState),
    GeminiLike(GeminiLikeState),
    OpenCode(OpenCodeState),
}

/// Pure incremental stream-to-event adapter.
#[derive(Debug)]
pub struct AgentStreamAdapter {
    kind: AgentStreamAdapterKind,
    framer: LineFramer,
    common: CommonState,
    backend: BackendState,
    ended: bool,
}

impl AgentStreamAdapter {
    pub fn new(kind: AgentStreamAdapterKind) -> Self {
        let backend = match kind {
            AgentStreamAdapterKind::Pi => BackendState::Pi(PiState {
                metadata_seen: false,
            }),
            AgentStreamAdapterKind::Claude => BackendState::Claude(ClaudeState {
                metadata_seen: false,
                last_prompt: None,
                turn_had_reply: false,
                last_reply: None,
                tool_uses: HashMap::new(),
                subagents: HashMap::new(),
            }),
            AgentStreamAdapterKind::Codex => BackendState::Codex(CodexState {
                metadata_seen: false,
                active_items: HashSet::new(),
                completed_items: HashSet::new(),
            }),
            AgentStreamAdapterKind::Gemini | AgentStreamAdapterKind::Qwen => {
                BackendState::GeminiLike(GeminiLikeState {
                    metadata_seen: false,
                    tools: HashMap::new(),
                    reply_buffer: String::new(),
                    had_reply: false,
                })
            }
            AgentStreamAdapterKind::OpenCode => BackendState::OpenCode(OpenCodeState {
                metadata_seen: false,
                started: HashSet::new(),
                completed: HashSet::new(),
            }),
        };
        Self {
            kind,
            framer: LineFramer::new(),
            common: CommonState::default(),
            backend,
            ended: false,
        }
    }

    pub fn pi() -> Self {
        Self::new(AgentStreamAdapterKind::Pi)
    }

    pub fn claude() -> Self {
        Self::new(AgentStreamAdapterKind::Claude)
    }

    pub fn codex() -> Self {
        Self::new(AgentStreamAdapterKind::Codex)
    }

    pub fn gemini() -> Self {
        Self::new(AgentStreamAdapterKind::Gemini)
    }

    pub fn qwen() -> Self {
        Self::new(AgentStreamAdapterKind::Qwen)
    }

    pub fn opencode() -> Self {
        Self::new(AgentStreamAdapterKind::OpenCode)
    }

    /// Select an adapter for a normalized agent key, if one exists.
    pub fn for_agent(agent: &str) -> Option<Self> {
        match normalize_agent_key(agent).as_str() {
            "pi" => Some(Self::pi()),
            "claude" => Some(Self::claude()),
            "codex" => Some(Self::codex()),
            "gemini" => Some(Self::gemini()),
            "qwen" => Some(Self::qwen()),
            "opencode" => Some(Self::opencode()),
            _ => None,
        }
    }

    pub fn kind(&self) -> AgentStreamAdapterKind {
        self.kind
    }

    /// Feed a copy of stdout bytes. The caller's buffer is never mutated.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<AgentStreamEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut out = Vec::new();
        let Self {
            framer,
            common,
            backend,
            ..
        } = self;
        framer.feed(chunk, |line| {
            process_line(common, backend, line, &mut out);
        });
        out
    }

    fn flush_lines(&mut self) -> Vec<AgentStreamEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut out = Vec::new();
        let Self {
            framer,
            common,
            backend,
            ..
        } = self;
        framer.finish(|line| {
            process_line(common, backend, line, &mut out);
        });
        out
    }

    /// Finish the stream with an explicit session outcome. A pending final
    /// line (without LF) is flushed first, then `TurnDone` if a turn is open,
    /// then `End`.
    pub fn finish_with_outcome(&mut self, outcome: SessionOutcome) -> Vec<AgentStreamEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut out = self.flush_lines();
        flush_backend_at_finish(&mut self.common, &mut self.backend, &mut out);
        if self.common.turn_open {
            emit_main(&mut self.common, AgentSessionEventKind::TurnDone, &mut out);
        }
        emit_main(
            &mut self.common,
            AgentSessionEventKind::End { outcome },
            &mut out,
        );
        self.ended = true;
        out
    }

    /// Finish with an unknown outcome (the missing-exit-status mapping).
    pub fn finish(&mut self) -> Vec<AgentStreamEvent> {
        self.finish_with_outcome(SessionOutcome::Unknown)
    }

    pub fn finish_with_exit(&mut self, exit: AgentStreamExit) -> Vec<AgentStreamEvent> {
        self.finish_with_outcome(exit.outcome())
    }

    pub fn finish_with_exit_code(&mut self, code: Option<i32>) -> Vec<AgentStreamEvent> {
        self.finish_with_outcome(outcome_from_exit_code(code))
    }

    pub fn finish_with_exit_status(&mut self, status: ExitStatus) -> Vec<AgentStreamEvent> {
        self.finish_with_outcome(outcome_from_exit_status(status))
    }
}

fn process_line(
    common: &mut CommonState,
    backend: &mut BackendState,
    line: &[u8],
    out: &mut Vec<AgentStreamEvent>,
) {
    if line.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    if !value.is_object() {
        return;
    }
    match backend {
        BackendState::Pi(state) => process_pi(common, state, &value, out),
        BackendState::Claude(state) => process_claude(common, state, &value, out),
        BackendState::Codex(state) => process_codex(common, state, &value, out),
        BackendState::GeminiLike(state) => process_gemini_like(common, state, &value, out),
        BackendState::OpenCode(state) => process_opencode(common, state, &value, out),
    }
}

fn flush_backend_at_finish(
    common: &mut CommonState,
    backend: &mut BackendState,
    out: &mut Vec<AgentStreamEvent>,
) {
    match backend {
        BackendState::GeminiLike(state) => flush_gemini_reply(common, state, out),
        BackendState::OpenCode(state) => flush_opencode_tools(common, state, out),
        _ => {}
    }
}

fn emit_main(
    common: &mut CommonState,
    kind: AgentSessionEventKind,
    out: &mut Vec<AgentStreamEvent>,
) {
    match &kind {
        AgentSessionEventKind::TurnDone | AgentSessionEventKind::End { .. } => {
            common.turn_open = false;
        }
        AgentSessionEventKind::Prompt { .. }
        | AgentSessionEventKind::Activity { .. }
        | AgentSessionEventKind::Waiting { .. }
        | AgentSessionEventKind::Reply { .. }
        | AgentSessionEventKind::Error { .. } => {
            common.turn_open = true;
        }
        AgentSessionEventKind::Start => {}
    }
    out.push(AgentStreamEvent::main(kind));
}

fn emit_subagent(agent_id: String, kind: AgentSessionEventKind, out: &mut Vec<AgentStreamEvent>) {
    out.push(AgentStreamEvent::subagent(agent_id, kind));
}

fn emit_target(
    common: &mut CommonState,
    target: &AgentStreamTarget,
    kind: AgentSessionEventKind,
    out: &mut Vec<AgentStreamEvent>,
) {
    match target {
        AgentStreamTarget::Main => emit_main(common, kind, out),
        AgentStreamTarget::Subagent { agent_id } => emit_subagent(agent_id.clone(), kind, out),
    }
}

fn update_metadata(
    common: &mut CommonState,
    external_id: Option<&str>,
    cwd: Option<&str>,
    out: &mut Vec<AgentStreamEvent>,
) {
    let mut metadata = AgentStreamMetadata::default();
    if let Some(raw) = external_id
        && let Ok(Some(id)) = normalize_external_id(Some(raw))
        && common.external_id.as_deref() != Some(id.as_str())
    {
        common.external_id = Some(id.clone());
        metadata.external_id = Some(id);
    }
    if let Some(raw) = cwd
        && let Some(path) = normalize_stream_cwd(raw)
        && common.cwd.as_deref() != Some(path.as_str())
    {
        common.cwd = Some(path.clone());
        metadata.cwd = Some(path);
    }
    if metadata.external_id.is_some() || metadata.cwd.is_some() {
        out.push(AgentStreamEvent::Metadata(metadata));
    }
}

fn normalize_stream_cwd(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_AGENT_SESSION_PATH_BYTES {
        return None;
    }
    let cleaned = sanitize_single_line(raw, MAX_AGENT_SESSION_PATH_BYTES);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn normalize_external_id_opt(raw: &str) -> Option<String> {
    normalize_external_id(Some(raw)).ok().flatten()
}

fn normalize_subagent_id(raw: &str) -> Option<String> {
    normalize_external_sub_id(Some(raw)).ok().flatten()
}

fn get_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

fn get_nonempty_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = value.get(*key).and_then(Value::as_str) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn get_bool(value: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_bool))
}

fn get_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        })
    })
}

fn nonempty_normalized_prompt(raw: &str) -> Option<String> {
    let text = normalize_prompt(raw);
    (!text.trim().is_empty()).then_some(text)
}

fn nonempty_normalized_reply(raw: &str) -> Option<String> {
    let text = normalize_reply(raw);
    (!text.trim().is_empty()).then_some(text)
}

fn error_event(message: &str) -> Option<AgentSessionEventKind> {
    let message = normalize_error_message(message);
    (!message.is_empty()).then_some(AgentSessionEventKind::Error { message })
}

fn make_activity(phase: ActivityPhase, tool: Option<&str>, summary: &str) -> AgentSessionEventKind {
    let tool = tool
        .map(normalize_tool_name)
        .filter(|name| !name.is_empty());
    AgentSessionEventKind::Activity {
        phase,
        tool,
        summary: normalize_activity_summary(summary),
        call: None,
    }
}

fn make_waiting(
    kind: WaitingKind,
    summary: Option<String>,
    request_id: Option<String>,
) -> AgentSessionEventKind {
    let summary = summary
        .map(|s| normalize_waiting_summary(&s))
        .filter(|s| !s.is_empty());
    let request_id = request_id
        .map(|s| normalize_request_id(&s))
        .filter(|s| !s.is_empty());
    AgentSessionEventKind::Waiting {
        kind,
        summary,
        request_id,
    }
}

fn join_text_parts(parts: Vec<String>) -> Option<String> {
    let mut parts = parts.into_iter().filter(|part| !part.is_empty());
    let mut out = parts.next()?;
    for part in parts {
        out.push('\n');
        out.push_str(&part);
    }
    Some(out)
}

fn extract_text_blocks(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(s) => (!s.trim().is_empty()).then(|| s.clone()),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    if !s.is_empty() {
                        parts.push(s.to_string());
                    }
                    continue;
                }
                let Some(_) = item.as_object() else {
                    continue;
                };
                let block_type = get_str(item, &["type"]);
                if matches!(
                    block_type,
                    Some("text" | "input_text" | "output_text") | None
                ) && let Some(text) = get_str(item, &["text"])
                    && !text.is_empty()
                {
                    parts.push(text.to_string());
                }
            }
            join_text_parts(parts)
        }
        Value::Object(_) => {
            let block_type = get_str(value, &["type"]);
            if matches!(
                block_type,
                Some("text" | "input_text" | "output_text") | None
            ) {
                get_str(value, &["text"])
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_text_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => (!s.trim().is_empty()).then(|| s.clone()),
        Value::Array(_) => extract_text_blocks(Some(value)),
        Value::Object(_) => {
            for key in ["text", "message", "summary"] {
                if let Some(s) = get_str(value, &[key])
                    && !s.trim().is_empty()
                {
                    return Some(s.to_string());
                }
            }
            for key in ["content", "result", "error", "output"] {
                if let Some(inner) = value.get(key)
                    && let Some(text) = extract_text_from_value(inner)
                {
                    return Some(text);
                }
            }
            None
        }
        _ => None,
    }
}

fn extract_error_message(value: &Value, extra_keys: &[&str]) -> Option<String> {
    for key in [
        "error",
        "error_message",
        "errorMessage",
        "message",
        "detail",
        "reason",
    ] {
        if let Some(v) = value.get(key)
            && let Some(text) = extract_text_from_value(v)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    for key in extra_keys {
        if let Some(v) = value.get(*key)
            && let Some(text) = extract_text_from_value(v)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    None
}

fn command_value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        Value::Array(items) => {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        _ => None,
    }
}

fn extract_changes_paths(changes: &Value) -> Option<String> {
    let mut paths = Vec::new();
    let mut push = |path: &str| {
        let path = path.trim();
        if !path.is_empty() && paths.len() < 3 {
            paths.push(path.to_string());
        }
    };
    match changes {
        Value::Array(items) => {
            for change in items {
                if let Some(path) = get_nonempty_str(change, &["path", "file_path", "filePath"]) {
                    push(path);
                } else if let Some(path) = change.as_str() {
                    push(path);
                }
            }
        }
        Value::Object(_) => {
            if let Some(path) = get_nonempty_str(changes, &["path", "file_path", "filePath"]) {
                push(path);
            }
        }
        Value::String(path) => push(path),
        _ => {}
    }
    (!paths.is_empty()).then(|| paths.join(", "))
}

fn extract_safe_summary(value: Option<&Value>) -> Option<String> {
    extract_safe_summary_depth(value?, 0)
}

fn extract_safe_summary_depth(value: &Value, depth: usize) -> Option<String> {
    if depth > 3 {
        return None;
    }
    let obj = value.as_object()?;
    for key in ["command", "cmd"] {
        if let Some(v) = obj.get(key)
            && let Some(text) = command_value_to_string(v)
        {
            return Some(text);
        }
    }
    for key in [
        "file_path",
        "filePath",
        "path",
        "file",
        "filename",
        "notebook_path",
        "notebookPath",
        "target_file",
        "targetFile",
    ] {
        if let Some(v) = obj.get(key)
            && let Some(s) = v.as_str()
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    if let Some(changes) = obj.get("changes")
        && let Some(paths) = extract_changes_paths(changes)
    {
        return Some(paths);
    }
    for key in ["arguments", "args", "input", "tool_input"] {
        if let Some(inner) = obj.get(key)
            && let Some(summary) = extract_safe_summary_depth(inner, depth + 1)
        {
            return Some(summary);
        }
    }
    None
}

fn combine_tool_summary(tool: Option<&str>, summary: Option<String>) -> Option<String> {
    let tool = tool.map(str::trim).filter(|t| !t.is_empty());
    let summary = summary
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match (tool, summary) {
        (Some(tool), Some(summary)) => Some(format!("{tool}: {summary}")),
        (Some(tool), None) => Some(tool.to_string()),
        (None, Some(summary)) => Some(summary),
        (None, None) => None,
    }
}

// ---------------------------------------------------------------------------
// Pi --mode json
// ---------------------------------------------------------------------------

fn process_pi(
    common: &mut CommonState,
    state: &mut PiState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let record_type = get_str(value, &["type"]);
    let meta_type = matches!(
        record_type,
        Some("session" | "init" | "session_init" | "session/init")
    );
    let id = get_nonempty_str(value, &["id", "sessionId", "session_id"]);
    if meta_type || (!state.metadata_seen && id.is_some()) {
        state.metadata_seen = true;
        update_metadata(common, id, get_nonempty_str(value, &["cwd"]), out);
    }

    match record_type {
        Some("message_end") => {
            let Some(message) = value.get("message") else {
                return;
            };
            let role = get_str(message, &["role"]);
            let Some(text) = extract_text_blocks(message.get("content")) else {
                return;
            };
            match role {
                Some("user") => {
                    if let Some(text) = nonempty_normalized_prompt(&text) {
                        emit_main(common, AgentSessionEventKind::Prompt { text }, out);
                    }
                }
                Some("assistant") => {
                    if let Some(text) = nonempty_normalized_reply(&text) {
                        emit_main(common, AgentSessionEventKind::Reply { text }, out);
                    }
                }
                _ => {}
            }
        }
        Some("tool_execution_start") => {
            let tool = get_nonempty_str(value, &["toolName", "tool_name", "name"]);
            let args = value
                .get("args")
                .or_else(|| value.get("arguments"))
                .or_else(|| value.get("input"))
                .or_else(|| value.get("tool_input"));
            let summary = extract_safe_summary(args)
                .or_else(|| get_nonempty_str(value, &["summary"]).map(str::to_string))
                .unwrap_or_default();
            emit_main(
                common,
                make_activity(ActivityPhase::Start, tool, &summary),
                out,
            );
        }
        Some("tool_execution_end") => {
            let tool = get_nonempty_str(value, &["toolName", "tool_name", "name"]);
            let is_error = get_bool(value, &["isError", "is_error"]).unwrap_or(false);
            let error_text = if is_error {
                extract_error_message(value, &[]).or_else(|| {
                    value
                        .get("result")
                        .and_then(extract_text_from_value)
                        .filter(|s| !s.trim().is_empty())
                })
            } else {
                None
            };
            let summary = if is_error {
                error_text.clone().unwrap_or_default()
            } else {
                get_nonempty_str(value, &["summary"])
                    .unwrap_or("")
                    .to_string()
            };
            emit_main(
                common,
                make_activity(ActivityPhase::End, tool, &summary),
                out,
            );
            if is_error {
                let message = error_text.unwrap_or_else(|| match tool {
                    Some(tool) => format!("{tool} failed"),
                    None => "tool failed".to_string(),
                });
                if let Some(event) = error_event(&message) {
                    emit_main(common, event, out);
                }
            }
        }
        Some("agent_settled") => emit_main(common, AgentSessionEventKind::TurnDone, out),
        Some("ui_prompt_start") => {
            let kind_raw = get_nonempty_str(value, &["kind", "waiting_kind"]).unwrap_or("");
            let kind = match kind_raw.to_ascii_lowercase().as_str() {
                "confirm" | "permission" | "approval" => WaitingKind::Permission,
                _ => WaitingKind::Question,
            };
            let tool = get_nonempty_str(value, &["toolName", "tool_name"]);
            let args = value
                .get("args")
                .or_else(|| value.get("arguments"))
                .or_else(|| value.get("input"))
                .or_else(|| value.get("tool_input"));
            let summary = get_nonempty_str(value, &["summary", "message", "prompt", "title"])
                .map(str::to_string)
                .or_else(|| combine_tool_summary(tool, extract_safe_summary(args)));
            let request_id =
                get_nonempty_str(value, &["request_id", "requestId"]).map(str::to_string);
            emit_main(common, make_waiting(kind, summary, request_id), out);
        }
        Some("tool_approval_requested") => {
            let tool = get_nonempty_str(value, &["toolName", "tool_name", "name"]);
            let args = value
                .get("args")
                .or_else(|| value.get("arguments"))
                .or_else(|| value.get("input"))
                .or_else(|| value.get("tool_input"));
            let summary = get_nonempty_str(value, &["summary", "tool_summary", "message"])
                .map(str::to_string)
                .or_else(|| combine_tool_summary(tool, extract_safe_summary(args)));
            let request_id = get_nonempty_str(
                value,
                &["request_id", "requestId", "toolCallId", "tool_call_id"],
            )
            .map(str::to_string);
            emit_main(
                common,
                make_waiting(WaitingKind::Permission, summary, request_id),
                out,
            );
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Claude -p --output-format stream-json
// ---------------------------------------------------------------------------

enum ClaudeTargetDecision {
    Main,
    Subagent(String),
    Ignore,
}

fn claude_record_target(state: &ClaudeState, value: &Value) -> ClaudeTargetDecision {
    let sidechain = get_bool(value, &["isSidechain", "is_sidechain"]).unwrap_or(false);
    let agent_id = get_nonempty_str(
        value,
        &["agent_id", "agentId", "sidechain_id", "sidechainId"],
    )
    .and_then(normalize_subagent_id);
    // The tool use that the record comes from, which is `null` in the main
    // session's own.
    let parent = get_nonempty_str(value, &["parent_tool_use_id", "parentToolUseId"]);
    let agent_id = agent_id.or_else(|| state.subagents.get(parent?).cloned());
    match (agent_id, sidechain || parent.is_some()) {
        (Some(id), _) => ClaudeTargetDecision::Subagent(id),
        (None, true) => ClaudeTargetDecision::Ignore,
        (None, false) => ClaudeTargetDecision::Main,
    }
}

fn claude_target(decision: &ClaudeTargetDecision) -> Option<AgentStreamTarget> {
    match decision {
        ClaudeTargetDecision::Main => Some(AgentStreamTarget::Main),
        ClaudeTargetDecision::Subagent(id) => Some(AgentStreamTarget::Subagent {
            agent_id: id.clone(),
        }),
        ClaudeTargetDecision::Ignore => None,
    }
}

fn process_claude(
    common: &mut CommonState,
    state: &mut ClaudeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let record_type = get_str(value, &["type"]);
    let subtype = get_str(value, &["subtype"]);
    let is_init = record_type == Some("system") && subtype == Some("init");
    let session_id = get_nonempty_str(value, &["session_id", "sessionId"]);
    if is_init || (!state.metadata_seen && session_id.is_some()) {
        state.metadata_seen = true;
        update_metadata(common, session_id, get_nonempty_str(value, &["cwd"]), out);
    }

    if let Some(hook) = get_nonempty_str(value, &["hook_event_name", "hookEventName"]) {
        process_claude_hook(common, state, hook, value, out);
        return;
    }

    match record_type {
        Some("system") if subtype == Some("task_started") => {
            let tool_use_id = get_nonempty_str(value, &["tool_use_id", "toolUseId"]);
            let agent_id = get_nonempty_str(value, &["task_id", "taskId"]);
            if let (Some(tool_use_id), Some(agent_id)) =
                (tool_use_id, agent_id.and_then(normalize_subagent_id))
            {
                state.remember_subagent(tool_use_id.to_string(), agent_id);
            }
        }
        Some("user") => process_claude_user(common, state, value, out),
        Some("assistant") => process_claude_assistant(common, state, value, out),
        Some("result") => process_claude_result(common, state, value, out),
        _ => {}
    }
}

fn emit_claude_prompt_main(
    common: &mut CommonState,
    state: &mut ClaudeState,
    prompt: String,
    out: &mut Vec<AgentStreamEvent>,
) {
    if state.last_prompt.as_deref() == Some(prompt.as_str()) {
        return;
    }
    state.last_prompt = Some(prompt.clone());
    state.turn_had_reply = false;
    state.last_reply = None;
    state.tool_uses.clear();
    emit_main(common, AgentSessionEventKind::Prompt { text: prompt }, out);
}

fn process_claude_user(
    common: &mut CommonState,
    state: &mut ClaudeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let decision = claude_record_target(state, value);
    if matches!(decision, ClaudeTargetDecision::Ignore) {
        return;
    }
    let message = value.get("message").unwrap_or(value);
    let content = message.get("content").or_else(|| value.get("content"));

    let mut handled_tool_result = false;
    if let Some(content) = content {
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                let block_type = get_str(block, &["type"]);
                let is_result = block_type == Some("tool_result")
                    || (block_type.is_none() && get_str(block, &["tool_use_id"]).is_some());
                if is_result {
                    handled_tool_result = true;
                    process_claude_tool_result(common, state, value, block, &decision, out);
                }
            }
        } else if get_str(content, &["type"]) == Some("tool_result") {
            handled_tool_result = true;
            process_claude_tool_result(common, state, value, content, &decision, out);
        }
    }
    if handled_tool_result {
        return;
    }

    let Some(text) = extract_text_blocks(content) else {
        return;
    };
    let Some(prompt) = nonempty_normalized_prompt(&text) else {
        return;
    };
    match decision {
        ClaudeTargetDecision::Main => {
            emit_claude_prompt_main(common, state, prompt, out);
        }
        ClaudeTargetDecision::Subagent(agent_id) => {
            emit_subagent(
                agent_id,
                AgentSessionEventKind::Prompt { text: prompt },
                out,
            );
        }
        ClaudeTargetDecision::Ignore => {}
    }
}

fn process_claude_tool_result(
    common: &mut CommonState,
    state: &mut ClaudeState,
    record: &Value,
    block: &Value,
    decision: &ClaudeTargetDecision,
    out: &mut Vec<AgentStreamEvent>,
) {
    if matches!(decision, ClaudeTargetDecision::Ignore) {
        return;
    }
    let tool_use_id =
        get_nonempty_str(block, &["tool_use_id", "toolUseId", "id"]).map(str::to_string);
    let mut previous_tool = None;
    let mut mapped_target = None;
    if let Some(id) = &tool_use_id
        && let Some(info) = state.tool_uses.remove(id)
    {
        previous_tool = info.tool;
        mapped_target = Some(info.target);
    }
    let target = match decision {
        ClaudeTargetDecision::Subagent(id) => AgentStreamTarget::Subagent {
            agent_id: id.clone(),
        },
        ClaudeTargetDecision::Main => mapped_target.unwrap_or(AgentStreamTarget::Main),
        ClaudeTargetDecision::Ignore => return,
    };
    let is_error = get_bool(block, &["is_error", "isError"])
        .or_else(|| get_bool(record, &["is_error", "isError"]))
        .unwrap_or(false);
    let content_text = block
        .get("content")
        .and_then(extract_text_from_value)
        .or_else(|| block.get("error").and_then(extract_text_from_value))
        .or_else(|| record.get("error").and_then(extract_text_from_value));
    let summary = content_text.clone().unwrap_or_default();
    emit_target(
        common,
        &target,
        make_activity(ActivityPhase::End, previous_tool.as_deref(), &summary),
        out,
    );
    if is_error {
        let message = content_text.unwrap_or_else(|| match previous_tool.as_deref() {
            Some(tool) if !tool.trim().is_empty() => format!("{tool} failed"),
            _ => "tool failed".to_string(),
        });
        if let Some(event) = error_event(&message) {
            emit_target(common, &target, event, out);
        }
    }
    if matches!(target, AgentStreamTarget::Main) {
        state.last_prompt = None;
    }
}

fn process_claude_assistant(
    common: &mut CommonState,
    state: &mut ClaudeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let decision = claude_record_target(state, value);
    let Some(target) = claude_target(&decision) else {
        return;
    };
    let message = value.get("message").unwrap_or(value);
    let content = message.get("content").or_else(|| value.get("content"));
    let mut text_parts = Vec::new();
    let mut tools = Vec::new();
    match content {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                text_parts.push(text.clone());
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    if !text.is_empty() {
                        text_parts.push(text.to_string());
                    }
                    continue;
                }
                let Some(_) = item.as_object() else {
                    continue;
                };
                let block_type = get_str(item, &["type"]);
                match block_type {
                    Some("text" | "input_text" | "output_text") | None => {
                        if let Some(text) = get_str(item, &["text"])
                            && !text.is_empty()
                        {
                            text_parts.push(text.to_string());
                        }
                    }
                    Some("tool_use" | "server_tool_use") => {
                        let id = get_nonempty_str(item, &["id", "tool_use_id"]).map(str::to_string);
                        let name =
                            get_nonempty_str(item, &["name", "tool_name"]).map(str::to_string);
                        let input = item
                            .get("input")
                            .or_else(|| item.get("args"))
                            .or_else(|| item.get("arguments"));
                        let summary = extract_safe_summary(input);
                        tools.push((id, name, summary));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(text) = join_text_parts(text_parts)
        .as_deref()
        .and_then(nonempty_normalized_reply)
    {
        match &target {
            AgentStreamTarget::Main => {
                state.turn_had_reply = true;
                state.last_reply = Some(text.clone());
                state.last_prompt = None;
            }
            AgentStreamTarget::Subagent { .. } => {}
        }
        emit_target(common, &target, AgentSessionEventKind::Reply { text }, out);
    }

    for (id, name, summary) in tools {
        if matches!(target, AgentStreamTarget::Main) {
            state.last_prompt = None;
        }
        emit_target(
            common,
            &target,
            make_activity(
                ActivityPhase::Start,
                name.as_deref(),
                summary.as_deref().unwrap_or(""),
            ),
            out,
        );
        if let Some(id) = id {
            let normalized_tool = name
                .as_deref()
                .map(normalize_tool_name)
                .filter(|tool| !tool.is_empty());
            state.remember_tool_use(
                id,
                ToolUseInfo {
                    tool: normalized_tool,
                    target: target.clone(),
                },
            );
        }
    }
}

fn process_claude_result(
    common: &mut CommonState,
    state: &mut ClaudeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    // Claude writes none for a subagent. One that says so is not the end of the
    // main session's turn in any case.
    if !matches!(
        claude_record_target(state, value),
        ClaudeTargetDecision::Main
    ) {
        return;
    }
    let subtype = get_str(value, &["subtype"]);
    let is_error = get_bool(value, &["is_error", "isError"]).unwrap_or(false)
        || subtype.is_some_and(|subtype| {
            let subtype = subtype.to_ascii_lowercase();
            subtype.starts_with("error") || subtype.contains("failed")
        });
    let result_text = value
        .get("result")
        .and_then(extract_text_from_value)
        .filter(|text| !text.trim().is_empty());

    if let Some(text) = result_text.as_deref().and_then(nonempty_normalized_reply)
        && !state.turn_had_reply
        // With a subagent in the background the results of both turns come
        // after the replies of both.
        && state.last_reply.as_ref() != Some(&text)
    {
        state.turn_had_reply = true;
        state.last_reply = Some(text.clone());
        state.last_prompt = None;
        emit_main(common, AgentSessionEventKind::Reply { text }, out);
    }
    if is_error {
        let message = result_text
            .or_else(|| extract_error_message(value, &[]))
            .or_else(|| subtype.map(str::to_string))
            .unwrap_or_else(|| "claude error".to_string());
        if let Some(event) = error_event(&message) {
            emit_main(common, event, out);
        }
    }
    state.last_prompt = None;
    state.turn_had_reply = false;
    state.tool_uses.clear();
    emit_main(common, AgentSessionEventKind::TurnDone, out);
}

fn claude_subagent_failed(value: &Value) -> bool {
    get_bool(value, &["is_error", "isError"]).unwrap_or(false)
        || value.get("error").is_some_and(|error| !error.is_null())
        || get_nonempty_str(value, &["status"]).is_some_and(|status| {
            matches!(
                status.to_ascii_lowercase().as_str(),
                "failed" | "error" | "cancelled" | "canceled"
            )
        })
}

fn claude_permission_waiting(value: &Value) -> AgentSessionEventKind {
    let tool = get_nonempty_str(value, &["tool_name", "toolName", "name"]);
    let args = value
        .get("tool_input")
        .or_else(|| value.get("toolInput"))
        .or_else(|| value.get("args"));
    let summary = get_nonempty_str(value, &["tool_summary", "summary", "message"])
        .map(str::to_string)
        .or_else(|| combine_tool_summary(tool, extract_safe_summary(args)));
    let request_id = get_nonempty_str(
        value,
        &["request_id", "requestId", "tool_use_id", "toolUseId"],
    )
    .map(str::to_string);
    make_waiting(WaitingKind::Permission, summary, request_id)
}

fn claude_notification_waiting(value: &Value) -> AgentSessionEventKind {
    let hint = get_nonempty_str(
        value,
        &[
            "notification_type",
            "notificationType",
            "type",
            "message",
            "summary",
            "tool_name",
            "toolName",
        ],
    )
    .unwrap_or("")
    .to_ascii_lowercase();
    let kind = if hint.contains("permission") || hint.contains("approval") {
        WaitingKind::Permission
    } else if hint.contains("question") || hint.contains("elicitation") {
        WaitingKind::Question
    } else if hint.contains("input") {
        WaitingKind::Input
    } else {
        WaitingKind::Other
    };
    let tool = get_nonempty_str(value, &["tool_name", "toolName", "name"]);
    let args = value
        .get("tool_input")
        .or_else(|| value.get("toolInput"))
        .or_else(|| value.get("args"));
    let summary = get_nonempty_str(value, &["tool_summary", "summary", "message"])
        .map(str::to_string)
        .or_else(|| combine_tool_summary(tool, extract_safe_summary(args)));
    let request_id = get_nonempty_str(
        value,
        &["request_id", "requestId", "tool_use_id", "toolUseId"],
    )
    .map(str::to_string);
    make_waiting(kind, summary, request_id)
}

fn process_claude_hook(
    common: &mut CommonState,
    state: &mut ClaudeState,
    hook: &str,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    match hook {
        "SubagentStart" => {
            let Some(agent_id) =
                get_nonempty_str(value, &["agent_id", "agentId"]).and_then(normalize_subagent_id)
            else {
                return;
            };
            let session_id = get_nonempty_str(value, &["session_id", "sessionId"])
                .and_then(normalize_external_id_opt);
            let agent_type = get_nonempty_str(value, &["agent_type", "agentType"])
                .map(normalize_title)
                .filter(|title| !title.is_empty());
            let cwd = get_nonempty_str(value, &["cwd"]).and_then(normalize_stream_cwd);
            out.push(AgentStreamEvent::SubagentStart {
                session_id,
                agent_id,
                agent_type,
                cwd,
            });
            return;
        }
        "SubagentStop" => {
            let Some(agent_id) =
                get_nonempty_str(value, &["agent_id", "agentId"]).and_then(normalize_subagent_id)
            else {
                return;
            };
            let outcome = if claude_subagent_failed(value) {
                SessionOutcome::Failed
            } else {
                SessionOutcome::Unknown
            };
            out.push(AgentStreamEvent::SubagentStop { agent_id, outcome });
            return;
        }
        _ => {}
    }

    let decision = claude_record_target(state, value);
    match hook {
        "UserPromptSubmit" => {
            let Some(raw) =
                get_str(value, &["prompt", "text"]).filter(|text| !text.trim().is_empty())
            else {
                return;
            };
            let Some(prompt) = nonempty_normalized_prompt(raw) else {
                return;
            };
            match decision {
                ClaudeTargetDecision::Main => {
                    emit_claude_prompt_main(common, state, prompt, out);
                }
                ClaudeTargetDecision::Subagent(agent_id) => {
                    emit_subagent(
                        agent_id,
                        AgentSessionEventKind::Prompt { text: prompt },
                        out,
                    );
                }
                ClaudeTargetDecision::Ignore => {}
            }
        }
        "PreToolUse" | "PostToolUse" | "PermissionRequest" | "Stop" | "Notification" => {
            let target = match decision {
                ClaudeTargetDecision::Ignore => return,
                ClaudeTargetDecision::Main => {
                    if hook == "PermissionRequest" {
                        emit_main(common, claude_permission_waiting(value), out);
                    }
                    return;
                }
                ClaudeTargetDecision::Subagent(agent_id) => {
                    AgentStreamTarget::Subagent { agent_id }
                }
            };
            match hook {
                "PreToolUse" => {
                    let tool = get_nonempty_str(value, &["tool_name", "toolName", "name"]);
                    let summary = get_nonempty_str(value, &["tool_summary", "summary"])
                        .map(str::to_string)
                        .or_else(|| {
                            extract_safe_summary(
                                value
                                    .get("tool_input")
                                    .or_else(|| value.get("toolInput"))
                                    .or_else(|| value.get("args")),
                            )
                        });
                    emit_target(
                        common,
                        &target,
                        make_activity(ActivityPhase::Start, tool, summary.as_deref().unwrap_or("")),
                        out,
                    );
                    if let Some(id) =
                        get_nonempty_str(value, &["tool_use_id", "toolUseId"]).map(str::to_string)
                    {
                        let normalized_tool = tool
                            .map(normalize_tool_name)
                            .filter(|tool| !tool.is_empty());
                        state.remember_tool_use(
                            id,
                            ToolUseInfo {
                                tool: normalized_tool,
                                target: target.clone(),
                            },
                        );
                    }
                }
                "PostToolUse" => {
                    let tool_use_id =
                        get_nonempty_str(value, &["tool_use_id", "toolUseId"]).map(str::to_string);
                    let mut tool = get_nonempty_str(value, &["tool_name", "toolName", "name"])
                        .map(str::to_string);
                    if let Some(id) = &tool_use_id
                        && let Some(info) = state.tool_uses.remove(id)
                    {
                        if tool.is_none() {
                            tool = info.tool;
                        }
                    }
                    let summary = get_nonempty_str(value, &["tool_summary", "summary"])
                        .map(str::to_string)
                        .or_else(|| {
                            value
                                .get("tool_response")
                                .or_else(|| value.get("output"))
                                .and_then(extract_text_from_value)
                        })
                        .or_else(|| {
                            extract_safe_summary(
                                value
                                    .get("tool_input")
                                    .or_else(|| value.get("toolInput"))
                                    .or_else(|| value.get("args")),
                            )
                        });
                    emit_target(
                        common,
                        &target,
                        make_activity(
                            ActivityPhase::End,
                            tool.as_deref(),
                            summary.as_deref().unwrap_or(""),
                        ),
                        out,
                    );
                    let is_error = get_bool(value, &["is_error", "isError"]).unwrap_or(false)
                        || value.get("error").is_some_and(|error| !error.is_null());
                    if is_error {
                        let message = extract_error_message(value, &[])
                            .or_else(|| {
                                value.get("tool_response").and_then(extract_text_from_value)
                            })
                            .or_else(|| match tool.as_deref() {
                                Some(tool) if !tool.trim().is_empty() => {
                                    Some(format!("{tool} failed"))
                                }
                                _ => Some("tool failed".to_string()),
                            })
                            .unwrap_or_else(|| "tool failed".to_string());
                        if let Some(event) = error_event(&message) {
                            emit_target(common, &target, event, out);
                        }
                    }
                }
                "PermissionRequest" => {
                    emit_target(common, &target, claude_permission_waiting(value), out);
                }
                "Stop" => emit_target(common, &target, AgentSessionEventKind::TurnDone, out),
                "Notification" => {
                    emit_target(common, &target, claude_notification_waiting(value), out);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Codex exec --json
// ---------------------------------------------------------------------------

fn process_codex(
    common: &mut CommonState,
    state: &mut CodexState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let record_type = get_str(value, &["type"]);
    let thread_id = get_nonempty_str(value, &["thread_id", "session_id", "threadId", "sessionId"]);
    if record_type == Some("thread.started") || (!state.metadata_seen && thread_id.is_some()) {
        state.metadata_seen = true;
        update_metadata(common, thread_id, get_nonempty_str(value, &["cwd"]), out);
    }

    match record_type {
        Some("turn.started") => {
            common.turn_open = true;
        }
        Some("turn.completed") => {
            emit_main(common, AgentSessionEventKind::TurnDone, out);
        }
        Some("item.started" | "item.updated" | "item.completed") => {
            let item = value.get("item").unwrap_or(value);
            if item.as_object().is_none() {
                return;
            }
            process_codex_item(common, state, record_type.unwrap_or(""), item, out);
        }
        Some("error" | "turn.failed") => {
            let was_open = common.turn_open;
            let message =
                extract_error_message(value, &[]).unwrap_or_else(|| "codex error".to_string());
            if let Some(event) = error_event(&message) {
                emit_main(common, event, out);
            }
            if was_open {
                emit_main(common, AgentSessionEventKind::TurnDone, out);
            } else {
                common.turn_open = false;
            }
        }
        _ => {}
    }
}

fn codex_is_tool_item(item_type_lower: &str, item: &Value) -> bool {
    if matches!(
        item_type_lower,
        "reasoning"
            | "thinking"
            | "reasoning_summary"
            | "analysis"
            | "agent_message"
            | "assistant_message"
            | "assistant"
            | "message"
            | "user_message"
            | "todo_list"
            | "plan"
    ) {
        return false;
    }
    matches!(
        item_type_lower,
        "command_execution"
            | "file_change"
            | "mcp_tool_call"
            | "web_search"
            | "web_search_call"
            | "tool_call"
            | "function_call"
            | "custom_tool_call"
            | "local_shell_call"
            | "shell"
            | "patch_apply"
            | "apply_patch"
    ) || item.get("command").is_some()
        || item.get("exit_code").is_some()
        || item.get("exitCode").is_some()
        || item.get("tool").is_some()
        || item.get("changes").is_some()
}

fn extract_codex_item_output_summary(item: &Value) -> Option<String> {
    for key in [
        "summary",
        "aggregated_output",
        "output",
        "result",
        "tool_response",
        "response",
    ] {
        if let Some(v) = item.get(key)
            && let Some(text) = extract_text_from_value(v)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    if let Some(v) = item.get("text")
        && let Some(text) = extract_text_from_value(v)
        && !text.trim().is_empty()
    {
        return Some(text);
    }
    None
}

fn extract_codex_item_error_text(item: &Value) -> Option<String> {
    for key in [
        "error",
        "error_message",
        "errorMessage",
        "message",
        "failure",
    ] {
        if let Some(v) = item.get(key)
            && let Some(text) = extract_text_from_value(v)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    None
}

fn process_codex_item(
    common: &mut CommonState,
    state: &mut CodexState,
    record_type: &str,
    item: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let item_type = get_str(item, &["type", "item_type"]).unwrap_or("");
    let item_type_lower = item_type.to_ascii_lowercase();

    let is_message_item = matches!(
        item_type_lower.as_str(),
        "agent_message" | "assistant_message" | "assistant"
    ) || (item_type_lower == "message"
        && get_str(item, &["role"]) != Some("user"));
    if is_message_item {
        if record_type != "item.completed" {
            return;
        }
        let text = item
            .get("text")
            .and_then(extract_text_from_value)
            .or_else(|| item.get("message").and_then(extract_text_from_value))
            .or_else(|| item.get("content").and_then(extract_text_from_value));
        if let Some(text) = text.as_deref().and_then(nonempty_normalized_reply) {
            emit_main(common, AgentSessionEventKind::Reply { text }, out);
        }
        return;
    }

    if matches!(
        item_type_lower.as_str(),
        "reasoning" | "thinking" | "reasoning_summary" | "analysis" | "todo_list" | "plan"
    ) {
        return;
    }
    if !codex_is_tool_item(&item_type_lower, item) {
        return;
    }

    let item_id = get_nonempty_str(item, &["id", "item_id", "itemId"]).map(str::to_string);
    let tool = get_nonempty_str(item, &["tool", "name"])
        .or_else(|| (!item_type.is_empty()).then_some(item_type));
    let start_summary = extract_safe_summary(Some(item));

    match record_type {
        "item.started" | "item.updated" => {
            if let Some(id) = &item_id
                && !state.begin_item(id)
            {
                return;
            }
            emit_main(
                common,
                make_activity(
                    ActivityPhase::Start,
                    tool,
                    start_summary.as_deref().unwrap_or(""),
                ),
                out,
            );
        }
        "item.completed" => {
            if let Some(id) = &item_id
                && !state.complete_item(id)
            {
                return;
            }
            let exit_code = get_i64(item, &["exit_code", "exitCode"]);
            let status = get_nonempty_str(item, &["status"]).map(str::to_string);
            let failed = exit_code.is_some_and(|code| code != 0)
                || status.as_deref().is_some_and(|status| {
                    matches!(
                        status.to_ascii_lowercase().as_str(),
                        "failed" | "error" | "cancelled" | "canceled" | "declined" | "rejected"
                    )
                });
            let output_summary = extract_codex_item_output_summary(item);
            let error_text = if failed {
                extract_codex_item_error_text(item)
            } else {
                None
            };
            let end_summary = output_summary
                .or_else(|| error_text.clone())
                .or_else(|| exit_code.map(|code| format!("exit {code}")))
                .or_else(|| start_summary.clone());
            emit_main(
                common,
                make_activity(
                    ActivityPhase::End,
                    tool,
                    end_summary.as_deref().unwrap_or(""),
                ),
                out,
            );
            if failed {
                let message = error_text
                    .or_else(|| end_summary.filter(|summary| !summary.trim().is_empty()))
                    .or_else(|| exit_code.map(|code| format!("exit {code}")))
                    .or_else(|| status.clone().filter(|status| !status.trim().is_empty()))
                    .unwrap_or_else(|| match tool {
                        Some(tool) => format!("{tool} failed"),
                        None => "tool failed".to_string(),
                    });
                if let Some(event) = error_event(&message) {
                    emit_main(common, event, out);
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Gemini / Qwen stream-json
// ---------------------------------------------------------------------------

fn flush_gemini_reply(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    out: &mut Vec<AgentStreamEvent>,
) {
    if state.reply_buffer.is_empty() {
        return;
    }
    let text = std::mem::take(&mut state.reply_buffer);
    if let Some(text) = nonempty_normalized_reply(&text) {
        state.had_reply = true;
        emit_main(common, AgentSessionEventKind::Reply { text }, out);
    }
}

fn emit_gemini_reply(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    text: String,
    out: &mut Vec<AgentStreamEvent>,
) {
    if !state.reply_buffer.is_empty() {
        if text == state.reply_buffer {
            state.reply_buffer.clear();
        } else {
            flush_gemini_reply(common, state, out);
        }
    }
    if let Some(reply) = nonempty_normalized_reply(&text) {
        state.had_reply = true;
        emit_main(common, AgentSessionEventKind::Reply { text: reply }, out);
    }
}

fn gemini_content(value: &Value) -> Option<&Value> {
    value
        .get("content")
        .or_else(|| value.get("message").and_then(|m| m.get("content")))
        .or_else(|| value.get("message").filter(|m| m.is_string()))
        .or_else(|| value.get("text").map(|_| value))
}

fn gemini_content_text(value: &Value) -> Option<String> {
    let content = gemini_content(value)?;
    match content {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(text) = item.as_str() {
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                } else if let Some(text) = get_str(item, &["text"])
                    && !text.is_empty()
                    && matches!(
                        get_str(item, &["type"]),
                        Some("text" | "input_text" | "output_text") | None
                    )
                {
                    parts.push(text.to_string());
                }
            }
            join_text_parts(parts)
        }
        Value::Object(_) => {
            get_nonempty_str(content, &["text", "message", "content"]).map(str::to_string)
        }
        _ => None,
    }
}

fn gemini_tool_name(value: &Value) -> Option<&str> {
    get_nonempty_str(
        value,
        &[
            "tool_name",
            "toolName",
            "name",
            "tool",
            "function_name",
            "functionName",
        ],
    )
    .or_else(|| {
        value
            .get("functionCall")
            .or_else(|| value.get("function_call"))
            .and_then(|call| get_nonempty_str(call, &["name", "tool_name", "toolName"]))
    })
}

fn gemini_tool_args(value: &Value) -> Option<&Value> {
    value
        .get("parameters")
        .or_else(|| value.get("args"))
        .or_else(|| value.get("arguments"))
        .or_else(|| value.get("input"))
        .or_else(|| value.get("tool_input"))
        .or_else(|| {
            value
                .get("functionCall")
                .or_else(|| value.get("function_call"))
                .and_then(|call| call.get("args").or_else(|| call.get("arguments")))
        })
}

fn gemini_tool_id(value: &Value) -> Option<&str> {
    get_nonempty_str(
        value,
        &[
            "tool_id",
            "toolId",
            "tool_use_id",
            "toolUseId",
            "call_id",
            "callId",
            "id",
        ],
    )
}

fn gemini_is_failure(value: &Value) -> bool {
    if get_bool(value, &["is_error", "isError"]).unwrap_or(false) {
        return true;
    }
    if value.get("error").is_some_and(|e| !e.is_null()) {
        return true;
    }
    if get_nonempty_str(value, &["status", "outcome"]).is_some_and(|status| {
        matches!(
            status.to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure" | "cancelled" | "canceled" | "rejected"
        )
    }) {
        return true;
    }
    get_nonempty_str(value, &["subtype"]).is_some_and(|subtype| {
        let subtype = subtype.to_ascii_lowercase();
        subtype.starts_with("error") || subtype.contains("failed")
    })
}

fn process_gemini_like(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let record_type = get_str(value, &["type", "event"]);
    let session_id = get_nonempty_str(
        value,
        &[
            "session_id",
            "sessionId",
            "conversation_id",
            "conversationId",
            "thread_id",
            "threadId",
        ],
    );
    let is_init = matches!(
        record_type.map(str::to_ascii_lowercase).as_deref(),
        Some("init" | "session" | "session_init" | "session/init" | "thread.started")
    ) || (record_type == Some("system")
        && get_str(value, &["subtype"]) == Some("init"));
    if is_init || (!state.metadata_seen && session_id.is_some()) {
        state.metadata_seen = true;
        let cwd = get_nonempty_str(value, &["cwd", "workspace", "working_directory"]);
        update_metadata(common, session_id, cwd, out);
    }

    let lower_type = record_type.map(str::to_ascii_lowercase);
    match lower_type.as_deref() {
        Some("message" | "user" | "prompt" | "user_message") => {
            process_gemini_message(common, state, value, record_type, out);
        }
        Some("assistant" | "assistant_message" | "model") => {
            process_gemini_assistant(common, state, value, out);
        }
        Some(
            "tool_use" | "tool_call" | "toolcall" | "tool_call_request" | "function_call"
            | "functioncall",
        ) => {
            let tool = gemini_tool_name(value);
            let id = gemini_tool_id(value).map(str::to_string);
            if let Some(id) = id.clone()
                && let Some(tool) = tool
                && !state.tools.contains_key(&id)
                && state.tools.len() < MAX_TRACKED_KEYS
            {
                state.tools.insert(id.clone(), tool.to_string());
            }
            let summary = extract_safe_summary(gemini_tool_args(value))
                .or_else(|| get_nonempty_str(value, &["summary"]).map(str::to_string))
                .unwrap_or_default();
            flush_gemini_reply(common, state, out);
            emit_main(
                common,
                make_activity(ActivityPhase::Start, tool, &summary),
                out,
            );
        }
        Some("tool_result" | "tool_response" | "function_response" | "functionresponse") => {
            flush_gemini_reply(common, state, out);
            process_gemini_tool_result(common, state, value, out);
        }
        Some("error" | "turn.failed" | "turn_failed") => {
            flush_gemini_reply(common, state, out);
            let message =
                extract_error_message(value, &[]).unwrap_or_else(|| "agent error".to_string());
            if let Some(event) = error_event(&message) {
                emit_main(common, event, out);
            }
            if common.turn_open {
                emit_main(common, AgentSessionEventKind::TurnDone, out);
            }
        }
        Some("result" | "turn.completed" | "turn_completed" | "done" | "step_finish") => {
            flush_gemini_reply(common, state, out);
            if !state.had_reply
                && let Some(text) =
                    get_str(value, &["result", "text"]).and_then(nonempty_normalized_reply)
            {
                state.had_reply = true;
                emit_main(common, AgentSessionEventKind::Reply { text }, out);
            }
            let failed = gemini_is_failure(value);
            if failed {
                let message = extract_error_message(value, &["status"])
                    .or_else(|| {
                        value
                            .get("result")
                            .and_then(extract_text_from_value)
                            .filter(|text| !text.trim().is_empty())
                    })
                    .unwrap_or_else(|| "agent run failed".to_string());
                if let Some(event) = error_event(&message) {
                    emit_main(common, event, out);
                }
            }
            if common.turn_open {
                emit_main(common, AgentSessionEventKind::TurnDone, out);
            }
            state.had_reply = false;
            if let Some(cwd) = get_nonempty_str(value, &["cwd"]) {
                update_metadata(common, None, Some(cwd), out);
            }
        }
        _ => {
            // Some Gemini/Qwen records omit the type and use message/role
            // directly. Handle those only when a role is present.
            if let Some(role) = get_nonempty_str(value, &["role"]) {
                if role.eq_ignore_ascii_case("user") {
                    process_gemini_message(common, state, value, Some("message"), out);
                } else if role.eq_ignore_ascii_case("assistant")
                    || role.eq_ignore_ascii_case("model")
                {
                    process_gemini_assistant(common, state, value, out);
                }
            }
        }
    }
}

fn process_gemini_message(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    value: &Value,
    _record_type: Option<&str>,
    out: &mut Vec<AgentStreamEvent>,
) {
    let role = get_nonempty_str(value, &["role"]).or_else(|| {
        value
            .get("message")
            .and_then(|message| get_nonempty_str(message, &["role"]))
    });
    if let Some(role) = role
        && !(role.eq_ignore_ascii_case("user") || role.eq_ignore_ascii_case("human"))
    {
        if role.eq_ignore_ascii_case("assistant") || role.eq_ignore_ascii_case("model") {
            process_gemini_assistant(common, state, value, out);
        }
        return;
    }
    // Claude-style tool_result blocks inside user/assistant messages.
    let mut handled_tool_result = false;
    if let Some(items) = gemini_content(value).and_then(Value::as_array) {
        for item in items {
            let item_type = get_str(item, &["type"]).map(str::to_ascii_lowercase);
            if matches!(
                item_type.as_deref(),
                Some("tool_result" | "tool_response" | "function_response" | "functionresponse")
            ) {
                handled_tool_result = true;
                process_gemini_tool_result(common, state, item, out);
            }
        }
    }
    let Some(text) = gemini_content_text(value) else {
        return;
    };
    if handled_tool_result && text.trim().is_empty() {
        return;
    }
    let Some(prompt) = nonempty_normalized_prompt(&text) else {
        return;
    };
    flush_gemini_reply(common, state, out);
    state.had_reply = false;
    emit_main(common, AgentSessionEventKind::Prompt { text: prompt }, out);
}

fn process_gemini_assistant(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    // Content arrays can mix text blocks and tool/function calls.
    if let Some(items) = gemini_content(value).and_then(Value::as_array) {
        let mut text_parts = Vec::new();
        let mut tools = Vec::new();
        for item in items {
            let item_type = get_str(item, &["type"]).map(str::to_ascii_lowercase);
            if matches!(
                item_type.as_deref(),
                Some("tool_use" | "tool_call" | "function_call" | "functioncall")
            ) || item.get("functionCall").is_some()
                || item.get("function_call").is_some()
            {
                tools.push(item);
            } else if let Some(text) = get_str(item, &["text"])
                && !text.is_empty()
                && matches!(
                    item_type.as_deref(),
                    Some("text" | "input_text" | "output_text") | None
                )
            {
                text_parts.push(text.to_string());
            }
        }
        let delta = get_bool(value, &["delta"]).unwrap_or(false);
        if let Some(text) = join_text_parts(text_parts) {
            if delta {
                state.reply_buffer.push_str(&text);
            } else {
                emit_gemini_reply(common, state, text, out);
            }
        }
        for tool in tools {
            flush_gemini_reply(common, state, out);
            let name = gemini_tool_name(tool);
            let id = gemini_tool_id(tool).map(str::to_string);
            if let Some(id) = id.clone()
                && let Some(name) = name
                && !state.tools.contains_key(&id)
                && state.tools.len() < MAX_TRACKED_KEYS
            {
                state.tools.insert(id, name.to_string());
            }
            let summary = extract_safe_summary(gemini_tool_args(tool))
                .or_else(|| get_nonempty_str(tool, &["summary"]).map(str::to_string))
                .unwrap_or_default();
            emit_main(
                common,
                make_activity(ActivityPhase::Start, name, &summary),
                out,
            );
        }
        return;
    }
    let Some(text) = gemini_content_text(value) else {
        return;
    };
    let delta = get_bool(value, &["delta"]).unwrap_or(false);
    if delta {
        state.reply_buffer.push_str(&text);
    } else {
        emit_gemini_reply(common, state, text, out);
    }
}

fn process_gemini_tool_result(
    common: &mut CommonState,
    state: &mut GeminiLikeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let id = gemini_tool_id(value).map(str::to_string);
    let tool = gemini_tool_name(value)
        .map(str::to_string)
        .or_else(|| id.as_ref().and_then(|id| state.tools.remove(id)));
    let failed = gemini_is_failure(value);
    let output_text = get_nonempty_str(value, &["summary", "output", "result"])
        .map(str::to_string)
        .or_else(|| {
            value
                .get("content")
                .or_else(|| value.get("response"))
                .or_else(|| value.get("result"))
                .or_else(|| value.get("output"))
                .and_then(extract_text_from_value)
        })
        .or_else(|| extract_error_message(value, &[]));
    emit_main(
        common,
        make_activity(
            ActivityPhase::End,
            tool.as_deref(),
            output_text.as_deref().unwrap_or(""),
        ),
        out,
    );
    if failed {
        let message = extract_error_message(value, &[])
            .or_else(|| output_text.clone())
            .unwrap_or_else(|| match tool.as_deref() {
                Some(tool) => format!("{tool} failed"),
                None => "tool failed".to_string(),
            });
        if let Some(event) = error_event(&message) {
            emit_main(common, event, out);
        }
    }
}

// ---------------------------------------------------------------------------
// OpenCode run --format json
// ---------------------------------------------------------------------------

fn opencode_part(value: &Value) -> &Value {
    value.get("part").unwrap_or(value)
}

fn process_opencode(
    common: &mut CommonState,
    state: &mut OpenCodeState,
    value: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let record_type = get_str(value, &["type", "event"]);
    let part = opencode_part(value);
    let session_id = get_nonempty_str(
        value,
        &["sessionID", "sessionId", "session_id", "thread_id"],
    )
    .or_else(|| get_nonempty_str(part, &["sessionID", "sessionId", "session_id"]));
    let is_init = record_type.is_some_and(|t| {
        matches!(
            t.to_ascii_lowercase().as_str(),
            "init" | "session" | "session.created" | "session_start"
        )
    });
    if is_init || (!state.metadata_seen && session_id.is_some()) {
        state.metadata_seen = true;
        update_metadata(
            common,
            session_id,
            get_nonempty_str(value, &["cwd"]).or_else(|| get_nonempty_str(part, &["cwd"])),
            out,
        );
    }

    let part_type = get_str(part, &["type"]).map(str::to_ascii_lowercase);
    let record_lower = record_type.map(str::to_ascii_lowercase);
    let kind = record_lower.clone().or(part_type.clone());

    match kind.as_deref() {
        Some("text") => {
            let text =
                get_nonempty_str(part, &["text"]).or_else(|| get_nonempty_str(value, &["text"]));
            if let Some(text) = text.and_then(nonempty_normalized_reply) {
                emit_main(common, AgentSessionEventKind::Reply { text }, out);
            }
        }
        Some(
            "reasoning" | "step_start" | "step-start" | "step_finish" | "step-finish" | "file"
            | "patch" | "snapshot",
        ) => {
            // Non-user-visible or structural events.
        }
        Some("user" | "prompt" | "message.user") => {
            if let Some(text) =
                opencode_text(value, part).and_then(|t| nonempty_normalized_prompt(&t))
            {
                emit_main(common, AgentSessionEventKind::Prompt { text }, out);
            }
        }
        Some("tool" | "tool_use" | "tool-call" | "tool_call") => {
            process_opencode_tool(common, state, part, value, out);
        }
        Some("error") => {
            let message =
                opencode_error_message(value, part).unwrap_or_else(|| "opencode error".to_string());
            if let Some(event) = error_event(&message) {
                emit_main(common, event, out);
            }
        }
        Some("result" | "done" | "complete" | "completed" | "finish") => {
            flush_opencode_tools(common, state, out);
            emit_main(common, AgentSessionEventKind::TurnDone, out);
        }
        _ => {
            if part_type.as_deref() == Some("text")
                && let Some(text) =
                    get_nonempty_str(part, &["text"]).and_then(nonempty_normalized_reply)
            {
                emit_main(common, AgentSessionEventKind::Reply { text }, out);
            }
        }
    }
}

fn opencode_error_message(value: &Value, part: &Value) -> Option<String> {
    for source in [value, part] {
        if let Some(error) = source.get("error") {
            if let Some(text) = error.as_str().filter(|s| !s.trim().is_empty()) {
                return Some(text.to_string());
            }
            if let Some(text) = get_nonempty_str(error, &["message"]) {
                return Some(text.to_string());
            }
            if let Some(text) = error
                .get("data")
                .and_then(|data| get_nonempty_str(data, &["message", "detail"]))
            {
                return Some(text.to_string());
            }
            if let Some(text) = get_nonempty_str(error, &["name"]) {
                return Some(text.to_string());
            }
        }
        if let Some(text) = extract_error_message(source, &[]) {
            return Some(text);
        }
    }
    None
}

fn opencode_text(value: &Value, part: &Value) -> Option<String> {
    get_nonempty_str(part, &["text", "content"])
        .map(str::to_string)
        .or_else(|| get_nonempty_str(value, &["text", "content"]).map(str::to_string))
}

fn process_opencode_tool(
    common: &mut CommonState,
    state: &mut OpenCodeState,
    part: &Value,
    top: &Value,
    out: &mut Vec<AgentStreamEvent>,
) {
    let state_obj = part.get("state").unwrap_or(part);
    let tool = get_nonempty_str(part, &["tool", "tool_name", "name"])
        .or_else(|| get_nonempty_str(top, &["tool", "tool_name", "name"]))
        .unwrap_or("tool")
        .to_string();
    let call_id = get_nonempty_str(
        part,
        &["callID", "callId", "call_id", "id", "tool_id", "toolId"],
    )
    .or_else(|| get_nonempty_str(top, &["callID", "callId", "call_id", "tool_id", "toolId"]))
    .map(str::to_string);
    let status = get_nonempty_str(state_obj, &["status"])
        .or_else(|| get_nonempty_str(part, &["status"]))
        .unwrap_or("")
        .to_ascii_lowercase();
    let failed = matches!(
        status.as_str(),
        "error"
            | "failed"
            | "failure"
            | "cancelled"
            | "canceled"
            | "declined"
            | "denied"
            | "rejected"
    ) || get_bool(state_obj, &["is_error", "isError"]).unwrap_or(false)
        || state_obj.get("error").is_some_and(|e| !e.is_null());
    let running = matches!(
        status.as_str(),
        "pending" | "running" | "in_progress" | "started" | ""
    );
    let input = state_obj
        .get("input")
        .or_else(|| state_obj.get("args"))
        .or_else(|| part.get("input"))
        .or_else(|| part.get("args"))
        .or_else(|| state_obj.get("title").map(|_| state_obj));
    let start_summary = extract_safe_summary(input).unwrap_or_default();

    // A completed/failed state that arrives first still gets a start/end pair
    // so timelines stay coherent.
    let key = call_id.clone().unwrap_or_else(|| tool.clone());
    let first_seen = !state.started.contains(&key);
    if first_seen {
        if state.started.len() < MAX_TRACKED_KEYS {
            state.started.insert(key.clone());
        }
        emit_main(
            common,
            make_activity(ActivityPhase::Start, Some(&tool), &start_summary),
            out,
        );
    }

    if !running {
        if !state.completed.contains(&key) {
            if state.completed.len() < MAX_TRACKED_KEYS {
                state.completed.insert(key.clone());
            }
            let output_text = state_obj
                .get("output")
                .and_then(extract_text_from_value)
                .or_else(|| state_obj.get("error").and_then(extract_text_from_value))
                .or_else(|| get_nonempty_str(state_obj, &["summary", "title"]).map(str::to_string));
            emit_main(
                common,
                make_activity(
                    ActivityPhase::End,
                    Some(&tool),
                    output_text.as_deref().unwrap_or(""),
                ),
                out,
            );
            if failed {
                let message = state_obj
                    .get("error")
                    .and_then(extract_text_from_value)
                    .or_else(|| {
                        get_nonempty_str(state_obj, &["error", "message"]).map(str::to_string)
                    })
                    .or_else(|| output_text.clone())
                    .unwrap_or_else(|| format!("{tool} failed"));
                if let Some(event) = error_event(&message) {
                    emit_main(common, event, out);
                }
            }
        }
        let _ = call_id;
    }
}

fn flush_opencode_tools(
    common: &mut CommonState,
    state: &mut OpenCodeState,
    out: &mut Vec<AgentStreamEvent>,
) {
    state.started.clear();
    state.completed.clear();
    let _ = common;
    let _ = out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::{
        MAX_AGENT_SESSION_PROMPT_BYTES, MAX_AGENT_SESSION_REPLY_BYTES,
        MAX_AGENT_SESSION_SUMMARY_BYTES, MAX_AGENT_SESSION_TOOL_CHARS,
    };

    const PI_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/pi.jsonl");
    const CLAUDE_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/claude.jsonl");
    const CLAUDE_HOOKS_FIXTURE: &str =
        include_str!("../../tests/fixtures/agent_stream/claude_hooks.jsonl");
    const CLAUDE_SUBAGENT_FIXTURE: &str =
        include_str!("../../tests/fixtures/agent_stream/claude_subagent.jsonl");
    const CLAUDE_BACKGROUND_FIXTURE: &str =
        include_str!("../../tests/fixtures/agent_stream/claude_subagent_background.jsonl");
    const CODEX_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/codex.jsonl");
    const GEMINI_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/gemini.jsonl");
    const QWEN_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/qwen.jsonl");
    const OPENCODE_FIXTURE: &str = include_str!("../../tests/fixtures/agent_stream/opencode.jsonl");

    fn replay(
        adapter: &mut AgentStreamAdapter,
        data: &[u8],
        chunk_size: usize,
    ) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        for chunk in data.chunks(chunk_size.max(1)) {
            events.extend(adapter.feed(chunk));
        }
        events
    }

    fn replay_with_finish(
        adapter: &mut AgentStreamAdapter,
        data: &[u8],
        chunk_size: usize,
        outcome: SessionOutcome,
    ) -> Vec<AgentStreamEvent> {
        let mut events = replay(adapter, data, chunk_size);
        events.extend(adapter.finish_with_outcome(outcome));
        events
    }

    fn main_events(events: &[AgentStreamEvent]) -> Vec<AgentSessionEventKind> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::Event {
                    target: AgentStreamTarget::Main,
                    kind,
                } => Some(kind.clone()),
                _ => None,
            })
            .collect()
    }

    fn subagent_events(events: &[AgentStreamEvent], agent_id: &str) -> Vec<AgentSessionEventKind> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::Event {
                    target: AgentStreamTarget::Subagent { agent_id: id },
                    kind,
                } if id == agent_id => Some(kind.clone()),
                _ => None,
            })
            .collect()
    }

    fn prompt(text: &str) -> AgentSessionEventKind {
        AgentSessionEventKind::Prompt {
            text: text.to_string(),
        }
    }

    fn reply(text: &str) -> AgentSessionEventKind {
        AgentSessionEventKind::Reply {
            text: text.to_string(),
        }
    }

    fn activity(phase: ActivityPhase, tool: &str, summary: &str) -> AgentSessionEventKind {
        AgentSessionEventKind::Activity {
            phase,
            tool: Some(tool.to_string()),
            summary: summary.to_string(),
            call: None,
        }
    }

    #[test]
    fn pi_fixture_replays_mapping_and_is_chunk_split_invariant() {
        let expected = vec![
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("pi-session-001".to_string()),
                cwd: Some("/workspace/demo".to_string()),
            }),
            AgentStreamEvent::main(prompt("修复 parser 🚀\nand run tests")),
            AgentStreamEvent::main(activity(ActivityPhase::Start, "bash", "cargo test")),
            AgentStreamEvent::main(activity(ActivityPhase::End, "bash", "")),
            AgentStreamEvent::main(activity(
                ActivityPhase::Start,
                "read",
                "/workspace/demo/src/parser.rs",
            )),
            AgentStreamEvent::main(activity(ActivityPhase::End, "read", "No such file")),
            AgentStreamEvent::main(AgentSessionEventKind::Error {
                message: "No such file".to_string(),
            }),
            AgentStreamEvent::main(reply("All tests pass.")),
            AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
        ];

        let mut whole = AgentStreamAdapter::pi();
        let mut events = replay(&mut whole, PI_FIXTURE.as_bytes(), PI_FIXTURE.len());
        assert_eq!(events, expected);
        events.extend(whole.finish_with_exit_code(Some(0)));
        assert_eq!(
            events.last(),
            Some(&AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }))
        );
        // Turn was already closed by agent_settled; no extra TurnDone.
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == AgentStreamEvent::main(AgentSessionEventKind::TurnDone))
                .count(),
            1
        );

        for chunk_size in [1, 2, 3, 7, 17, 64, 113] {
            let mut adapter = AgentStreamAdapter::pi();
            let mut split_events = replay(&mut adapter, PI_FIXTURE.as_bytes(), chunk_size);
            assert_eq!(split_events, expected, "chunk size {chunk_size}");
            split_events.extend(adapter.finish_with_exit_code(Some(0)));
            assert_eq!(&split_events[..expected.len()], expected.as_slice());
        }

        // Feeding consumes a copy; the caller's stdout bytes are untouched.
        let stdout = PI_FIXTURE.as_bytes().to_vec();
        let original = stdout.clone();
        let mut adapter = AgentStreamAdapter::pi();
        let fresh = adapter.feed(&stdout);
        assert_eq!(stdout, original);
        assert!(!fresh.is_empty());
    }

    #[test]
    fn claude_fixture_replays_tools_result_and_turn_done() {
        let expected = vec![
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("claude-session-001".to_string()),
                cwd: Some("/workspace/demo".to_string()),
            }),
            AgentStreamEvent::main(prompt("List the workspace")),
            AgentStreamEvent::main(activity(ActivityPhase::Start, "Bash", "ls")),
            AgentStreamEvent::main(activity(ActivityPhase::End, "Bash", "README.md")),
            AgentStreamEvent::main(reply("Listed the workspace.")),
            AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        ];
        for chunk_size in [1, 5, 19, 64, CLAUDE_FIXTURE.len()] {
            let mut adapter = AgentStreamAdapter::claude();
            let events = replay_with_finish(
                &mut adapter,
                CLAUDE_FIXTURE.as_bytes(),
                chunk_size,
                SessionOutcome::Succeeded,
            );
            assert_eq!(events, expected, "chunk size {chunk_size}");
        }
    }

    #[test]
    fn claude_hooks_fixture_maps_subagents_permissions_and_dedups_prompt() {
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay_with_finish(
            &mut adapter,
            CLAUDE_HOOKS_FIXTURE.as_bytes(),
            3,
            SessionOutcome::Succeeded,
        );

        let mut metadata_count = 0;
        let mut subagent_start = None;
        let mut subagent_stop = None;
        for event in &events {
            match event {
                AgentStreamEvent::Metadata(metadata) => {
                    metadata_count += 1;
                    assert_eq!(metadata.external_id.as_deref(), Some("claude-hook-001"));
                    assert_eq!(metadata.cwd.as_deref(), Some("/workspace/demo"));
                }
                AgentStreamEvent::SubagentStart {
                    session_id,
                    agent_id,
                    agent_type,
                    cwd,
                } => {
                    assert_eq!(session_id.as_deref(), Some("claude-hook-001"));
                    assert_eq!(agent_id, "agent-001");
                    assert_eq!(agent_type.as_deref(), Some("Explore"));
                    assert_eq!(cwd.as_deref(), Some("/workspace/demo"));
                    subagent_start = Some(event.clone());
                }
                AgentStreamEvent::SubagentStop { agent_id, outcome } => {
                    assert_eq!(agent_id, "agent-001");
                    assert_eq!(*outcome, SessionOutcome::Unknown);
                    subagent_stop = Some(event.clone());
                }
                _ => {}
            }
        }
        assert_eq!(metadata_count, 1);
        assert!(subagent_start.is_some());
        assert!(subagent_stop.is_some());

        assert_eq!(
            main_events(&events),
            vec![
                prompt("Use a subagent"),
                reply("Done."),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded
                },
            ]
        );
        assert_eq!(
            subagent_events(&events, "agent-001"),
            vec![
                activity(ActivityPhase::Start, "Read", "/workspace/demo/src/lib.rs"),
                activity(ActivityPhase::End, "Read", "pub fn demo() {}"),
                reply("Subagent reply"),
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Bash: rm -rf /workspace/demo/old".to_string()),
                    request_id: Some("toolu_child_2".to_string()),
                },
            ]
        );

        // CLAUDE_PID is tolerated but never leaks into identity or events.
        let debug = format!("{events:?}");
        assert!(!debug.contains("4004004004"));
        assert!(!debug.contains("do-not-copy"));
        assert!(!debug.contains("ignored sidechain without id"));
    }

    #[test]
    fn claude_result_error_and_sidechain_without_id_are_handled() {
        let records = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"c-err\",\"cwd\":\"/workspace/demo\"}\n",
            "{\"type\":\"assistant\",\"isSidechain\":true,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"drop me\"}]},\"session_id\":\"c-err\"}\n",
            "{\"type\":\"result\",\"subtype\":\"error_max_turns\",\"is_error\":true,\"session_id\":\"c-err\"}\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let mut events = replay(&mut adapter, records.as_bytes(), 7);
        events.extend(adapter.finish_with_exit_code(Some(1)));
        assert_eq!(
            main_events(&events),
            vec![
                AgentSessionEventKind::Error {
                    message: "error_max_turns".to_string()
                },
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed
                },
            ]
        );
        assert!(
            !events
                .iter()
                .any(|event| format!("{event:?}").contains("drop me"))
        );
    }

    #[test]
    fn claude_sidechain_tools_route_by_agent_and_tool_map_and_result_does_not_duplicate_reply() {
        let records = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"c-side\",\"cwd\":\"/workspace/demo\"}\n",
            "{\"type\":\"assistant\",\"isSidechain\":true,\"agent_id\":\"sub-1\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_side\",\"name\":\"Read\",\"input\":{\"file_path\":\"/workspace/demo/a.rs\"}}]},\"session_id\":\"c-side\"}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_side\",\"is_error\":true,\"content\":\"denied\"}]},\"session_id\":\"c-side\"}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"explain\"},\"session_id\":\"c-side\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Final answer\"}]},\"session_id\":\"c-side\"}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Final answer\",\"session_id\":\"c-side\"}\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay_with_finish(
            &mut adapter,
            records.as_bytes(),
            5,
            SessionOutcome::Succeeded,
        );
        assert_eq!(
            subagent_events(&events, "sub-1"),
            vec![
                activity(ActivityPhase::Start, "Read", "/workspace/demo/a.rs"),
                activity(ActivityPhase::End, "Read", "denied"),
                AgentSessionEventKind::Error {
                    message: "denied".to_string()
                },
            ]
        );
        assert_eq!(
            main_events(&events),
            vec![
                prompt("explain"),
                reply("Final answer"),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded
                },
            ]
        );
    }

    /// What Claude 2.1.358 wrote, with `take_out` left out of every record.
    fn claude_run(fixture: &str, take_out: &[&str]) -> Vec<AgentStreamEvent> {
        let mut stream = String::new();
        for line in fixture.lines() {
            let mut record: Value = serde_json::from_str(line).unwrap();
            let fields = record.as_object_mut().unwrap();
            fields.retain(|field, _| !take_out.contains(&field.as_str()));
            stream += &format!("{record}\n");
        }
        let mut adapter = AgentStreamAdapter::claude();
        replay_with_finish(
            &mut adapter,
            stream.as_bytes(),
            11,
            SessionOutcome::Succeeded,
        )
    }

    #[test]
    fn claude_subagent_records_are_not_the_main_sessions() {
        let of_the_subagent = vec![
            prompt("Run: echo from-the-subagent"),
            activity(ActivityPhase::Start, "Bash", "echo from-the-subagent"),
            activity(ActivityPhase::End, "Bash", "from-the-subagent"),
        ];
        let done = "Done. The subagent ran `echo from-the-subagent` with Bash, \
                    and it printed `from-the-subagent`.";
        let of_the_main = vec![
            activity(ActivityPhase::Start, "Agent", ""),
            activity(
                ActivityPhase::End,
                "Agent",
                "The command `echo from-the-subagent` produced this output: from-the-subagent",
            ),
            reply(done),
            AgentSessionEventKind::TurnDone,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            },
        ];
        // As they are, with one of the two ways to tell, and with the other.
        for take_out in [&[][..], &["parent_tool_use_id"], &["agent_id"]] {
            let events = claude_run(CLAUDE_SUBAGENT_FIXTURE, take_out);
            assert_eq!(main_events(&events), of_the_main, "{take_out:?}");
            let subagent = subagent_events(&events, "agent-1");
            assert_eq!(subagent, of_the_subagent, "{take_out:?}");
        }

        // Whose they are is not known, but whose they are not is.
        let unknown: String = CLAUDE_SUBAGENT_FIXTURE
            .lines()
            .filter(|line| !line.contains("task_started"))
            .flat_map(|line| [line, "\n"])
            .collect();
        let events = claude_run(&unknown, &["agent_id"]);
        assert_eq!(main_events(&events), of_the_main);
        assert_eq!(subagent_events(&events, "agent-1"), vec![]);
    }

    /// Claude goes on once a subagent in the background is done, by itself, and
    /// says how both of its turns ended only at the end of the run.
    #[test]
    fn claude_run_with_two_inits_and_two_results_says_everything_once() {
        let started = "I've started the subagent to run `echo from-the-subagent` with Bash. \
                       It's running in the background, so I'll report its output when it finishes.";
        let done = "The subagent reported that the command printed `from-the-subagent`. Done.";
        for take_out in [&[][..], &["agent_id"]] {
            let events = claude_run(CLAUDE_BACKGROUND_FIXTURE, take_out);
            assert_eq!(
                main_events(&events),
                vec![
                    activity(ActivityPhase::Start, "Agent", ""),
                    activity(
                        ActivityPhase::End,
                        "Agent",
                        "Async agent launched successfully.",
                    ),
                    reply(started),
                    reply(done),
                    AgentSessionEventKind::TurnDone,
                    AgentSessionEventKind::TurnDone,
                    AgentSessionEventKind::End {
                        outcome: SessionOutcome::Succeeded
                    },
                ],
                "{take_out:?}"
            );
            assert_eq!(
                subagent_events(&events, "agent-1"),
                vec![
                    activity(ActivityPhase::Start, "Bash", "echo from-the-subagent"),
                    activity(ActivityPhase::End, "Bash", "from-the-subagent"),
                    reply("The command printed `from-the-subagent`."),
                ],
                "{take_out:?}"
            );
        }
    }

    #[test]
    fn claude_result_that_repeats_the_reply_to_an_earlier_prompt_is_a_reply() {
        let records = concat!(
            r#"{"type":"user","message":{"content":"one"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Yes."}]}}"#,
            "\n",
            r#"{"type":"result","result":"Yes."}"#,
            "\n",
            r#"{"type":"user","message":{"content":"two"}}"#,
            "\n",
            r#"{"type":"result","result":"Yes."}"#,
            "\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay(&mut adapter, records.as_bytes(), 9);
        assert_eq!(
            main_events(&events),
            vec![
                prompt("one"),
                reply("Yes."),
                AgentSessionEventKind::TurnDone,
                prompt("two"),
                reply("Yes."),
                AgentSessionEventKind::TurnDone,
            ]
        );
    }

    #[test]
    fn claude_result_that_repeats_an_earlier_result_is_not_another_reply() {
        let records = concat!(
            r#"{"type":"result","result":"Yes."}"#,
            "\n",
            r#"{"type":"result","result":"Yes."}"#,
            "\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay(&mut adapter, records.as_bytes(), 9);
        assert_eq!(
            main_events(&events),
            vec![
                reply("Yes."),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::TurnDone,
            ]
        );
    }

    #[test]
    fn claude_result_that_comes_from_a_tool_use_does_not_end_the_main_turn() {
        // The subagent of the first is known, that of the second is not.
        let records = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"tool-1","name":"Agent","input":{}}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"task_started","tool_use_id":"tool-1","task_id":"agent-1"}"#,
            "\n",
            r#"{"type":"result","parent_tool_use_id":"tool-1","result":"Theirs."}"#,
            "\n",
            r#"{"type":"result","parent_tool_use_id":"tool-2","is_error":true,"result":"Theirs."}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"ok"}]}}"#,
            "\n",
            r#"{"type":"result","parent_tool_use_id":null,"result":"Ours."}"#,
            "\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay(&mut adapter, records.as_bytes(), 9);
        assert_eq!(
            main_events(&events),
            vec![
                activity(ActivityPhase::Start, "Agent", ""),
                activity(ActivityPhase::End, "Agent", "ok"),
                reply("Ours."),
                AgentSessionEventKind::TurnDone,
            ]
        );
        assert_eq!(subagent_events(&events, "agent-1"), vec![]);
    }

    #[test]
    fn codex_fixture_replays_items_errors_and_exit_outcome() {
        let mut adapter = AgentStreamAdapter::codex();
        let events = replay_with_finish(
            &mut adapter,
            CODEX_FIXTURE.as_bytes(),
            4,
            SessionOutcome::Succeeded,
        );
        assert_eq!(
            events,
            vec![
                AgentStreamEvent::Metadata(AgentStreamMetadata {
                    external_id: Some("thread-001".to_string()),
                    cwd: None,
                }),
                AgentStreamEvent::main(activity(
                    ActivityPhase::Start,
                    "command_execution",
                    "bash -lc cargo test",
                )),
                AgentStreamEvent::main(activity(
                    ActivityPhase::End,
                    "command_execution",
                    "test result: ok. 3 passed",
                )),
                AgentStreamEvent::main(activity(
                    ActivityPhase::Start,
                    "file_change",
                    "/workspace/demo/src/lib.rs",
                )),
                AgentStreamEvent::main(activity(
                    ActivityPhase::End,
                    "file_change",
                    "/workspace/demo/src/lib.rs",
                )),
                AgentStreamEvent::main(activity(ActivityPhase::Start, "search", "")),
                AgentStreamEvent::main(activity(ActivityPhase::End, "search", "found 2 matches",)),
                AgentStreamEvent::main(activity(
                    ActivityPhase::Start,
                    "command_execution",
                    "false",
                )),
                AgentStreamEvent::main(activity(
                    ActivityPhase::End,
                    "command_execution",
                    "command failed",
                )),
                AgentStreamEvent::main(AgentSessionEventKind::Error {
                    message: "command failed".to_string(),
                }),
                AgentStreamEvent::main(reply("Everything is done.")),
                AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
                AgentStreamEvent::main(AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded,
                }),
            ]
        );

        let records = concat!(
            "{\"type\":\"thread.started\",\"thread_id\":\"thread-err\"}\n",
            "{\"type\":\"turn.started\"}\n",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"rate limited\"}}\n",
        );
        let mut adapter = AgentStreamAdapter::codex();
        let mut events = replay(&mut adapter, records.as_bytes(), 5);
        events.extend(adapter.finish_with_exit_code(Some(2)));
        assert_eq!(
            main_events(&events),
            vec![
                AgentSessionEventKind::Error {
                    message: "rate limited".to_string()
                },
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed
                },
            ]
        );
    }

    #[test]
    fn framing_ignores_bad_unknown_and_oversized_lines_and_flushes_final_line() {
        let mut line =
            String::from("{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"");
        line.push_str(&"a".repeat(MAX_AGENT_STREAM_LINE_BYTES));
        line.push_str("\"}}\n");

        let valid_tail = "{\"type\":\"agent_settled\"}\n";
        let final_line =
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":\"tail\"}}";
        let mut stream = Vec::new();
        stream.extend_from_slice(b"\nnot-json\n{\"type\":\"unknown\"}\n");
        stream.extend_from_slice(line.as_bytes());
        stream.extend_from_slice(b"\xff\xfe not utf8\n");
        stream.extend_from_slice(valid_tail.as_bytes());
        stream.extend_from_slice(final_line.as_bytes());

        let mut adapter = AgentStreamAdapter::pi();
        let mut chunks = Vec::new();
        for chunk in stream.chunks(101) {
            chunks.extend(adapter.feed(chunk));
        }
        assert_eq!(main_events(&chunks), vec![AgentSessionEventKind::TurnDone]);
        // Feeding did not allocate an unbounded line buffer or drain the tail.
        assert!(!adapter.framer.is_discarding());
        assert!(adapter.framer.buffered_len() <= MAX_AGENT_STREAM_LINE_BYTES);

        let finish = adapter.finish();
        assert_eq!(
            main_events(&finish),
            vec![
                reply("tail"),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Unknown
                },
            ]
        );
    }

    #[test]
    fn exact_line_cap_is_accepted_and_one_over_is_dropped() {
        let payload = "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"";
        let suffix = "\"}}\n";
        let fill = MAX_AGENT_STREAM_LINE_BYTES - payload.len() - (suffix.len() - 1);
        let mut exact = String::from(payload);
        exact.push_str(&"x".repeat(fill));
        exact.push_str(suffix);

        let mut adapter = AgentStreamAdapter::pi();
        let events = replay(&mut adapter, exact.as_bytes(), 13);
        assert_eq!(main_events(&events).len(), 1);
        assert!(matches!(
            main_events(&events)[0],
            AgentSessionEventKind::Prompt { .. }
        ));

        let mut over = String::from(payload);
        over.push_str(&"x".repeat(fill + 1));
        over.push_str(suffix);
        let mut adapter = AgentStreamAdapter::pi();
        let events = replay(&mut adapter, over.as_bytes(), 13);
        assert!(main_events(&events).is_empty());
    }

    #[test]
    fn caps_privacy_and_tool_argument_allowlist_are_enforced() {
        let long_prompt = format!("😀{}", "p".repeat(MAX_AGENT_SESSION_PROMPT_BYTES));
        let long_reply = format!("😀{}", "r".repeat(MAX_AGENT_SESSION_REPLY_BYTES));
        let long_tool = format!("{}{}", "t".repeat(MAX_AGENT_SESSION_TOOL_CHARS), "extra");
        let long_summary = format!("😀{}", "s".repeat(MAX_AGENT_SESSION_SUMMARY_BYTES + 40));
        let records = [
            serde_json::json!({
                "type": "message_end",
                "message": {"role": "user", "content": [{"type": "text", "text": long_prompt}]}
            }),
            serde_json::json!({
                "type": "message_end",
                "message": {"role": "assistant", "content": [{"type": "text", "text": long_reply}]}
            }),
            serde_json::json!({
                "type": "tool_execution_start",
                "toolName": long_tool,
                "args": {"command": long_summary, "secret": "do-not-copy"}
            }),
            serde_json::json!({
                "type": "tool_execution_end",
                "toolName": "bash",
                "isError": true,
                "error": long_summary.clone(),
            }),
        ];
        let mut stream = String::new();
        for record in records {
            stream.push_str(&record.to_string());
            stream.push('\n');
        }
        let mut adapter = AgentStreamAdapter::pi();
        let events = replay(&mut adapter, stream.as_bytes(), 11);
        let kinds = main_events(&events);
        let AgentSessionEventKind::Prompt { text } = &kinds[0] else {
            panic!("expected prompt");
        };
        assert!(text.len() <= MAX_AGENT_SESSION_PROMPT_BYTES);
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        let AgentSessionEventKind::Reply { text } = &kinds[1] else {
            panic!("expected reply");
        };
        assert!(text.len() <= MAX_AGENT_SESSION_REPLY_BYTES);
        let AgentSessionEventKind::Activity {
            tool: Some(tool),
            summary,
            ..
        } = &kinds[2]
        else {
            panic!("expected activity");
        };
        assert!(tool.chars().count() <= MAX_AGENT_SESSION_TOOL_CHARS);
        assert!(summary.len() <= MAX_AGENT_SESSION_SUMMARY_BYTES);
        let AgentSessionEventKind::Error { message } = &kinds[4] else {
            panic!("expected error");
        };
        assert!(message.len() <= MAX_AGENT_SESSION_SUMMARY_BYTES);
        let debug = format!("{events:?}");
        assert!(!debug.contains("do-not-copy"));
    }

    #[test]
    fn pi_optional_ui_prompt_and_tool_approval_map_to_waiting() {
        let records = concat!(
            "{\"type\":\"ui_prompt_start\",\"kind\":\"confirm\",\"summary\":\"Allow Bash?\",\"request_id\":\"r1\"}\n",
            "{\"type\":\"tool_approval_requested\",\"toolName\":\"Bash\",\"args\":{\"command\":\"ls\"},\"toolCallId\":\"c1\"}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"go\"}}\n",
        );
        let mut adapter = AgentStreamAdapter::pi();
        let events = replay(&mut adapter, records.as_bytes(), 9);
        assert_eq!(
            main_events(&events),
            vec![
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Allow Bash?".to_string()),
                    request_id: Some("r1".to_string()),
                },
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Bash: ls".to_string()),
                    request_id: Some("c1".to_string()),
                },
                prompt("go"),
            ]
        );
    }

    #[test]
    fn exit_outcomes_map_code_signal_and_missing_status() {
        assert_eq!(outcome_from_exit_code(Some(0)), SessionOutcome::Succeeded);
        assert_eq!(outcome_from_exit_code(Some(1)), SessionOutcome::Failed);
        assert_eq!(outcome_from_exit_code(None), SessionOutcome::Unknown);
        assert_eq!(
            AgentStreamExit::Signaled(15).outcome(),
            SessionOutcome::Cancelled
        );
        assert_eq!(
            AgentStreamExit::Exited(0).outcome(),
            SessionOutcome::Succeeded
        );
        assert_eq!(AgentStreamExit::Unknown.outcome(), SessionOutcome::Unknown);

        // Open turn -> TurnDone then End; no open turn -> End only.
        let mut adapter = AgentStreamAdapter::pi();
        let events = replay(
            &mut adapter,
            b"{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
            100,
        );
        assert_eq!(events.len(), 1);
        let finish = adapter.finish_with_exit(AgentStreamExit::Signaled(9));
        assert_eq!(
            main_events(&finish),
            vec![
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Cancelled
                }
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_exit_status_maps_code_and_signal() {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(
            outcome_from_exit_status(ExitStatus::from_raw(0)),
            SessionOutcome::Succeeded
        );
        assert_eq!(
            outcome_from_exit_status(ExitStatus::from_raw(1 << 8)),
            SessionOutcome::Failed
        );
        assert_eq!(
            outcome_from_exit_status(ExitStatus::from_raw(15)),
            SessionOutcome::Cancelled
        );
    }

    #[test]
    fn crlf_and_unterminated_final_line_are_parsed() {
        let records = concat!(
            "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"crlf\"}}\r\n",
            "{\"type\":\"agent_settled\"}\r\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":\"tail\"}}"
        );
        let mut adapter = AgentStreamAdapter::pi();
        let events = replay_with_finish(
            &mut adapter,
            records.as_bytes(),
            7,
            SessionOutcome::Succeeded,
        );
        assert_eq!(
            main_events(&events),
            vec![
                prompt("crlf"),
                AgentSessionEventKind::TurnDone,
                reply("tail"),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded
                },
            ]
        );
    }

    #[test]
    fn overlong_unterminated_stream_is_drained_and_later_lines_still_parse() {
        let mut stream = vec![b'x'; MAX_AGENT_STREAM_LINE_BYTES + 100];
        // No newline: the framer is discarding, with a bounded buffer.
        let mut adapter = AgentStreamAdapter::pi();
        let first = replay(&mut adapter, &stream, 4096);
        assert!(first.is_empty());
        assert!(adapter.framer.is_discarding());
        assert!(adapter.framer.buffered_len() <= MAX_AGENT_STREAM_LINE_BYTES);
        stream.clear();
        stream.extend_from_slice(b"\n{\"type\":\"agent_settled\"}\n");
        assert_eq!(
            main_events(&replay(&mut adapter, &stream, 3)),
            vec![AgentSessionEventKind::TurnDone]
        );
        assert!(!adapter.framer.is_discarding());

        // A huge final line with no LF at all never reaches the parser.
        let mut adapter = AgentStreamAdapter::claude();
        let huge = vec![b'z'; MAX_AGENT_STREAM_LINE_BYTES * 2];
        assert!(replay(&mut adapter, &huge, 8191).is_empty());
        assert!(adapter.finish().iter().all(|event| !matches!(
            event,
            AgentStreamEvent::Event {
                kind: AgentSessionEventKind::Prompt { .. } | AgentSessionEventKind::Reply { .. },
                ..
            }
        )));
    }

    #[test]
    fn non_object_json_and_abnormal_field_types_are_ignored() {
        let records = concat!(
            "[]\n42\n\"text\"\nnull\ntrue\n",
            "{\"type\":42,\"hook_event_name\":false}\n",
            "{\"type\":\"message_end\",\"message\":\"not-an-object\"}\n",
            "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":{\"type\":\"text\",\"text\":7}}}\n",
            "{\"type\":\"tool_execution_start\",\"toolName\":[1,2],\"args\":\"nope\"}\n",
            "{\"type\":\"tool_execution_end\",\"toolName\":\"bash\",\"isError\":\"yes\"}\n",
            "{\"hook_event_name\":123,\"agent_id\":{}}\n",
            "{\"type\":\"item.completed\",\"item\":42}\n",
            "{\"type\":\"item.completed\",\"item\":{\"type\":\"command_execution\",\"id\":7,\"exit_code\":\"bad\",\"status\":false}}\n",
        );
        let pi_tail = "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":\"still works\"}}\n";
        let claude_tail = "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"still works\"}}\n";
        let codex_tail = "{\"type\":\"item.completed\",\"item\":{\"id\":\"ok\",\"type\":\"agent_message\",\"text\":\"still works\"}}\n";
        for (mut adapter, tail) in [
            (AgentStreamAdapter::pi(), pi_tail),
            (AgentStreamAdapter::claude(), claude_tail),
            (AgentStreamAdapter::codex(), codex_tail),
        ] {
            let mut stream = records.as_bytes().to_vec();
            stream.extend_from_slice(tail.as_bytes());
            let events = replay(&mut adapter, &stream, 5);
            assert!(
                main_events(&events).contains(&reply("still works")),
                "{:?}",
                main_events(&events)
            );
        }
    }

    #[test]
    fn claude_main_permission_request_maps_to_waiting() {
        let records = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"c-main\",\"cwd\":\"/workspace/demo\",\"CLAUDE_PID\":999}\n",
            "{\"hook_event_name\":\"PermissionRequest\",\"session_id\":\"c-main\",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"cargo test\"},\"tool_use_id\":\"toolu_main\",\"CLAUDE_PID\":999}\n",
        );
        let mut adapter = AgentStreamAdapter::claude();
        let events = replay(&mut adapter, records.as_bytes(), 11);
        assert_eq!(
            main_events(&events),
            vec![AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: Some("Bash: cargo test".to_string()),
                request_id: Some("toolu_main".to_string()),
            }]
        );
        assert!(!format!("{events:?}").contains("999"));
    }

    #[test]
    fn adapter_bookkeeping_is_bounded_and_codex_duplicate_completed_is_deduped() {
        let mut claude = AgentStreamAdapter::claude();
        for i in 0..(MAX_TRACKED_KEYS * 2) {
            let record = format!(
                "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tool-{i}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"/tmp/f\"}}}}]}}}}\n"
            );
            let _ = claude.feed(record.as_bytes());
            let record = format!(
                "{{\"type\":\"system\",\"subtype\":\"task_started\",\"tool_use_id\":\"tool-{i}\",\"task_id\":\"agent-{i}\"}}\n"
            );
            let _ = claude.feed(record.as_bytes());
        }
        let BackendState::Claude(state) = &claude.backend else {
            panic!("claude backend");
        };
        assert_eq!(state.tool_uses.len(), MAX_TRACKED_KEYS);
        assert_eq!(state.subagents.len(), MAX_TRACKED_KEYS);

        let mut codex = AgentStreamAdapter::codex();
        for i in 0..(MAX_TRACKED_KEYS * 2) {
            let record = format!(
                "{{\"type\":\"item.started\",\"item\":{{\"id\":\"item-{i}\",\"type\":\"command_execution\",\"command\":\"true\"}}}}\n"
            );
            let _ = codex.feed(record.as_bytes());
        }
        let BackendState::Codex(state) = &codex.backend else {
            panic!("codex backend");
        };
        assert_eq!(state.active_items.len(), MAX_TRACKED_KEYS);

        let mut codex = AgentStreamAdapter::codex();
        let duplicate = concat!(
            "{\"type\":\"item.started\",\"item\":{\"id\":\"dup\",\"type\":\"command_execution\",\"command\":\"true\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"dup\",\"type\":\"command_execution\",\"exit_code\":0,\"status\":\"completed\"}}\n",
            "{\"type\":\"item.completed\",\"item\":{\"id\":\"dup\",\"type\":\"command_execution\",\"exit_code\":0,\"status\":\"completed\"}}\n",
        );
        let events = replay(&mut codex, duplicate.as_bytes(), 13);
        assert_eq!(
            main_events(&events),
            vec![
                activity(ActivityPhase::Start, "command_execution", "true"),
                activity(ActivityPhase::End, "command_execution", "exit 0"),
            ]
        );
        let BackendState::Codex(state) = &codex.backend else {
            panic!("codex backend");
        };
        assert!(state.completed_items.contains("dup"));
    }

    #[test]
    fn gemini_fixture_replays_metadata_prompt_reply_tools_and_result() {
        let expected_prefix = vec![
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("gemini-session-001".to_string()),
                cwd: Some("/workspace/demo".to_string()),
            }),
            AgentStreamEvent::main(prompt("List the workspace")),
            AgentStreamEvent::main(reply("I will list the directory.")),
            AgentStreamEvent::main(activity(ActivityPhase::Start, "run_shell_command", "ls")),
            AgentStreamEvent::main(activity(
                ActivityPhase::End,
                "run_shell_command",
                "README.md",
            )),
            AgentStreamEvent::main(reply("Only README.md is here. 完成")),
            AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        ];
        for chunk_size in [1, 2, 3, 5, 13, 64, GEMINI_FIXTURE.len()] {
            let mut adapter = AgentStreamAdapter::gemini();
            let events = replay_with_finish(
                &mut adapter,
                GEMINI_FIXTURE.as_bytes(),
                chunk_size,
                SessionOutcome::Succeeded,
            );
            assert_eq!(events, expected_prefix, "chunk size {chunk_size}");
            let debug = format!("{events:?}");
            assert!(!debug.contains("FIXTURE_GEMINI_SECRET_DO_NOT_LEAK"));
            assert!(!debug.contains("API_KEY"));
        }
    }

    #[test]
    fn qwen_fixture_replays_gemini_style_stream_with_errors_and_chunk_invariance() {
        let expected_prefix = vec![
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("qwen-session-001".to_string()),
                cwd: Some("/workspace/qwen".to_string()),
            }),
            AgentStreamEvent::main(prompt("Run the tests")),
            AgentStreamEvent::main(reply("Running tests now. café")),
            AgentStreamEvent::main(activity(ActivityPhase::Start, "shell", "cargo test")),
            AgentStreamEvent::main(activity(ActivityPhase::End, "shell", "3 passed")),
            AgentStreamEvent::main(AgentSessionEventKind::Error {
                message: "a harmless warning".to_string(),
            }),
            AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        ];
        for chunk_size in [1, 2, 4, 9, 31, QWEN_FIXTURE.len()] {
            let mut adapter = AgentStreamAdapter::qwen();
            let events = replay_with_finish(
                &mut adapter,
                QWEN_FIXTURE.as_bytes(),
                chunk_size,
                SessionOutcome::Succeeded,
            );
            assert_eq!(events, expected_prefix, "chunk size {chunk_size}");
            let debug = format!("{events:?}");
            assert!(!debug.contains("FIXTURE_QWEN_SECRET_DO_NOT_LEAK"));
        }
    }

    #[test]
    fn opencode_fixture_replays_text_tool_lifecycle_and_drops_raw_payload() {
        let expected_prefix = vec![
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("ses_fixture_001".to_string()),
                cwd: None,
            }),
            AgentStreamEvent::main(reply("Checking the repo. 你好")),
            AgentStreamEvent::main(activity(ActivityPhase::Start, "bash", "git status")),
            AgentStreamEvent::main(activity(ActivityPhase::End, "bash", "On branch main")),
            AgentStreamEvent::main(reply("Working tree is clean.")),
            AgentStreamEvent::main(AgentSessionEventKind::TurnDone),
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        ];
        for chunk_size in [1, 2, 3, 7, 17, 100, OPENCODE_FIXTURE.len()] {
            let mut adapter = AgentStreamAdapter::opencode();
            let events = replay_with_finish(
                &mut adapter,
                OPENCODE_FIXTURE.as_bytes(),
                chunk_size,
                SessionOutcome::Succeeded,
            );
            assert_eq!(events, expected_prefix, "chunk size {chunk_size}");
            let debug = format!("{events:?}");
            assert!(!debug.contains("FIXTURE_OPENCODE_SECRET_DO_NOT_LEAK"));
            assert!(!debug.contains("API_KEY"));
        }
    }

    #[test]
    fn new_adapters_tolerate_bad_lines_overlong_lines_delta_chunks_and_errors() {
        let cases: &[(&str, AgentStreamAdapterKind)] = &[
            ("gemini", AgentStreamAdapterKind::Gemini),
            ("qwen", AgentStreamAdapterKind::Qwen),
            ("opencode", AgentStreamAdapterKind::OpenCode),
        ];
        for (agent, kind) in cases {
            let mut adapter = AgentStreamAdapter::for_agent(agent).unwrap();
            assert_eq!(adapter.kind(), *kind);
            let mut line = format!(
                "{{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"OVERSIZED_MARKER"
            );
            line.push_str(&"x".repeat(MAX_AGENT_STREAM_LINE_BYTES));
            line.push_str("\"}\n");
            let mut stream = Vec::new();
            stream.extend_from_slice(b"not-json\n\n{\"type\":\"unknown\"}\n");
            stream.extend_from_slice(b"\xff\xfe\n");
            stream.extend_from_slice(line.as_bytes());
            if *kind == AgentStreamAdapterKind::OpenCode {
                stream.extend_from_slice(
                    b"{\"type\":\"text\",\"part\":{\"type\":\"text\",\"text\":\"tail\"}}\n",
                );
            } else {
                stream.extend_from_slice(
                    b"{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"tail\"}\n",
                );
            }
            let mut events = replay(&mut adapter, &stream, 5);
            events.extend(adapter.finish_with_exit_code(Some(1)));
            let debug = format!("{events:?}");
            assert!(
                !debug.contains("OVERSIZED_MARKER"),
                "{agent} oversized line must be drained"
            );
            assert!(
                debug.contains("tail"),
                "{agent} valid line after oversized survives"
            );
            assert!(
                matches!(
                    events.last(),
                    Some(AgentStreamEvent::Event {
                        kind: AgentSessionEventKind::End {
                            outcome: SessionOutcome::Failed
                        },
                        ..
                    })
                ),
                "{agent}"
            );
        }

        // Gemini/Qwen delta chunks accumulate into one normalized Reply.
        let delta = concat!(
            "{\"type\":\"init\",\"session_id\":\"g-delta\"}\n",
            "{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"Hel\",\"delta\":true}\n",
            "{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"lo 世界\",\"delta\":true}\n",
            "{\"type\":\"result\",\"status\":\"success\"}\n",
        );
        let mut adapter = AgentStreamAdapter::gemini();
        let mut events = replay(&mut adapter, delta.as_bytes(), 4);
        events.extend(adapter.finish_with_exit_code(Some(0)));
        assert_eq!(
            main_events(&events),
            vec![
                reply("Hello 世界"),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded
                },
            ]
        );

        // OpenCode tool errors and top-level error events map to Error.
        let opencode = concat!(
            "{\"type\":\"tool_use\",\"sessionID\":\"ses_err\",\"part\":{\"type\":\"tool\",\"callID\":\"call_e\",\"tool\":\"bash\",\"state\":{\"status\":\"running\",\"input\":{\"command\":\"false\"}}}}\n",
            "{\"type\":\"tool_use\",\"sessionID\":\"ses_err\",\"part\":{\"type\":\"tool\",\"callID\":\"call_e\",\"tool\":\"bash\",\"state\":{\"status\":\"error\",\"error\":\"exit 1\"}}}\n",
            "{\"type\":\"error\",\"sessionID\":\"ses_err\",\"error\":{\"message\":\"session failed\"}}\n",
        );
        let mut adapter = AgentStreamAdapter::opencode();
        let mut events = replay(&mut adapter, opencode.as_bytes(), 3);
        events.extend(adapter.finish_with_exit_code(Some(1)));
        assert_eq!(
            main_events(&events),
            vec![
                activity(ActivityPhase::Start, "bash", "false"),
                activity(ActivityPhase::End, "bash", "exit 1"),
                AgentSessionEventKind::Error {
                    message: "exit 1".to_string()
                },
                AgentSessionEventKind::Error {
                    message: "session failed".to_string()
                },
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed
                },
            ]
        );
    }

    #[test]
    fn for_agent_uses_shared_normalization_and_alias_rules() {
        assert_eq!(
            AgentStreamAdapter::for_agent("pi").unwrap().kind(),
            AgentStreamAdapterKind::Pi
        );
        assert_eq!(
            AgentStreamAdapter::for_agent("claude-code").unwrap().kind(),
            AgentStreamAdapterKind::Claude
        );
        assert_eq!(
            AgentStreamAdapter::for_agent("codex-cli").unwrap().kind(),
            AgentStreamAdapterKind::Codex
        );
        assert_eq!(
            AgentStreamAdapter::for_agent("gemini-cli").unwrap().kind(),
            AgentStreamAdapterKind::Gemini
        );
        assert_eq!(
            AgentStreamAdapter::for_agent("qwen-code").unwrap().kind(),
            AgentStreamAdapterKind::Qwen
        );
        assert_eq!(
            AgentStreamAdapter::for_agent("opencode").unwrap().kind(),
            AgentStreamAdapterKind::OpenCode
        );
        assert!(AgentStreamAdapter::for_agent("generic").is_none());
    }

    #[test]
    fn gemini_like_adapter_also_accepts_claude_style_qwen_stream_records() {
        let records = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"q-claude-1\",\"cwd\":\"/workspace/q\"}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"list\"}]}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{\"file_path\":\"/workspace/q/a.rs\"}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"final\"}\n",
        );
        let mut adapter = AgentStreamAdapter::qwen();
        let events = replay_with_finish(
            &mut adapter,
            records.as_bytes(),
            5,
            SessionOutcome::Succeeded,
        );
        assert_eq!(
            main_events(&events),
            vec![
                prompt("list"),
                activity(ActivityPhase::Start, "Read", "/workspace/q/a.rs"),
                activity(ActivityPhase::End, "Read", "ok"),
                reply("final"),
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded
                },
            ]
        );

        let mut opencode = AgentStreamAdapter::opencode();
        let mut events = replay(
            &mut opencode,
            b"{\"type\":\"error\",\"sessionID\":\"ses_e\",\"error\":{\"name\":\"ProviderAuthError\",\"data\":{\"message\":\"bad key\"}}}\n",
            3,
        );
        events.extend(opencode.finish_with_exit_code(Some(1)));
        assert_eq!(
            main_events(&events),
            vec![
                AgentSessionEventKind::Error {
                    message: "bad key".to_string()
                },
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed
                },
            ]
        );
    }
}
