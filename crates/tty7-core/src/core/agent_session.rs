//! Virtual agent sessions: the PTY-less session model and pure reducer.
//!
//! This module is the core half of the virtual Agent Session epic. It owns the
//! frozen data model (summaries, normalized events, capabilities, waiting
//! state) and the deterministic event-to-state reducer. Nothing here touches a
//! pane, a daemon, a socket, or a clock: callers inject timestamps, and the
//! filesystem/process side belongs to the daemon and adapters.
//!
//! The virtual session state is deliberately separate from a pane's
//! [`AgentSessionState`](crate::core::cli_agent::AgentSessionState). A report
//! for a virtual session never changes its parent pane's agent state.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::core::cli_agent::{AgentStatus, CLIAgent};
use crate::core::group_key::GroupId;
use crate::core::session::WorkspaceId;

// Re-export the Phase 2a stream adapters beside the model so callers working
// with the virtual-session types can import the whole vocabulary from one
// module.
pub use crate::core::agent_stream::{
    AgentStreamAdapter, AgentStreamAdapterKind, AgentStreamEvent, AgentStreamExit,
    AgentStreamMetadata, AgentStreamTarget, LineFramer, MAX_AGENT_STREAM_LINE_BYTES,
    outcome_from_exit_code, outcome_from_exit_status,
};

/// Per-session log ring entry cap.
pub const MAX_AGENT_SESSION_LOG_ENTRIES: usize = 200;
/// Per-session log ring byte cap: the sum of serialized retained entries.
pub const MAX_AGENT_SESSION_LOG_BYTES: usize = 262_144;
/// Retained summaries per workspace, active and inactive together.
pub const MAX_AGENT_SESSIONS_PER_WORKSPACE: usize = 64;
/// Retained summaries per daemon, active and inactive together.
pub const MAX_AGENT_SESSIONS_PER_DAEMON: usize = 256;

pub const MAX_AGENT_SESSION_TITLE_CHARS: usize = 120;
pub const MAX_AGENT_SESSION_PROMPT_BYTES: usize = 4096;
pub const MAX_AGENT_SESSION_REPLY_BYTES: usize = 8192;
/// The task a session was given. Kept beside the log ring, not in it: it is
/// the oldest thing there is, and would be the first to be evicted.
pub const MAX_AGENT_SESSION_TASK_BYTES: usize = 8192;
pub const MAX_AGENT_SESSION_SUMMARY_BYTES: usize = 512;
pub const MAX_AGENT_SESSION_TOOL_CHARS: usize = 100;
pub const MAX_AGENT_SESSION_REQUEST_ID_CHARS: usize = 128;
pub const MAX_AGENT_SESSION_CALL_ID_CHARS: usize = 128;
pub const MAX_AGENT_SESSION_EXTERNAL_ID_BYTES: usize = 256;
pub const MAX_AGENT_SESSION_EXTERNAL_SUB_ID_BYTES: usize = 256;
pub const MAX_AGENT_SESSION_INSTANCE_BYTES: usize = 128;
pub const MAX_AGENT_SESSION_AGENT_KEY_BYTES: usize = 64;
pub const MAX_AGENT_SESSION_PATH_BYTES: usize = 4096;

pub const DEFAULT_VIRTUAL_AGENT_SESSION_TTL_SECS: u64 = 3600;
pub const MIN_VIRTUAL_AGENT_SESSION_TTL_SECS: u64 = 60;
pub const MAX_VIRTUAL_AGENT_SESSION_TTL_SECS: u64 = 86_400;

/// Clamp the configured TTL to its frozen bounds.
pub fn clamp_virtual_agent_session_ttl_secs(secs: u64) -> u64 {
    secs.clamp(
        MIN_VIRTUAL_AGENT_SESSION_TTL_SECS,
        MAX_VIRTUAL_AGENT_SESSION_TTL_SECS,
    )
}

/// Daemon-minted id of a virtual session. Distinct from pane, tab, workspace,
/// and native agent ids, and never reused after cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentSessionId(uuid::Uuid);

impl AgentSessionId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }
}

impl Default for AgentSessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for AgentSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::str::FromStr for AgentSessionId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Self)
    }
}

/// What a virtual session hangs under. A root session is `None` beside it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParentRef {
    Pane { pane: u64 },
    Session { id: AgentSessionId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    Starting,
    Running,
    Ended,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOutcome {
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingKind {
    Permission,
    Question,
    Input,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingSummary {
    pub kind: WaitingKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub since_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    #[serde(default)]
    pub decision_via_hook: bool,
    #[serde(default)]
    pub input_channel: bool,
}

/// A user's answer to a pending permission/question prompt. Phase 4a only
/// carries allow or deny; free-form answers are deliberately out of scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionDecision {
    Allow,
    Deny,
}

impl AgentSessionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

/// Whether the hook bridge for this agent can return an allow/deny decision.
/// Claude Code and Codex have blocking PermissionRequest/PreToolUse hooks that
/// read structured stdout; agents whose hooks are only observational stay
/// fail-open even if a caller sets the capability bit.
pub fn agent_supports_hook_decisions(agent_key: &str) -> bool {
    let normalized = normalize_agent_key(agent_key);
    matches!(
        CLIAgent::from_slug(&normalized),
        Some(CLIAgent::Claude | CLIAgent::Codex)
    )
}

/// Whether a session of this agent may have an input channel, which the tty7
/// extension of Pi, and of the agents built on Pi, reads. One of any other
/// agent tty7 knows may not: what reads there is a Pi that this agent started,
/// and it would get what the user writes to the agent. A name tty7 does not
/// know says nothing, since a script or a package runner may well start a Pi.
pub fn may_read_session_input(agent_key: &str) -> bool {
    CLIAgent::from_slug(agent_key).is_none_or(|agent| {
        matches!(
            agent,
            CLIAgent::Pi | CLIAgent::OhMyPi | CLIAgent::PrimeAgent
        )
    })
}

/// Validate the opaque decision request id carried by a hook report. The id
/// is echoed by the UI to choose one pending request, so it is bounded,
/// single-line, and limited to a small ASCII alphabet to keep it unambiguous
/// and safe to log.
pub fn validate_decision_request_id(input: &str) -> Result<(), AgentSessionInputError> {
    if input.is_empty() {
        return Err(AgentSessionInputError::new(
            "decision request_id must not be empty",
        ));
    }
    if input.len() > MAX_AGENT_SESSION_REQUEST_ID_CHARS {
        return Err(AgentSessionInputError::new(format!(
            "decision request_id exceeds {MAX_AGENT_SESSION_REQUEST_ID_CHARS} bytes"
        )));
    }
    if !input
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(AgentSessionInputError::new(
            "decision request_id contains an invalid character",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportedBy {
    #[default]
    Explicit,
    Trace,
    Hook,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionGroup {
    Pinned { id: GroupId },
    Repo { root: String },
    SshHost { host: String },
}

/// The only virtual-session structure persisted in the machine tree or sent
/// to a GUI/remote peer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionSummary {
    pub id: AgentSessionId,
    pub workspace: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentRef>,
    pub agent: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<SessionGroup>,
    pub phase: SessionPhase,
    pub status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SessionOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitingSummary>,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    pub last_activity_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_sub_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(default)]
    pub resumable: bool,
    #[serde(default)]
    pub capabilities: SessionCapabilities,
    #[serde(default)]
    pub reported_by: ReportedBy,
    #[serde(default)]
    pub revision: u64,
}

/// The identity tuple a repeated `Start` resolves against.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentSessionIdentity {
    #[serde(default)]
    pub parent: Option<ParentRef>,
    pub agent: String,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub external_sub_id: Option<String>,
    #[serde(default)]
    pub instance: Option<String>,
}

/// A rejected identity/summary input. The daemon maps this to `invalid_input`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionInputError {
    pub message: String,
}

impl AgentSessionInputError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for AgentSessionInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AgentSessionInputError {}

/// The normalized five-tuple used to merge repeated starts.
pub type AgentSessionDedupKey = (
    Option<ParentRef>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl AgentSessionIdentity {
    /// Normalize every field with the shared identity rules.
    pub fn normalize(&self) -> Result<Self, AgentSessionInputError> {
        Ok(Self {
            parent: self.parent.clone(),
            agent: normalize_agent_key(&self.agent),
            external_id: normalize_external_id(self.external_id.as_deref())?,
            external_sub_id: normalize_external_sub_id(self.external_sub_id.as_deref())?,
            instance: normalize_instance(self.instance.as_deref())?,
        })
    }

    pub fn dedup_key(&self) -> AgentSessionDedupKey {
        (
            self.parent.clone(),
            self.agent.clone(),
            self.external_id.clone(),
            self.external_sub_id.clone(),
            self.instance.clone(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityPhase {
    Start,
    End,
}

/// What a host says about one tool call beyond its name and summary. Hosts
/// differ in how much they say, so every field may be missing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityCall {
    /// The host's id for the call, the same at its start and at its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// What the agent says the call is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// On an end: whether the call failed. Missing when the host does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl ActivityCall {
    /// Every text sanitized and clipped. `None` once nothing is left.
    pub fn normalized(&self) -> Option<Self> {
        let text = |value: &Option<String>, clip: fn(&str) -> String| {
            value.as_deref().map(clip).filter(|text| !text.is_empty())
        };
        let call = Self {
            // Dropped when too long: cut, it could be another call's.
            id: text(&self.id, |id| {
                sanitize_single_line_chars(id, MAX_AGENT_SESSION_CALL_ID_CHARS + 1)
            })
            .filter(|id| id.chars().count() <= MAX_AGENT_SESSION_CALL_ID_CHARS),
            description: text(&self.description, normalize_activity_summary),
            failed: self.failed,
            error: text(&self.error, normalize_error_message),
            duration_ms: self.duration_ms,
        };
        (call != Self::default()).then_some(call)
    }
}

/// The exact eight-variant normalized event vocabulary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentSessionEventKind {
    Start,
    Prompt {
        text: String,
    },
    Activity {
        phase: ActivityPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default)]
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<ActivityCall>,
    },
    Waiting {
        #[serde(rename = "waiting_kind")]
        kind: WaitingKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    Reply {
        text: String,
    },
    TurnDone,
    Error {
        message: String,
    },
    End {
        outcome: SessionOutcome,
    },
}

/// A normalized event plus the daemon-clock time it was received.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionEvent {
    pub at_ms: u64,
    #[serde(flatten)]
    pub kind: AgentSessionEventKind,
}

impl AgentSessionEvent {
    pub fn new(at_ms: u64, kind: AgentSessionEventKind) -> Self {
        Self { at_ms, kind }
    }
}

/// One immutable entry in a session's in-memory log ring.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionLogEntry {
    pub seq: u64,
    pub at_ms: u64,
    #[serde(flatten)]
    pub event: AgentSessionEventKind,
}

/// What applying one normalized event or end report did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentSessionReduceResult {
    pub applied: bool,
    pub revision: u64,
    /// True only when a new waiting episode began, i.e. when a notification is
    /// eligible. Same-request updates and identical repeats are false.
    pub waiting_episode_started: bool,
}

// ---------------------------------------------------------------------------
// Text sanitization, clipping, and shared key normalization
// ---------------------------------------------------------------------------

/// Clip `input` to at most `max_bytes` bytes on a UTF-8 character boundary.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Clip `input` to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(input: &str, max_chars: usize) -> &str {
    match input.char_indices().nth(max_chars) {
        Some((end, _)) => &input[..end],
        None => input,
    }
}

fn consume_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(&c) = chars.peek() {
        let code = c as u32;
        if (0x20..=0x3f).contains(&code) {
            chars.next();
        } else {
            break;
        }
    }
    if let Some(&c) = chars.peek() {
        let code = c as u32;
        if (0x40..=0x7e).contains(&code) {
            chars.next();
        }
    }
}

fn consume_osc(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{0007}' | '\u{009c}' => break,
            '\u{001b}' => {
                if matches!(chars.peek(), Some('\\')) {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

fn consume_string_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{009c}' => break,
            '\u{001b}' => {
                if matches!(chars.peek(), Some('\\')) {
                    chars.next();
                }
                break;
            }
            _ => {}
        }
    }
}

fn strip_ansi_and_controls_impl(input: &str, keep_newline_tab: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{001b}' => match chars.next() {
                Some('[') => consume_csi(&mut chars),
                Some(']') => consume_osc(&mut chars),
                Some('P' | 'X' | '^' | '_') => consume_string_sequence(&mut chars),
                Some('(' | ')' | '*' | '+' | '-' | '.' | '/') => {
                    chars.next();
                }
                Some(_) | None => {}
            },
            '\u{009b}' => consume_csi(&mut chars),
            '\u{009d}' => consume_osc(&mut chars),
            '\u{007f}' => {}
            _ => {
                let code = c as u32;
                if code <= 0x1f {
                    if keep_newline_tab && (c == '\n' || c == '\t') {
                        out.push(c);
                    }
                } else if (0x80..=0x9f).contains(&code) {
                    // C1 control: stripped.
                } else {
                    out.push(c);
                }
            }
        }
    }
    out
}

/// Strip ANSI escape/CSI/OSC sequences and C0/C1 controls, keeping `\n` and
/// `\t`. Used by multi-line prompt/reply sanitization.
pub fn strip_ansi_and_controls(input: &str) -> String {
    strip_ansi_and_controls_impl(input, true)
}

fn collapse_single_line(cleaned: &str) -> String {
    let mut out = String::with_capacity(cleaned.len());
    let mut pending_space = false;
    for c in cleaned.chars() {
        if c.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

/// Sanitize a multi-line field (prompt/reply), preserving `\n` and `\t`, then
/// clip to `max_bytes` bytes on a UTF-8 boundary.
pub fn sanitize_multiline(input: &str, max_bytes: usize) -> String {
    let cleaned = strip_ansi_and_controls(input);
    truncate_utf8_bytes(&cleaned, max_bytes).to_string()
}

/// Strip, collapse whitespace to single spaces, trim, and clip to `max_bytes`
/// bytes on a UTF-8 boundary.
pub fn sanitize_single_line(input: &str, max_bytes: usize) -> String {
    let cleaned = collapse_single_line(&strip_ansi_and_controls(input));
    truncate_utf8_bytes(&cleaned, max_bytes).to_string()
}

/// Single-line sanitization clipped to `max_chars` scalar values.
pub fn sanitize_single_line_chars(input: &str, max_chars: usize) -> String {
    let cleaned = collapse_single_line(&strip_ansi_and_controls(input));
    truncate_chars(&cleaned, max_chars).to_string()
}

/// Shared agent-key normalization: trim, ASCII-lowercase, map a canonical
/// `CLIAgent` slug or alias to that agent's canonical slug, otherwise retain
/// the unknown key up to 64 bytes with no control characters.
pub fn normalize_agent_key(input: &str) -> String {
    let cleaned = collapse_single_line(&strip_ansi_and_controls(input));
    let lowered = cleaned.to_ascii_lowercase();
    if let Some(agent) = CLIAgent::ALL
        .into_iter()
        .find(|a| a.slug() == lowered || a.aliases().contains(&lowered.as_str()))
    {
        return agent.slug().to_string();
    }
    truncate_utf8_bytes(lowered.trim(), MAX_AGENT_SESSION_AGENT_KEY_BYTES).to_string()
}

pub fn normalize_title(input: &str) -> String {
    sanitize_single_line_chars(input, MAX_AGENT_SESSION_TITLE_CHARS)
}

pub fn normalize_prompt(input: &str) -> String {
    clip_with_mark(input, MAX_AGENT_SESSION_PROMPT_BYTES)
}

pub fn normalize_reply(input: &str) -> String {
    clip_with_mark(input, MAX_AGENT_SESSION_REPLY_BYTES)
}

/// The task a session was given, sanitized and clipped.
pub fn normalize_task(input: &str) -> String {
    clip_with_mark(input, MAX_AGENT_SESSION_TASK_BYTES)
}

/// Stands where a text was cut, so that a reader does not take the part for
/// the whole.
const CUT_MARK: char = '…';

/// Multi-line text cut to `max_bytes`, with a mark where it was cut so that a
/// reader does not take the part for the whole.
fn clip_with_mark(input: &str, max_bytes: usize) -> String {
    let whole = sanitize_multiline(input, usize::MAX);
    if whole.len() <= max_bytes {
        return whole;
    }
    let kept = truncate_utf8_bytes(&whole, max_bytes.saturating_sub(1 + CUT_MARK.len_utf8()));
    format!("{}\n{CUT_MARK}", kept.trim_end())
}

/// One line of a summary, ending in a mark where it was cut.
fn clip_summary(input: &str) -> String {
    let whole = sanitize_single_line(input, usize::MAX);
    if whole.len() <= MAX_AGENT_SESSION_SUMMARY_BYTES {
        return whole;
    }
    let kept = truncate_utf8_bytes(
        &whole,
        MAX_AGENT_SESSION_SUMMARY_BYTES - CUT_MARK.len_utf8(),
    );
    format!("{}{CUT_MARK}", kept.trim_end())
}

/// `text` cut to `max` characters, the last of them a mark when it was cut.
pub(crate) fn clip_chars_with_mark(text: &str, max: usize) -> String {
    if text.chars().nth(max).is_none() {
        return text.to_string();
    }
    let kept = truncate_chars(text, max.saturating_sub(1));
    format!("{}{CUT_MARK}", kept.trim_end())
}

pub fn normalize_activity_summary(input: &str) -> String {
    clip_summary(input)
}

pub fn normalize_waiting_summary(input: &str) -> String {
    clip_summary(input)
}

pub fn normalize_error_message(input: &str) -> String {
    clip_summary(input)
}

pub fn normalize_tool_name(input: &str) -> String {
    sanitize_single_line_chars(input, MAX_AGENT_SESSION_TOOL_CHARS)
}

pub fn normalize_request_id(input: &str) -> String {
    sanitize_single_line_chars(input, MAX_AGENT_SESSION_REQUEST_ID_CHARS)
}

fn normalize_optional_identity(
    raw: Option<&str>,
    max_bytes: usize,
    field: &str,
) -> Result<Option<String>, AgentSessionInputError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes {
        return Err(AgentSessionInputError::new(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn normalize_external_id(raw: Option<&str>) -> Result<Option<String>, AgentSessionInputError> {
    normalize_optional_identity(raw, MAX_AGENT_SESSION_EXTERNAL_ID_BYTES, "external_id")
}

pub fn normalize_external_sub_id(
    raw: Option<&str>,
) -> Result<Option<String>, AgentSessionInputError> {
    normalize_optional_identity(
        raw,
        MAX_AGENT_SESSION_EXTERNAL_SUB_ID_BYTES,
        "external_sub_id",
    )
}

pub fn normalize_instance(raw: Option<&str>) -> Result<Option<String>, AgentSessionInputError> {
    normalize_optional_identity(raw, MAX_AGENT_SESSION_INSTANCE_BYTES, "instance")
}

/// Validate a path field: overlong paths are rejected, never clipped.
pub fn validate_agent_session_path(path: &str) -> Result<String, AgentSessionInputError> {
    if path.len() > MAX_AGENT_SESSION_PATH_BYTES {
        return Err(AgentSessionInputError::new(format!(
            "path exceeds {MAX_AGENT_SESSION_PATH_BYTES} bytes"
        )));
    }
    Ok(path.to_string())
}

/// The fallback title before a prompt supplies one.
pub fn default_agent_session_title(agent: &str) -> String {
    let agent = agent.trim();
    let raw = if agent.is_empty() {
        "session".to_string()
    } else {
        format!("{agent} session")
    };
    normalize_title(&raw)
}

/// Pick the initial title from an optional explicit start title, otherwise
/// the agent fallback.
pub fn initial_agent_session_title(agent: &str, start_title: Option<&str>) -> String {
    start_title
        .map(normalize_title)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| default_agent_session_title(agent))
}

/// The first line of a prompt, sanitized and clipped to the title limit.
pub fn title_from_prompt(prompt: &str) -> Option<String> {
    let sanitized = normalize_prompt(prompt);
    let first_line = sanitized.split('\n').next().unwrap_or("");
    let title = normalize_title(first_line);
    (!title.is_empty()).then_some(title)
}

/// Sanitize and clip every payload field of an event before it is applied or
/// stored in a log ring.
pub fn normalize_agent_session_event(event: &AgentSessionEventKind) -> AgentSessionEventKind {
    match event {
        AgentSessionEventKind::Start => AgentSessionEventKind::Start,
        AgentSessionEventKind::Prompt { text } => AgentSessionEventKind::Prompt {
            text: normalize_prompt(text),
        },
        AgentSessionEventKind::Activity {
            phase,
            tool,
            summary,
            call,
        } => AgentSessionEventKind::Activity {
            phase: *phase,
            tool: tool.as_deref().map(normalize_tool_name),
            summary: normalize_activity_summary(summary),
            call: call.as_ref().and_then(ActivityCall::normalized),
        },
        AgentSessionEventKind::Waiting {
            kind,
            summary,
            request_id,
        } => AgentSessionEventKind::Waiting {
            kind: *kind,
            summary: summary.as_deref().map(normalize_waiting_summary),
            request_id: request_id.as_deref().map(normalize_request_id),
        },
        AgentSessionEventKind::Reply { text } => AgentSessionEventKind::Reply {
            text: normalize_reply(text),
        },
        AgentSessionEventKind::TurnDone => AgentSessionEventKind::TurnDone,
        AgentSessionEventKind::Error { message } => AgentSessionEventKind::Error {
            message: normalize_error_message(message),
        },
        AgentSessionEventKind::End { outcome } => AgentSessionEventKind::End { outcome: *outcome },
    }
}

// ---------------------------------------------------------------------------
// Log ring bounds
// ---------------------------------------------------------------------------

pub fn agent_session_log_entry_bytes(entry: &AgentSessionLogEntry) -> usize {
    serde_json::to_vec(entry)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

pub fn agent_session_log_bytes(entries: &[AgentSessionLogEntry]) -> usize {
    entries.iter().map(agent_session_log_entry_bytes).sum()
}

/// Evict oldest entries until both the count and serialized-byte bounds hold.
pub fn trim_agent_session_log(entries: &mut Vec<AgentSessionLogEntry>) {
    let mut total = agent_session_log_bytes(entries);
    while !entries.is_empty()
        && (entries.len() > MAX_AGENT_SESSION_LOG_ENTRIES || total > MAX_AGENT_SESSION_LOG_BYTES)
    {
        let removed = entries.remove(0);
        total = total.saturating_sub(agent_session_log_entry_bytes(&removed));
    }
}

/// Append one sanitized entry, assign the next `seq`, and enforce ring bounds.
pub fn append_agent_session_log_entry(
    entries: &mut Vec<AgentSessionLogEntry>,
    at_ms: u64,
    event: AgentSessionEventKind,
) -> AgentSessionLogEntry {
    let event = normalize_agent_session_event(&event);
    let seq = entries
        .last()
        .map(|entry| entry.seq.saturating_add(1))
        .unwrap_or(1);
    let entry = AgentSessionLogEntry { seq, at_ms, event };
    entries.push(entry.clone());
    trim_agent_session_log(entries);
    entry
}

// ---------------------------------------------------------------------------
// Capacity helpers
// ---------------------------------------------------------------------------

pub fn workspace_agent_session_capacity_available(retained: usize) -> bool {
    retained < MAX_AGENT_SESSIONS_PER_WORKSPACE
}

pub fn daemon_agent_session_capacity_available(retained: usize) -> bool {
    retained < MAX_AGENT_SESSIONS_PER_DAEMON
}

/// Whether a new summary may be created in a workspace and daemon with the
/// given retained counts.
pub fn agent_session_capacity_available(workspace_retained: usize, daemon_retained: usize) -> bool {
    workspace_agent_session_capacity_available(workspace_retained)
        && daemon_agent_session_capacity_available(daemon_retained)
}

// ---------------------------------------------------------------------------
// Resume / fork planning
// ---------------------------------------------------------------------------

/// Which real-pane action a virtual session summary allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSessionAction {
    Resume,
    Fork,
}

impl AgentSessionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Fork => "fork",
        }
    }
}

/// Why a resume or fork action is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSessionActionBlocker {
    StillRunning,
    NotResumable,
    NoExternalId,
    RemoteWorkspace,
    RemoteOffline,
    UnsupportedAgent,
    UnsupportedFork,
    InvalidSessionId,
}

impl AgentSessionActionBlocker {
    pub fn message(self) -> &'static str {
        match self {
            Self::StillRunning => "the session is still running",
            Self::NotResumable => {
                "the session is not resumable (for example, it ran with --no-session)"
            }
            Self::NoExternalId => "the session has no external session id",
            Self::RemoteWorkspace => "sessions on a remote workspace cannot open a local pane",
            Self::RemoteOffline => "the remote node is offline",
            Self::UnsupportedAgent => "this agent has no resume command",
            Self::UnsupportedFork => "this agent has no fork command",
            Self::InvalidSessionId => "the external session id cannot be used safely",
        }
    }
}

impl std::fmt::Display for AgentSessionActionBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// The gated command line and directory for opening a real pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionActionPlan {
    pub action: AgentSessionAction,
    pub agent: CLIAgent,
    pub command: String,
    pub cwd: Option<String>,
}

/// Decide whether a summary may be resumed or forked into a new real pane and
/// build the agent's own command line. This never touches a running headless
/// process or mutates the summary.
pub fn plan_agent_session_action(
    summary: &AgentSessionSummary,
    action: AgentSessionAction,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> Result<AgentSessionActionPlan, AgentSessionActionBlocker> {
    if offline {
        return Err(AgentSessionActionBlocker::RemoteOffline);
    }
    if remote_workspace {
        return Err(AgentSessionActionBlocker::RemoteWorkspace);
    }
    if !matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost) {
        return Err(AgentSessionActionBlocker::StillRunning);
    }
    if !summary.resumable {
        return Err(AgentSessionActionBlocker::NotResumable);
    }
    let Some(external_id) = summary
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Err(AgentSessionActionBlocker::NoExternalId);
    };
    let agent_key = normalize_agent_key(&summary.agent);
    let Some(agent) = CLIAgent::from_slug(&agent_key) else {
        return Err(AgentSessionActionBlocker::UnsupportedAgent);
    };
    if agent.resume_command("probe-session-id", None).is_none() {
        return Err(AgentSessionActionBlocker::UnsupportedAgent);
    }
    if launch_argv.is_some_and(|argv| agent.opts_out_of_sessions(argv)) {
        return Err(AgentSessionActionBlocker::NotResumable);
    }
    if action == AgentSessionAction::Fork && agent.fork_command("probe-session-id", None).is_none()
    {
        return Err(AgentSessionActionBlocker::UnsupportedFork);
    }
    let probe = match action {
        AgentSessionAction::Resume => agent.resume_command("probe-session-id", launch_argv),
        AgentSessionAction::Fork => agent.fork_command("probe-session-id", launch_argv),
    };
    if probe.is_none() {
        // A launch line this command builder cannot safely replay is treated
        // as non-resumable rather than silently dropping the user's flags.
        return Err(AgentSessionActionBlocker::NotResumable);
    }
    let command = match action {
        AgentSessionAction::Resume => agent.resume_command(external_id, launch_argv),
        AgentSessionAction::Fork => agent.fork_command(external_id, launch_argv),
    };
    let Some(command) = command else {
        return Err(AgentSessionActionBlocker::InvalidSessionId);
    };
    Ok(AgentSessionActionPlan {
        action,
        agent,
        command,
        cwd: summary
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_string),
    })
}

// ---------------------------------------------------------------------------
// Pure reducer
// ---------------------------------------------------------------------------

impl AgentSessionSummary {
    /// Apply one normalized event (not an end report message) at `at_ms`.
    pub fn apply_event(
        &mut self,
        log: &mut Vec<AgentSessionLogEntry>,
        event: &AgentSessionEventKind,
        at_ms: u64,
        reported_by: Option<ReportedBy>,
    ) -> AgentSessionReduceResult {
        apply_event_kind(self, log, event, at_ms, reported_by)
    }

    /// Apply an `End` report, appending an optional non-empty error message
    /// before the `End` entry.
    pub fn apply_end_report(
        &mut self,
        log: &mut Vec<AgentSessionLogEntry>,
        outcome: SessionOutcome,
        message: Option<&str>,
        at_ms: u64,
        reported_by: Option<ReportedBy>,
    ) -> AgentSessionReduceResult {
        apply_end_report_kind(self, log, outcome, message, at_ms, reported_by)
    }
}

/// Reduce an [`AgentSessionEvent`] carried with its timestamp.
pub fn reduce_agent_session_event(
    summary: &mut AgentSessionSummary,
    log: &mut Vec<AgentSessionLogEntry>,
    event: &AgentSessionEvent,
    reported_by: Option<ReportedBy>,
) -> AgentSessionReduceResult {
    apply_event_kind(summary, log, &event.kind, event.at_ms, reported_by)
}

/// Reduce a normalized event kind at `at_ms`.
pub fn reduce_agent_session_event_kind(
    summary: &mut AgentSessionSummary,
    log: &mut Vec<AgentSessionLogEntry>,
    event: &AgentSessionEventKind,
    at_ms: u64,
    reported_by: Option<ReportedBy>,
) -> AgentSessionReduceResult {
    apply_event_kind(summary, log, event, at_ms, reported_by)
}

/// Reduce an `End` report (with optional message) at `at_ms`.
pub fn reduce_agent_session_end_report(
    summary: &mut AgentSessionSummary,
    log: &mut Vec<AgentSessionLogEntry>,
    outcome: SessionOutcome,
    message: Option<&str>,
    at_ms: u64,
    reported_by: Option<ReportedBy>,
) -> AgentSessionReduceResult {
    apply_end_report_kind(summary, log, outcome, message, at_ms, reported_by)
}

fn ignored(summary: &AgentSessionSummary) -> AgentSessionReduceResult {
    AgentSessionReduceResult {
        applied: false,
        revision: summary.revision,
        waiting_episode_started: false,
    }
}

fn finish_applied(
    summary: &mut AgentSessionSummary,
    at_ms: u64,
    reported_by: Option<ReportedBy>,
    waiting_episode_started: bool,
) -> AgentSessionReduceResult {
    summary.revision = summary.revision.saturating_add(1);
    summary.last_activity_at = at_ms;
    if let Some(source) = reported_by {
        summary.reported_by = source;
    }
    AgentSessionReduceResult {
        applied: true,
        revision: summary.revision,
        waiting_episode_started,
    }
}

fn leave_starting(summary: &mut AgentSessionSummary, at_ms: u64) {
    if summary.phase == SessionPhase::Starting {
        summary.phase = SessionPhase::Running;
    }
    if summary.phase == SessionPhase::Running && summary.started_at.is_none() {
        summary.started_at = Some(at_ms);
    }
}

pub(crate) fn title_is_unset(summary: &AgentSessionSummary) -> bool {
    let title = summary.title.trim();
    title.is_empty() || title == default_agent_session_title(&summary.agent)
}

fn activity_current(tool: Option<&str>, summary: &str) -> Option<String> {
    let summary = summary.trim();
    if !summary.is_empty() {
        return Some(truncate_utf8_bytes(summary, MAX_AGENT_SESSION_SUMMARY_BYTES).to_string());
    }
    let tool = tool.unwrap_or("").trim();
    if !tool.is_empty() {
        return Some(truncate_utf8_bytes(tool, MAX_AGENT_SESSION_SUMMARY_BYTES).to_string());
    }
    None
}

fn error_current(message: &str) -> String {
    let message = message.trim();
    let raw = if message.is_empty() {
        "error:".to_string()
    } else {
        format!("error: {message}")
    };
    clip_summary(&raw)
}

fn apply_event_kind(
    summary: &mut AgentSessionSummary,
    log: &mut Vec<AgentSessionLogEntry>,
    event: &AgentSessionEventKind,
    at_ms: u64,
    reported_by: Option<ReportedBy>,
) -> AgentSessionReduceResult {
    if summary.phase == SessionPhase::Ended {
        return ignored(summary);
    }
    if summary.phase == SessionPhase::Lost && !matches!(event, AgentSessionEventKind::End { .. }) {
        return ignored(summary);
    }

    let event = normalize_agent_session_event(event);
    match event {
        AgentSessionEventKind::Start => {
            if log
                .iter()
                .any(|entry| matches!(entry.event, AgentSessionEventKind::Start))
            {
                return ignored(summary);
            }
            append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::Start);
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::Prompt { text } => {
            leave_starting(summary, at_ms);
            summary.status = AgentStatus::Working;
            summary.waiting = None;
            summary.current = None;
            if title_is_unset(summary)
                && let Some(title) = title_from_prompt(&text)
            {
                summary.title = title;
            }
            append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::Prompt { text });
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::Activity {
            phase,
            tool,
            summary: summary_text,
            call,
        } => {
            leave_starting(summary, at_ms);
            summary.status = AgentStatus::Working;
            summary.waiting = None;
            // What the agent says a call is for reads better than its command.
            let doing = call
                .as_ref()
                .and_then(|call| call.description.as_deref())
                .unwrap_or(&summary_text);
            summary.current = activity_current(tool.as_deref(), doing);
            append_agent_session_log_entry(
                log,
                at_ms,
                AgentSessionEventKind::Activity {
                    phase,
                    tool,
                    summary: summary_text,
                    call,
                },
            );
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::Waiting {
            kind,
            summary: waiting_summary,
            request_id,
        } => {
            let current = if summary.status == AgentStatus::Waiting {
                summary.waiting.as_ref()
            } else {
                None
            };
            if let Some(current) = current {
                let same_request_id = current.request_id == request_id;
                let same_content = current.kind == kind && current.summary == waiting_summary;
                match (&current.request_id, &request_id) {
                    (Some(_), Some(_)) if same_request_id => {
                        if same_content {
                            return ignored(summary);
                        }
                        let since_ms = current.since_ms;
                        leave_starting(summary, at_ms);
                        summary.status = AgentStatus::Waiting;
                        summary.waiting = Some(WaitingSummary {
                            kind,
                            summary: waiting_summary.clone(),
                            request_id: request_id.clone(),
                            since_ms,
                        });
                        append_agent_session_log_entry(
                            log,
                            at_ms,
                            AgentSessionEventKind::Waiting {
                                kind,
                                summary: waiting_summary,
                                request_id,
                            },
                        );
                        return finish_applied(summary, at_ms, reported_by, false);
                    }
                    (None, None) if same_content => {
                        return ignored(summary);
                    }
                    _ => {}
                }
            }

            // A new waiting episode.
            leave_starting(summary, at_ms);
            summary.status = AgentStatus::Waiting;
            summary.waiting = Some(WaitingSummary {
                kind,
                summary: waiting_summary.clone(),
                request_id: request_id.clone(),
                since_ms: at_ms,
            });
            append_agent_session_log_entry(
                log,
                at_ms,
                AgentSessionEventKind::Waiting {
                    kind,
                    summary: waiting_summary,
                    request_id,
                },
            );
            finish_applied(summary, at_ms, reported_by, true)
        }
        AgentSessionEventKind::Reply { text } => {
            leave_starting(summary, at_ms);
            let was_done = summary.status == AgentStatus::Done;
            summary.waiting = None;
            if !was_done {
                summary.status = AgentStatus::Working;
            }
            append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::Reply { text });
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::TurnDone => {
            if summary.phase == SessionPhase::Running && summary.status == AgentStatus::Done {
                return ignored(summary);
            }
            leave_starting(summary, at_ms);
            summary.status = AgentStatus::Done;
            summary.waiting = None;
            summary.current = None;
            append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::TurnDone);
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::Error { message } => {
            leave_starting(summary, at_ms);
            summary.status = AgentStatus::Working;
            summary.waiting = None;
            summary.current = Some(error_current(&message));
            append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::Error { message });
            finish_applied(summary, at_ms, reported_by, false)
        }
        AgentSessionEventKind::End { outcome } => {
            apply_end_report_kind(summary, log, outcome, None, at_ms, reported_by)
        }
    }
}

fn apply_end_report_kind(
    summary: &mut AgentSessionSummary,
    log: &mut Vec<AgentSessionLogEntry>,
    outcome: SessionOutcome,
    message: Option<&str>,
    at_ms: u64,
    reported_by: Option<ReportedBy>,
) -> AgentSessionReduceResult {
    if summary.phase == SessionPhase::Ended {
        return ignored(summary);
    }
    if summary.phase != SessionPhase::Lost && summary.started_at.is_none() {
        summary.started_at = Some(at_ms);
    }
    summary.phase = SessionPhase::Ended;
    summary.status = AgentStatus::Done;
    summary.outcome = Some(outcome);
    summary.waiting = None;
    summary.current = None;
    summary.ended_at = Some(at_ms);
    summary.lost_at = None;

    if let Some(message) = message {
        let message = normalize_error_message(message);
        if !message.is_empty() {
            append_agent_session_log_entry(
                log,
                at_ms,
                AgentSessionEventKind::Error {
                    message: message.clone(),
                },
            );
        }
    }
    append_agent_session_log_entry(log, at_ms, AgentSessionEventKind::End { outcome });
    finish_applied(summary, at_ms, reported_by, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cli_agent::AgentStatus;
    use crate::core::group_key::GroupId;

    fn sample_id() -> AgentSessionId {
        "0f8fad5b-d9cb-469f-a165-70867728950e".parse().unwrap()
    }

    fn sample_workspace() -> WorkspaceId {
        "11111111-1111-4111-8111-111111111111".parse().unwrap()
    }

    fn sample_summary() -> AgentSessionSummary {
        AgentSessionSummary {
            id: sample_id(),
            workspace: sample_workspace(),
            parent: Some(ParentRef::Pane { pane: 42 }),
            agent: "pi".to_string(),
            title: default_agent_session_title("pi"),
            cwd: Some("/tmp/project".to_string()),
            project_root: Some("/tmp/project".to_string()),
            group: Some(SessionGroup::Repo {
                root: "/tmp/project".to_string(),
            }),
            phase: SessionPhase::Starting,
            status: AgentStatus::Idle,
            outcome: None,
            current: None,
            waiting: None,
            created_at: 1_000,
            started_at: None,
            last_activity_at: 1_000,
            ended_at: None,
            lost_at: None,
            external_id: None,
            external_sub_id: None,
            instance: None,
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
            revision: 1,
        }
    }

    fn started_log(at_ms: u64) -> Vec<AgentSessionLogEntry> {
        let mut log = Vec::new();
        append_agent_session_log_entry(&mut log, at_ms, AgentSessionEventKind::Start);
        log
    }

    #[test]
    fn a_call_keeps_what_was_reported_and_never_a_shortened_id() {
        let call = |id: String| {
            ActivityCall {
                id: Some(id),
                error: Some("x".repeat(MAX_AGENT_SESSION_SUMMARY_BYTES * 2)),
                ..ActivityCall::default()
            }
            .normalized()
            .unwrap()
        };
        let longest = "é".repeat(MAX_AGENT_SESSION_CALL_ID_CHARS);
        assert_eq!(call(longest.clone()).id.as_deref(), Some(longest.as_str()));
        let over = call(format!("{longest}1"));
        assert_eq!(over.id, None, "cut, it would be the id of another call");
        assert_eq!(over.error.unwrap().len(), MAX_AGENT_SESSION_SUMMARY_BYTES);
        let empty = ActivityCall {
            id: Some(" \u{1b}[0m".into()),
            description: Some(String::new()),
            ..ActivityCall::default()
        };
        assert_eq!(empty.normalized(), None);
    }

    #[test]
    fn a_text_that_was_cut_says_so() {
        assert_eq!(clip_with_mark("one\ntwo", 7), "one\ntwo");
        // The mark is part of the limit, and no character is cut in half.
        assert_eq!(clip_with_mark("ab长长长", 8), "ab\n…");
        let long = normalize_task(&"长".repeat(MAX_AGENT_SESSION_TASK_BYTES));
        assert!(long.len() <= MAX_AGENT_SESSION_TASK_BYTES);
        assert!(long.ends_with("长\n…"));
        assert_eq!(normalize_task(&long), long, "cut once, not at every step");

        let fits = "x".repeat(MAX_AGENT_SESSION_SUMMARY_BYTES);
        for normalize in [
            normalize_activity_summary,
            normalize_waiting_summary,
            normalize_error_message,
        ] {
            assert_eq!(normalize(&fits), fits);
            let long = normalize(&"长 ".repeat(MAX_AGENT_SESSION_SUMMARY_BYTES));
            assert!(long.len() <= MAX_AGENT_SESSION_SUMMARY_BYTES);
            assert!(long.ends_with("长…"), "{long}");
            assert_eq!(normalize(&long), long);
        }
        assert!(error_current(&fits).ends_with("x…"), "the prefix cut it");
    }

    #[test]
    fn serde_summary_shape_defaults_and_skip_rules() {
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        summary.status = AgentStatus::Waiting;
        summary.started_at = Some(1_100);
        summary.outcome = Some(SessionOutcome::Succeeded);
        summary.current = Some("cargo test".to_string());
        summary.waiting = Some(WaitingSummary {
            kind: WaitingKind::Permission,
            summary: Some("Bash: rm -rf target".to_string()),
            request_id: Some("toolu_1".to_string()),
            since_ms: 1_200,
        });
        summary.ended_at = Some(1_300);
        summary.lost_at = Some(1_400);
        summary.external_id = Some("ext-1".to_string());
        summary.external_sub_id = Some("sub-1".to_string());
        summary.instance = Some("inst-1".to_string());
        summary.resumable = true;
        summary.capabilities = SessionCapabilities {
            decision_via_hook: true,
            input_channel: false,
        };
        summary.reported_by = ReportedBy::Trace;
        summary.revision = 7;

        let value = serde_json::to_value(&summary).unwrap();
        assert_eq!(
            value["id"],
            serde_json::json!("0f8fad5b-d9cb-469f-a165-70867728950e")
        );
        assert_eq!(
            value["parent"],
            serde_json::json!({"kind":"pane","pane":42})
        );
        assert_eq!(value["phase"], serde_json::json!("running"));
        assert_eq!(value["status"], serde_json::json!("waiting"));
        assert_eq!(value["outcome"], serde_json::json!("succeeded"));
        assert_eq!(
            value["waiting"],
            serde_json::json!({
                "kind":"permission",
                "summary":"Bash: rm -rf target",
                "request_id":"toolu_1",
                "since_ms":1200
            })
        );
        assert_eq!(value["capabilities"]["decision_via_hook"], true);
        assert_eq!(value["capabilities"]["input_channel"], false);
        assert_eq!(value["reported_by"], serde_json::json!("trace"));
        assert_eq!(value["revision"], 7);

        let json = serde_json::to_string(&summary).unwrap();
        let back: AgentSessionSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(back, summary);

        // Absent optional fields stay absent in JSON.
        let minimal = sample_summary();
        let value = serde_json::to_value(&minimal).unwrap();
        for absent in [
            "outcome",
            "current",
            "waiting",
            "started_at",
            "ended_at",
            "lost_at",
            "external_id",
            "external_sub_id",
            "instance",
        ] {
            assert!(value.get(absent).is_none(), "{absent} should be absent");
        }
        assert_eq!(value["resumable"], false);
        assert_eq!(
            value["capabilities"],
            serde_json::json!({"decision_via_hook":false,"input_channel":false})
        );
        assert_eq!(value["reported_by"], "explicit");
        assert_eq!(value["revision"], 1);

        // Missing defaulted fields deserialize with their documented defaults.
        let workspace = WorkspaceId::default();
        let wire = serde_json::json!({
            "id": sample_id(),
            "workspace": workspace,
            "agent": "pi",
            "title": "parser fix",
            "phase": "starting",
            "status": "idle",
            "created_at": 10,
            "last_activity_at": 10,
            "unknown_future_field": {"ignored": true}
        });
        let parsed: AgentSessionSummary = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed.parent, None);
        assert_eq!(parsed.cwd, None);
        assert_eq!(parsed.project_root, None);
        assert_eq!(parsed.group, None);
        assert_eq!(parsed.outcome, None);
        assert_eq!(parsed.current, None);
        assert_eq!(parsed.waiting, None);
        assert_eq!(parsed.started_at, None);
        assert_eq!(parsed.ended_at, None);
        assert_eq!(parsed.lost_at, None);
        assert_eq!(parsed.external_id, None);
        assert_eq!(parsed.external_sub_id, None);
        assert_eq!(parsed.instance, None);
        assert!(!parsed.resumable);
        assert_eq!(parsed.capabilities, SessionCapabilities::default());
        assert_eq!(parsed.reported_by, ReportedBy::Explicit);
        assert_eq!(parsed.revision, 0);
    }

    #[test]
    fn serde_enums_and_parent_group_shapes() {
        assert_eq!(
            serde_json::to_value(ParentRef::Pane { pane: 42 }).unwrap(),
            serde_json::json!({"kind":"pane","pane":42})
        );
        assert_eq!(
            serde_json::to_value(ParentRef::Session { id: sample_id() }).unwrap(),
            serde_json::json!({"kind":"session","id":"0f8fad5b-d9cb-469f-a165-70867728950e"})
        );
        let pinned = GroupId::default();
        assert_eq!(
            serde_json::to_value(SessionGroup::Pinned { id: pinned }).unwrap()["kind"],
            "pinned"
        );
        assert_eq!(
            serde_json::to_value(SessionGroup::Repo {
                root: "/repo".to_string()
            })
            .unwrap(),
            serde_json::json!({"kind":"repo","root":"/repo"})
        );
        assert_eq!(
            serde_json::to_value(SessionGroup::SshHost {
                host: "me@host".to_string()
            })
            .unwrap(),
            serde_json::json!({"kind":"ssh_host","host":"me@host"})
        );

        for (phase, wire) in [
            (SessionPhase::Starting, "starting"),
            (SessionPhase::Running, "running"),
            (SessionPhase::Ended, "ended"),
            (SessionPhase::Lost, "lost"),
        ] {
            assert_eq!(serde_json::to_value(phase).unwrap(), wire);
        }
        for (outcome, wire) in [
            (SessionOutcome::Succeeded, "succeeded"),
            (SessionOutcome::Failed, "failed"),
            (SessionOutcome::Cancelled, "cancelled"),
            (SessionOutcome::Unknown, "unknown"),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), wire);
        }
        for (kind, wire) in [
            (WaitingKind::Permission, "permission"),
            (WaitingKind::Question, "question"),
            (WaitingKind::Input, "input"),
            (WaitingKind::Other, "other"),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), wire);
        }
        for (source, wire) in [
            (ReportedBy::Explicit, "explicit"),
            (ReportedBy::Trace, "trace"),
            (ReportedBy::Hook, "hook"),
        ] {
            assert_eq!(serde_json::to_value(source).unwrap(), wire);
        }
        for (status, wire) in [
            (AgentStatus::Idle, "idle"),
            (AgentStatus::Working, "working"),
            (AgentStatus::Waiting, "waiting"),
            (AgentStatus::Done, "done"),
        ] {
            assert_eq!(serde_json::to_value(status).unwrap(), wire);
        }

        // Unknown fields in capabilities are ignored.
        let caps: SessionCapabilities =
            serde_json::from_str(r#"{"decision_via_hook":true,"future":1}"#).unwrap();
        assert!(caps.decision_via_hook);
        assert!(!caps.input_channel);
    }

    #[test]
    fn serde_event_kinds_roundtrip_and_reject_unknown_kind() {
        let cases = [
            (
                AgentSessionEventKind::Start,
                serde_json::json!({"kind":"start"}),
            ),
            (
                AgentSessionEventKind::Prompt {
                    text: "add tests".to_string(),
                },
                serde_json::json!({"kind":"prompt","text":"add tests"}),
            ),
            (
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".to_string()),
                    summary: "cargo test".to_string(),
                    call: None,
                },
                serde_json::json!({
                    "kind":"activity",
                    "phase":"start",
                    "tool":"Bash",
                    "summary":"cargo test"
                }),
            ),
            (
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::End,
                    tool: None,
                    summary: "exit 0".to_string(),
                    call: None,
                },
                serde_json::json!({
                    "kind":"activity",
                    "phase":"end",
                    "summary":"exit 0"
                }),
            ),
            (
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Bash: echo hi".to_string()),
                    request_id: Some("toolu_1".to_string()),
                },
                serde_json::json!({
                    "kind":"waiting",
                    "waiting_kind":"permission",
                    "summary":"Bash: echo hi",
                    "request_id":"toolu_1"
                }),
            ),
            (
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Question,
                    summary: None,
                    request_id: None,
                },
                serde_json::json!({"kind":"waiting","waiting_kind":"question"}),
            ),
            (
                AgentSessionEventKind::Reply {
                    text: "Added three tests.".to_string(),
                },
                serde_json::json!({"kind":"reply","text":"Added three tests."}),
            ),
            (
                AgentSessionEventKind::TurnDone,
                serde_json::json!({"kind":"turn_done"}),
            ),
            (
                AgentSessionEventKind::Error {
                    message: "tool failed".to_string(),
                },
                serde_json::json!({"kind":"error","message":"tool failed"}),
            ),
            (
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded,
                },
                serde_json::json!({"kind":"end","outcome":"succeeded"}),
            ),
        ];

        for (event, expected) in cases {
            let value = serde_json::to_value(&event).unwrap();
            let roundtrip: AgentSessionEventKind = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(roundtrip, event);
            match &event {
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some(_),
                    request_id: Some(_),
                } => {
                    assert_eq!(value["kind"], "waiting");
                    assert_eq!(value["waiting_kind"], "permission");
                    assert_eq!(value["summary"], "Bash: echo hi");
                    assert_eq!(value["request_id"], "toolu_1");
                    assert!(value.get("waiting_kind").is_some());
                }
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Question,
                    summary: None,
                    request_id: None,
                } => {
                    assert_eq!(value, expected);
                    assert!(value.get("summary").is_none());
                    assert!(value.get("request_id").is_none());
                }
                _ => assert_eq!(value, expected),
            }
        }

        // Unknown fields are ignored by serde.
        let event: AgentSessionEventKind =
            serde_json::from_str(r#"{"kind":"prompt","text":"hi","future_field":42}"#).unwrap();
        assert_eq!(
            event,
            AgentSessionEventKind::Prompt {
                text: "hi".to_string()
            }
        );
        let waiting_event: AgentSessionEventKind =
            serde_json::from_str(r#"{"kind":"waiting","waiting_kind":"input","future_field":42}"#)
                .unwrap();
        assert_eq!(
            waiting_event,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Input,
                summary: None,
                request_id: None,
            }
        );

        // Unknown kind is a decode error.
        assert!(
            serde_json::from_str::<AgentSessionEventKind>(r#"{"kind":"future_event"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<AgentSessionEventKind>(r#"{"kind":"activity","phase":"start"}"#)
                .is_ok()
        );

        // Event carrier round-trips with its timestamp and flattened kind.
        let carried = AgentSessionEvent::new(1_234, AgentSessionEventKind::TurnDone);
        let value = serde_json::to_value(&carried).unwrap();
        assert_eq!(value["kind"], "turn_done");
        assert_eq!(value["at_ms"], 1_234);
        let back: AgentSessionEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, carried);

        let entry = AgentSessionLogEntry {
            seq: 1,
            at_ms: 55,
            event: AgentSessionEventKind::Start,
        };
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"seq":1,"at_ms":55,"kind":"start"})
        );
        let back: AgentSessionLogEntry = serde_json::from_value(value).unwrap();
        assert_eq!(back, entry);
    }

    #[test]
    fn truncation_respects_utf8_and_char_boundaries() {
        let s = "aé😀";
        // Byte boundaries: 0..1 a, 1..3 é, 3..7 😀.
        assert_eq!(truncate_utf8_bytes(s, 0), "");
        assert_eq!(truncate_utf8_bytes(s, 1), "a");
        assert_eq!(truncate_utf8_bytes(s, 2), "a");
        assert_eq!(truncate_utf8_bytes(s, 3), "aé");
        assert_eq!(truncate_utf8_bytes(s, 4), "aé");
        assert_eq!(truncate_utf8_bytes(s, 5), "aé");
        assert_eq!(truncate_utf8_bytes(s, 6), "aé");
        assert_eq!(truncate_utf8_bytes(s, 7), s);
        assert_eq!(truncate_utf8_bytes(s, 99), s);

        assert_eq!(truncate_chars(s, 0), "");
        assert_eq!(truncate_chars(s, 1), "a");
        assert_eq!(truncate_chars(s, 2), "aé");
        assert_eq!(truncate_chars(s, 3), s);
        assert_eq!(truncate_chars(s, 99), s);

        let prompt = format!("{}é", "a".repeat(MAX_AGENT_SESSION_PROMPT_BYTES - 1));
        let clipped = normalize_prompt(&prompt);
        assert_eq!(clipped.len(), MAX_AGENT_SESSION_PROMPT_BYTES);
        assert!(clipped.ends_with("a\n…"));

        let reply = "😀".repeat(3000);
        let clipped = normalize_reply(&reply);
        assert_eq!(
            clipped,
            "😀".repeat(MAX_AGENT_SESSION_REPLY_BYTES / 4 - 1) + "\n…",
            "cut between two characters, with room for the mark"
        );

        let title = normalize_title(&"é".repeat(200));
        assert_eq!(title.chars().count(), MAX_AGENT_SESSION_TITLE_CHARS);

        let tool = normalize_tool_name(&"😀".repeat(150));
        assert_eq!(tool.chars().count(), MAX_AGENT_SESSION_TOOL_CHARS);

        let request_id = normalize_request_id(&"r".repeat(300));
        assert_eq!(
            request_id.chars().count(),
            MAX_AGENT_SESSION_REQUEST_ID_CHARS
        );
    }

    #[test]
    fn sanitization_strips_ansi_and_controls_and_collapses_lines() {
        // CSI and OSC sequences plus C0/C1 controls.
        let input = "\x1b[31mred\x1b[0m \x1b]0;window title\x07ok\u{0007}\u{0085}\u{009b}32mgreen";
        assert_eq!(strip_ansi_and_controls(input), "red okgreen");
        assert_eq!(sanitize_multiline(input, 512), "red okgreen");

        // Multi-line preserves newline and tab, strips CR and other controls.
        assert_eq!(
            strip_ansi_and_controls("a\n\tb\r\nc\u{0000}d"),
            "a\n\tb\ncd"
        );
        assert_eq!(sanitize_multiline("a\n\tb\r\nc", 512), "a\n\tb\nc");

        // Single-line fields collapse whitespace runs and trim.
        assert_eq!(sanitize_single_line("  a\n\tb   c \r\n ", 512), "a b c");
        assert_eq!(
            sanitize_single_line("\x1b[1mhello\x1b[0m\nworld", 512),
            "hello world"
        );

        // C1 CSI/OSC forms are removed too; other C1 controls are stripped
        // without eating neighbouring text.
        assert_eq!(
            sanitize_single_line("a\u{009b}31mb\u{009d}0;t\u{0007}c", 512),
            "abc"
        );
        assert_eq!(
            strip_ansi_and_controls("a\u{0080}\u{0090}\u{0098}\u{009e}\u{009f}b"),
            "ab"
        );

        // Unterminated OSC is dropped rather than leaking its payload.
        assert_eq!(strip_ansi_and_controls("before\x1b]0;secret"), "before");

        // Limits apply after stripping.
        let clipped = sanitize_single_line(&format!("\x1b[31m{}\x1b[0m", "x".repeat(600)), 512);
        assert_eq!(clipped.len(), 512);
        let err = normalize_error_message(&format!("{}\nrest", "e".repeat(600)));
        assert_eq!(err.len(), 512);
        assert!(!err.contains("rest"));
    }

    #[test]
    fn agent_key_normalization_maps_aliases_and_keeps_unknown() {
        assert_eq!(normalize_agent_key("claude"), "claude");
        assert_eq!(normalize_agent_key("  Claude  "), "claude");
        assert_eq!(normalize_agent_key("claude-code"), "claude");
        assert_eq!(normalize_agent_key("CLAUDE-CODE"), "claude");
        assert_eq!(normalize_agent_key("codex-cli"), "codex");
        assert_eq!(normalize_agent_key("cursor-agent"), "cursor");
        assert_eq!(normalize_agent_key("agy"), "antigravity");
        assert_eq!(normalize_agent_key("qoder"), "qodercli");
        assert_eq!(normalize_agent_key(" qoder-cn "), "qoderclicn");
        assert_eq!(normalize_agent_key("omp"), "omp");
        assert_eq!(normalize_agent_key("pi"), "pi");

        // Unknown keys are retained lowercased and control-free.
        assert_eq!(normalize_agent_key("My-Agent"), "my-agent");
        assert_eq!(
            normalize_agent_key("\x1b[31mMy-Agent\x1b[0m\u{0007}"),
            "my-agent"
        );
        let long = format!("{}é", "a".repeat(MAX_AGENT_SESSION_AGENT_KEY_BYTES - 1));
        let normalized = normalize_agent_key(&long);
        assert_eq!(normalized.len(), MAX_AGENT_SESSION_AGENT_KEY_BYTES - 1);
        assert!(normalized.is_ascii());

        // Existing canonical-only from_slug semantics stay unchanged.
        assert_eq!(CLIAgent::from_slug("claude-code"), None);
        assert_eq!(CLIAgent::from_slug("codex-cli"), None);
        assert_eq!(CLIAgent::from_slug("claude"), Some(CLIAgent::Claude));
        assert_eq!(CLIAgent::from_slug(" Pi "), Some(CLIAgent::Pi));
    }

    #[test]
    fn title_helpers_derive_from_start_or_first_prompt() {
        assert_eq!(default_agent_session_title("pi"), "pi session");
        assert_eq!(default_agent_session_title(""), "session");
        assert_eq!(
            initial_agent_session_title("pi", Some("  My \n title  ")),
            "My title"
        );
        assert_eq!(initial_agent_session_title("pi", Some("   ")), "pi session");
        assert_eq!(
            title_from_prompt("\x1b[31mFirst\x1b[0m line\nsecond line"),
            Some("First line".to_string())
        );
        assert_eq!(title_from_prompt("\nsecond"), None);
        assert_eq!(title_from_prompt("   "), None);
        assert_eq!(
            title_from_prompt(&"é".repeat(200)).unwrap().chars().count(),
            120
        );
    }

    #[test]
    fn identity_normalization_and_dedup_key() {
        let raw = AgentSessionIdentity {
            parent: Some(ParentRef::Pane { pane: 7 }),
            agent: " Claude-Code ".to_string(),
            external_id: Some("  ext  ".to_string()),
            external_sub_id: Some("   ".to_string()),
            instance: Some(" inst ".to_string()),
        };
        let normalized = raw.normalize().unwrap();
        assert_eq!(normalized.agent, "claude");
        assert_eq!(normalized.external_id.as_deref(), Some("ext"));
        assert_eq!(normalized.external_sub_id, None);
        assert_eq!(normalized.instance.as_deref(), Some("inst"));

        let same = AgentSessionIdentity {
            parent: Some(ParentRef::Pane { pane: 7 }),
            agent: "claude".to_string(),
            external_id: Some("ext".to_string()),
            external_sub_id: None,
            instance: Some("inst".to_string()),
        }
        .normalize()
        .unwrap();
        assert_eq!(normalized.dedup_key(), same.dedup_key());

        let different = AgentSessionIdentity {
            instance: Some("other".to_string()),
            ..same.clone()
        };
        assert_ne!(normalized.dedup_key(), different.dedup_key());

        assert_eq!(normalize_external_id(None).unwrap(), None);
        assert_eq!(normalize_external_id(Some("")).unwrap(), None);
        assert_eq!(
            normalize_external_id(Some(&"a".repeat(MAX_AGENT_SESSION_EXTERNAL_ID_BYTES)))
                .unwrap()
                .unwrap()
                .len(),
            MAX_AGENT_SESSION_EXTERNAL_ID_BYTES
        );
        assert!(
            normalize_external_id(Some(&"a".repeat(MAX_AGENT_SESSION_EXTERNAL_ID_BYTES + 1)))
                .is_err()
        );
        assert!(normalize_instance(Some(&"i".repeat(129))).is_err());
        assert!(normalize_instance(Some(&"i".repeat(128))).is_ok());
        let err = normalize_external_sub_id(Some(&"s".repeat(257))).unwrap_err();
        assert_eq!(err.message, "external_sub_id exceeds 256 bytes");
        let identity = AgentSessionIdentity {
            parent: None,
            agent: "pi".to_string(),
            external_id: None,
            external_sub_id: Some("s".repeat(257)),
            instance: None,
        };
        assert_eq!(
            identity.normalize().unwrap_err().message,
            "external_sub_id exceeds 256 bytes"
        );
        assert!(validate_agent_session_path(&"p".repeat(4096)).is_ok());
        assert!(validate_agent_session_path(&"p".repeat(4097)).is_err());
    }

    #[test]
    fn log_ring_enforces_entry_and_byte_bounds() {
        let mut log = Vec::new();
        for i in 0..=MAX_AGENT_SESSION_LOG_ENTRIES {
            append_agent_session_log_entry(
                &mut log,
                1_000 + i as u64,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".to_string()),
                    summary: format!("step {i}"),
                    call: None,
                },
            );
        }
        assert_eq!(log.len(), MAX_AGENT_SESSION_LOG_ENTRIES);
        assert_eq!(log.first().unwrap().seq, 2);
        assert_eq!(log.last().unwrap().seq, 201);
        assert!(log.windows(2).all(|w| w[0].seq + 1 == w[1].seq));

        // 256 KiB byte bound evicts the oldest entries even below 200 entries.
        let mut log = Vec::new();
        for i in 0..60 {
            append_agent_session_log_entry(
                &mut log,
                2_000 + i,
                AgentSessionEventKind::Reply {
                    text: format!("{i:05}{}", "x".repeat(8_000)),
                },
            );
        }
        assert!(log.len() < 60);
        assert!(agent_session_log_bytes(&log) <= MAX_AGENT_SESSION_LOG_BYTES);
        assert!(log.first().unwrap().seq > 1);
        assert_eq!(log.last().unwrap().seq, 60);
        let total = agent_session_log_bytes(&log);
        let oldest = agent_session_log_entry_bytes(log.first().unwrap());
        assert!(total + oldest > MAX_AGENT_SESSION_LOG_BYTES);

        // Payloads logged by the helper are sanitized and clipped.
        let mut log = Vec::new();
        append_agent_session_log_entry(
            &mut log,
            10,
            AgentSessionEventKind::Reply {
                text: format!("\x1b[31m{}\x1b[0m", "é".repeat(5_000)),
            },
        );
        let AgentSessionEventKind::Reply { text } = &log[0].event else {
            panic!("expected reply");
        };
        assert!(text.len() <= MAX_AGENT_SESSION_REPLY_BYTES);
        assert!(text.is_char_boundary(text.len()));
        assert!(!text.contains('\x1b'));
    }

    #[test]
    fn capacity_and_ttl_boundaries() {
        assert_eq!(MAX_AGENT_SESSIONS_PER_WORKSPACE, 64);
        assert_eq!(MAX_AGENT_SESSIONS_PER_DAEMON, 256);
        assert_eq!(MAX_AGENT_SESSION_LOG_ENTRIES, 200);
        assert_eq!(MAX_AGENT_SESSION_LOG_BYTES, 262_144);

        assert!(workspace_agent_session_capacity_available(63));
        assert!(!workspace_agent_session_capacity_available(64));
        assert!(daemon_agent_session_capacity_available(255));
        assert!(!daemon_agent_session_capacity_available(256));
        assert!(agent_session_capacity_available(63, 255));
        assert!(!agent_session_capacity_available(64, 0));
        assert!(!agent_session_capacity_available(0, 256));

        assert_eq!(clamp_virtual_agent_session_ttl_secs(0), 60);
        assert_eq!(clamp_virtual_agent_session_ttl_secs(59), 60);
        assert_eq!(clamp_virtual_agent_session_ttl_secs(60), 60);
        assert_eq!(clamp_virtual_agent_session_ttl_secs(3600), 3600);
        assert_eq!(clamp_virtual_agent_session_ttl_secs(86_400), 86_400);
        assert_eq!(clamp_virtual_agent_session_ttl_secs(86_401), 86_400);
    }

    #[test]
    fn start_event_appends_log_only_when_missing_and_ignores_terminals() {
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Start,
            1_100,
            Some(ReportedBy::Hook),
        );
        assert!(!result.applied);
        assert_eq!(result.revision, 1);
        assert_eq!(summary.revision, 1);
        assert_eq!(summary.last_activity_at, 1_000);
        assert_eq!(summary.reported_by, ReportedBy::Explicit);
        assert_eq!(log.len(), 1);

        // An active session with no Start in the ring accepts one.
        let mut summary = sample_summary();
        let mut log = Vec::new();
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Start,
            1_200,
            Some(ReportedBy::Trace),
        );
        assert!(result.applied);
        assert_eq!(result.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Starting);
        assert_eq!(summary.status, AgentStatus::Idle);
        assert_eq!(summary.started_at, None);
        assert_eq!(summary.last_activity_at, 1_200);
        assert_eq!(summary.reported_by, ReportedBy::Trace);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].seq, 1);
        assert_eq!(log[0].at_ms, 1_200);
        assert_eq!(log[0].event, AgentSessionEventKind::Start);

        // Lost/ended sessions ignore Event Start even with an empty ring.
        for phase in [SessionPhase::Lost, SessionPhase::Ended] {
            let mut summary = sample_summary();
            summary.phase = phase;
            let mut log = Vec::new();
            let result = summary.apply_event(
                &mut log,
                &AgentSessionEventKind::Start,
                1_300,
                Some(ReportedBy::Hook),
            );
            assert!(!result.applied);
            assert!(log.is_empty());
            assert_eq!(summary.revision, 1);
            assert_eq!(summary.reported_by, ReportedBy::Explicit);
        }
    }

    #[test]
    fn prompt_moves_starting_to_running_and_sets_title_once() {
        let mut summary = sample_summary();
        summary.current = Some("old".to_string());
        summary.waiting = Some(WaitingSummary {
            kind: WaitingKind::Input,
            summary: None,
            request_id: None,
            since_ms: 900,
        });
        let mut log = started_log(1_000);
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Prompt {
                text: "\x1b[1mFix the\x1b[0m parser\nwith tests".to_string(),
            },
            2_000,
            Some(ReportedBy::Trace),
        );
        assert!(result.applied);
        assert_eq!(result.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Running);
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.status, AgentStatus::Working);
        assert_eq!(summary.waiting, None);
        assert_eq!(summary.current, None);
        assert_eq!(summary.title, "Fix the parser");
        assert_eq!(summary.last_activity_at, 2_000);
        assert_eq!(summary.reported_by, ReportedBy::Trace);
        assert_eq!(log.len(), 2);
        assert_eq!(log[1].seq, 2);
        assert!(matches!(
            &log[1].event,
            AgentSessionEventKind::Prompt { text } if text == "Fix the parser\nwith tests"
        ));

        // A later prompt keeps the established title and appends another log.
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Prompt {
                text: "second prompt".to_string(),
            },
            2_100,
            None,
        );
        assert!(result.applied);
        assert_eq!(result.revision, 3);
        assert_eq!(summary.title, "Fix the parser");
        assert_eq!(summary.reported_by, ReportedBy::Trace);
        assert_eq!(log.len(), 3);
        assert_eq!(summary.started_at, Some(2_000));
    }

    #[test]
    fn activity_sets_current_and_clears_waiting() {
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        summary.status = AgentStatus::Waiting;
        summary.started_at = Some(1_500);
        summary.waiting = Some(WaitingSummary {
            kind: WaitingKind::Permission,
            summary: Some("allow?".to_string()),
            request_id: Some("r1".to_string()),
            since_ms: 1_800,
        });
        let mut log = started_log(1_000);
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some("Bash".to_string()),
                summary: "cargo test".to_string(),
                call: None,
            },
            2_000,
            None,
        );
        assert!(result.applied);
        assert_eq!(summary.status, AgentStatus::Working);
        assert_eq!(summary.waiting, None);
        assert_eq!(summary.current.as_deref(), Some("cargo test"));
        assert_eq!(summary.started_at, Some(1_500));
        assert_eq!(summary.revision, 2);

        // Empty summary falls back to the tool label.
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::End,
                tool: Some("Read".to_string()),
                summary: "   ".to_string(),
                call: None,
            },
            2_100,
            None,
        );
        assert_eq!(summary.current.as_deref(), Some("Read"));

        // No summary and no tool clears current.
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::End,
                tool: None,
                summary: String::new(),
                call: None,
            },
            2_200,
            None,
        );
        assert_eq!(summary.current, None);

        // Activity after TurnDone starts a new working action.
        summary.status = AgentStatus::Done;
        let result = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some("Edit".to_string()),
                summary: "src/lib.rs".to_string(),
                call: None,
            },
            2_300,
            None,
        );
        assert!(result.applied);
        assert_eq!(summary.status, AgentStatus::Working);
        assert_eq!(summary.current.as_deref(), Some("src/lib.rs"));
    }

    #[test]
    fn waiting_episode_enter_repeat_update_and_new_episode() {
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        let first = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Permission,
            summary: Some("Bash: ls".to_string()),
            request_id: Some("req-1".to_string()),
        };
        let r = summary.apply_event(&mut log, &first, 2_000, Some(ReportedBy::Hook));
        assert!(r.applied);
        assert!(r.waiting_episode_started);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Running);
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.status, AgentStatus::Waiting);
        let waiting = summary.waiting.as_ref().unwrap();
        assert_eq!(waiting.kind, WaitingKind::Permission);
        assert_eq!(waiting.summary.as_deref(), Some("Bash: ls"));
        assert_eq!(waiting.request_id.as_deref(), Some("req-1"));
        assert_eq!(waiting.since_ms, 2_000);
        assert_eq!(log.len(), 2);

        // Identical repeat with same request_id is ignored entirely.
        let r = summary.apply_event(&mut log, &first, 2_500, Some(ReportedBy::Trace));
        assert!(!r.applied);
        assert!(!r.waiting_episode_started);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.revision, 2);
        assert_eq!(summary.last_activity_at, 2_000);
        assert_eq!(summary.reported_by, ReportedBy::Hook);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 2_000);
        assert_eq!(log.len(), 2);

        // Same request_id with changed kind/summary updates fields, keeps
        // since_ms, appends, bumps revision, and does not re-notify.
        let updated = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Input,
            summary: Some("Type an answer".to_string()),
            request_id: Some("req-1".to_string()),
        };
        let r = summary.apply_event(&mut log, &updated, 3_000, None);
        assert!(r.applied);
        assert!(!r.waiting_episode_started);
        assert_eq!(r.revision, 3);
        assert_eq!(summary.revision, 3);
        assert_eq!(summary.last_activity_at, 3_000);
        let waiting = summary.waiting.as_ref().unwrap();
        assert_eq!(waiting.kind, WaitingKind::Input);
        assert_eq!(waiting.summary.as_deref(), Some("Type an answer"));
        assert_eq!(waiting.request_id.as_deref(), Some("req-1"));
        assert_eq!(waiting.since_ms, 2_000);
        assert_eq!(log.len(), 3);
        assert!(matches!(
            &log[2].event,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Input,
                ..
            }
        ));
        assert_eq!(summary.reported_by, ReportedBy::Hook);

        // Repeating the updated form is ignored.
        let r = summary.apply_event(&mut log, &updated, 3_100, None);
        assert!(!r.applied);
        assert_eq!(summary.revision, 3);
        assert_eq!(log.len(), 3);

        // Different request_id starts a new episode with a fresh since_ms.
        let different = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Input,
            summary: Some("Type an answer".to_string()),
            request_id: Some("req-2".to_string()),
        };
        let r = summary.apply_event(&mut log, &different, 4_000, None);
        assert!(r.applied);
        assert!(r.waiting_episode_started);
        assert_eq!(r.revision, 4);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 4_000);
        assert_eq!(
            summary.waiting.as_ref().unwrap().request_id.as_deref(),
            Some("req-2")
        );
        assert_eq!(log.len(), 4);
    }

    #[test]
    fn waiting_without_request_ids_uses_kind_and_summary_identity() {
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        summary.started_at = Some(1_500);
        let mut log = started_log(1_000);
        let first = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Question,
            summary: Some("Continue?".to_string()),
            request_id: None,
        };
        let r = summary.apply_event(&mut log, &first, 2_000, None);
        assert!(r.applied && r.waiting_episode_started);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 2_000);
        assert_eq!(log.len(), 2);

        // Identical (kind, summary) with both ids None is ignored.
        let r = summary.apply_event(&mut log, &first, 2_500, None);
        assert!(!r.applied);
        assert!(!r.waiting_episode_started);
        assert_eq!(summary.revision, 2);
        assert_eq!(summary.last_activity_at, 2_000);
        assert_eq!(log.len(), 2);

        // Changed summary starts a new episode.
        let changed = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Question,
            summary: Some("Really continue?".to_string()),
            request_id: None,
        };
        let r = summary.apply_event(&mut log, &changed, 3_000, None);
        assert!(r.applied && r.waiting_episode_started);
        assert_eq!(r.revision, 3);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 3_000);
        assert_eq!(
            summary.waiting.as_ref().unwrap().summary.as_deref(),
            Some("Really continue?")
        );
        assert_eq!(log.len(), 3);

        // Changed kind with same summary also starts a new episode.
        let changed_kind = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Other,
            summary: Some("Really continue?".to_string()),
            request_id: None,
        };
        let r = summary.apply_event(&mut log, &changed_kind, 3_500, None);
        assert!(r.applied && r.waiting_episode_started);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 3_500);
        assert_eq!(summary.waiting.as_ref().unwrap().kind, WaitingKind::Other);

        // Adding a request_id when both previously None starts a new episode.
        let with_id = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Other,
            summary: Some("Really continue?".to_string()),
            request_id: Some("r".to_string()),
        };
        let r = summary.apply_event(&mut log, &with_id, 4_000, None);
        assert!(r.applied && r.waiting_episode_started);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 4_000);

        // Dropping the request_id also starts a new episode.
        let without_id = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Other,
            summary: Some("Really continue?".to_string()),
            request_id: None,
        };
        let r = summary.apply_event(&mut log, &without_id, 4_500, None);
        assert!(r.applied && r.waiting_episode_started);
        assert_eq!(summary.waiting.as_ref().unwrap().since_ms, 4_500);
    }

    #[test]
    fn every_other_event_clears_waiting() {
        let waiting_event = AgentSessionEventKind::Waiting {
            kind: WaitingKind::Permission,
            summary: Some("allow".to_string()),
            request_id: Some("r".to_string()),
        };

        let cases: Vec<(AgentSessionEventKind, AgentStatus, Option<SessionPhase>)> = vec![
            (
                AgentSessionEventKind::Prompt {
                    text: "go".to_string(),
                },
                AgentStatus::Working,
                None,
            ),
            (
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".to_string()),
                    summary: "ls".to_string(),
                    call: None,
                },
                AgentStatus::Working,
                None,
            ),
            (
                AgentSessionEventKind::Reply {
                    text: "ok".to_string(),
                },
                AgentStatus::Working,
                None,
            ),
            (AgentSessionEventKind::TurnDone, AgentStatus::Done, None),
            (
                AgentSessionEventKind::Error {
                    message: "boom".to_string(),
                },
                AgentStatus::Working,
                None,
            ),
            (
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed,
                },
                AgentStatus::Done,
                Some(SessionPhase::Ended),
            ),
        ];

        for (event, status, phase) in cases {
            let mut summary = sample_summary();
            summary.phase = SessionPhase::Running;
            summary.started_at = Some(1_500);
            let mut log = started_log(1_000);
            summary.apply_event(&mut log, &waiting_event, 2_000, None);
            assert!(summary.waiting.is_some());
            let r = summary.apply_event(&mut log, &event, 3_000, None);
            assert!(r.applied);
            assert_eq!(
                summary.waiting, None,
                "event {event:?} should clear waiting"
            );
            assert_eq!(summary.status, status);
            if let Some(expected_phase) = phase {
                assert_eq!(summary.phase, expected_phase);
            }
        }
    }

    #[test]
    fn reply_after_turn_done_keeps_done_and_still_logs() {
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        summary.status = AgentStatus::Done;
        summary.started_at = Some(1_500);
        let mut log = started_log(1_000);
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Reply {
                text: "late reply".to_string(),
            },
            2_000,
            Some(ReportedBy::Hook),
        );
        assert!(r.applied);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(summary.waiting, None);
        assert_eq!(summary.reported_by, ReportedBy::Hook);
        assert_eq!(log.len(), 2);
        assert!(matches!(
            &log[1].event,
            AgentSessionEventKind::Reply { text } if text == "late reply"
        ));

        // Reply from starting leaves starting and sets working.
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Reply {
                text: "hello".to_string(),
            },
            2_000,
            None,
        );
        assert!(r.applied);
        assert_eq!(summary.phase, SessionPhase::Running);
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.status, AgentStatus::Working);
    }

    #[test]
    fn turn_done_dedups_until_a_new_work_event() {
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Prompt {
                text: "work".to_string(),
            },
            2_000,
            None,
        );
        let r = summary.apply_event(&mut log, &AgentSessionEventKind::TurnDone, 2_500, None);
        assert!(r.applied);
        assert_eq!(r.revision, 3);
        assert_eq!(summary.phase, SessionPhase::Running);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.current, None);
        assert_eq!(log.len(), 3);

        // Duplicate TurnDone while already done is ignored.
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::TurnDone,
            2_600,
            Some(ReportedBy::Trace),
        );
        assert!(!r.applied);
        assert!(!r.waiting_episode_started);
        assert_eq!(r.revision, 3);
        assert_eq!(summary.revision, 3);
        assert_eq!(summary.last_activity_at, 2_500);
        assert_eq!(summary.reported_by, ReportedBy::Explicit);
        assert_eq!(log.len(), 3);

        // A late Reply does not re-open the turn, so TurnDone stays ignored.
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Reply {
                text: "late".to_string(),
            },
            2_700,
            None,
        );
        let r = summary.apply_event(&mut log, &AgentSessionEventKind::TurnDone, 2_800, None);
        assert!(!r.applied);
        assert_eq!(log.len(), 4);

        // Activity after TurnDone starts working; TurnDone is accepted again.
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: None,
                summary: "next".to_string(),
                call: None,
            },
            3_000,
            None,
        );
        assert_eq!(summary.status, AgentStatus::Working);
        let r = summary.apply_event(&mut log, &AgentSessionEventKind::TurnDone, 3_100, None);
        assert!(r.applied);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(log.len(), 6);

        // Prompt re-opens the turn too.
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Prompt {
                text: "again".to_string(),
            },
            3_200,
            None,
        );
        assert_eq!(summary.status, AgentStatus::Working);
        let r = summary.apply_event(&mut log, &AgentSessionEventKind::TurnDone, 3_300, None);
        assert!(r.applied);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(log.len(), 8);

        // Waiting/Error also move out of done, so TurnDone is accepted.
        for event in [
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Input,
                summary: None,
                request_id: None,
            },
            AgentSessionEventKind::Error {
                message: "x".to_string(),
            },
        ] {
            summary.apply_event(&mut log, &event, 4_000, None);
            assert_ne!(summary.status, AgentStatus::Done);
            let r = summary.apply_event(&mut log, &AgentSessionEventKind::TurnDone, 4_100, None);
            assert!(r.applied);
            assert_eq!(summary.status, AgentStatus::Done);
        }
    }

    #[test]
    fn error_sets_working_and_error_current() {
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Error {
                message: "  tool\nfailed\x1b[0m  ".to_string(),
            },
            2_000,
            Some(ReportedBy::Hook),
        );
        assert!(r.applied);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Running);
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.status, AgentStatus::Working);
        assert_eq!(summary.current.as_deref(), Some("error: tool failed"));
        assert_eq!(summary.reported_by, ReportedBy::Hook);
        assert!(matches!(
            &log[1].event,
            AgentSessionEventKind::Error { message } if message == "tool failed"
        ));

        // Error message and derived current stay within 512 bytes.
        let long = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Error {
                message: "é".repeat(400),
            },
            2_100,
            None,
        );
        assert!(long.applied);
        assert!(summary.current.as_ref().unwrap().len() <= 512);
        assert!(summary.current.as_ref().unwrap().starts_with("error: "));
    }

    #[test]
    fn end_transitions_from_starting_running_and_lost() {
        // From starting: sets started_at, ended_at, ended status, clears state.
        let mut summary = sample_summary();
        summary.current = Some("old".to_string());
        summary.waiting = Some(WaitingSummary {
            kind: WaitingKind::Other,
            summary: None,
            request_id: None,
            since_ms: 900,
        });
        let mut log = started_log(1_000);
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            },
            2_000,
            Some(ReportedBy::Trace),
        );
        assert!(r.applied);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Ended);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(summary.outcome, Some(SessionOutcome::Succeeded));
        assert_eq!(summary.started_at, Some(2_000));
        assert_eq!(summary.ended_at, Some(2_000));
        assert_eq!(summary.lost_at, None);
        assert_eq!(summary.waiting, None);
        assert_eq!(summary.current, None);
        assert_eq!(summary.reported_by, ReportedBy::Trace);
        assert_eq!(log.len(), 2);
        assert_eq!(
            log[1].event,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded
            }
        );

        // From lost: finalizes and clears lost_at.
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Lost;
        summary.status = AgentStatus::Idle;
        summary.started_at = Some(1_200);
        summary.lost_at = Some(1_900);
        let mut log = Vec::new();
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::End {
                outcome: SessionOutcome::Cancelled,
            },
            2_500,
            None,
        );
        assert!(r.applied);
        assert_eq!(summary.phase, SessionPhase::Ended);
        assert_eq!(summary.status, AgentStatus::Done);
        assert_eq!(summary.outcome, Some(SessionOutcome::Cancelled));
        assert_eq!(summary.ended_at, Some(2_500));
        assert_eq!(summary.lost_at, None);
        assert_eq!(summary.started_at, Some(1_200));
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].seq, 1);

        // Lost without a started_at keeps it absent.
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Lost;
        summary.lost_at = Some(1_900);
        let mut log = Vec::new();
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::End {
                outcome: SessionOutcome::Unknown,
            },
            2_600,
            None,
        );
        assert_eq!(summary.started_at, None);
    }

    #[test]
    fn end_report_appends_message_error_before_end() {
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        summary.started_at = Some(1_500);
        let mut log = started_log(1_000);
        let r = summary.apply_end_report(
            &mut log,
            SessionOutcome::Failed,
            Some("\x1b[31mspawn failed\x1b[0m"),
            3_000,
            Some(ReportedBy::Hook),
        );
        assert!(r.applied);
        assert_eq!(r.revision, 2);
        assert_eq!(summary.phase, SessionPhase::Ended);
        assert_eq!(summary.outcome, Some(SessionOutcome::Failed));
        assert_eq!(summary.reported_by, ReportedBy::Hook);
        assert_eq!(log.len(), 3);
        assert_eq!(log[1].seq, 2);
        assert_eq!(log[1].at_ms, 3_000);
        assert_eq!(
            log[1].event,
            AgentSessionEventKind::Error {
                message: "spawn failed".to_string()
            }
        );
        assert_eq!(log[2].seq, 3);
        assert_eq!(log[2].at_ms, 3_000);
        assert_eq!(
            log[2].event,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Failed
            }
        );

        // Empty/whitespace/ANSI-only message appends only End.
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Running;
        let mut log = started_log(1_000);
        summary.apply_end_report(
            &mut log,
            SessionOutcome::Succeeded,
            Some(" \n \x1b[0m "),
            3_000,
            None,
        );
        assert_eq!(log.len(), 2);
        assert!(matches!(
            log[1].event,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded
            }
        ));

        // Report End on an ended session is ignored, including its message.
        let r = summary.apply_end_report(
            &mut log,
            SessionOutcome::Failed,
            Some("late error"),
            3_100,
            Some(ReportedBy::Hook),
        );
        assert!(!r.applied);
        assert_eq!(summary.revision, 2);
        assert_eq!(log.len(), 2);
        assert_eq!(summary.reported_by, ReportedBy::Explicit);
    }

    #[test]
    fn terminal_sessions_ignore_subsequent_events() {
        for phase in [SessionPhase::Ended, SessionPhase::Lost] {
            for event in [
                AgentSessionEventKind::Start,
                AgentSessionEventKind::Prompt {
                    text: "p".to_string(),
                },
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".to_string()),
                    summary: "s".to_string(),
                    call: None,
                },
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("w".to_string()),
                    request_id: Some("r".to_string()),
                },
                AgentSessionEventKind::Reply {
                    text: "r".to_string(),
                },
                AgentSessionEventKind::TurnDone,
                AgentSessionEventKind::Error {
                    message: "e".to_string(),
                },
            ] {
                let mut summary = sample_summary();
                summary.phase = phase;
                summary.status = if phase == SessionPhase::Ended {
                    AgentStatus::Done
                } else {
                    AgentStatus::Idle
                };
                summary.outcome =
                    (phase == SessionPhase::Ended).then_some(SessionOutcome::Succeeded);
                summary.current = Some("kept".to_string());
                let mut log = started_log(1_000);
                let r = summary.apply_event(&mut log, &event, 2_000, Some(ReportedBy::Hook));
                assert!(!r.applied, "{phase:?} should ignore {event:?}");
                assert!(!r.waiting_episode_started);
                assert_eq!(r.revision, 1);
                assert_eq!(summary.revision, 1);
                assert_eq!(summary.phase, phase);
                assert_eq!(summary.last_activity_at, 1_000);
                assert_eq!(summary.reported_by, ReportedBy::Explicit);
                assert_eq!(summary.current.as_deref(), Some("kept"));
                assert_eq!(log.len(), 1);
            }
        }

        // Ended ignores End itself too.
        let mut summary = sample_summary();
        summary.phase = SessionPhase::Ended;
        summary.status = AgentStatus::Done;
        summary.outcome = Some(SessionOutcome::Failed);
        let mut log = started_log(1_000);
        let r = summary.apply_event(
            &mut log,
            &AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            },
            2_000,
            None,
        );
        assert!(!r.applied);
        assert_eq!(summary.outcome, Some(SessionOutcome::Failed));
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn reducer_sanitizes_and_clips_event_payloads_for_summary_and_log() {
        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some(format!("\x1b[31m{}\x1b[0m", "t".repeat(200))),
                summary: format!("{}\nrest", "s".repeat(600)),
                call: None,
            },
            2_000,
            None,
        );
        let AgentSessionEventKind::Activity {
            tool,
            summary: logged,
            ..
        } = &log.last().unwrap().event
        else {
            panic!("expected activity");
        };
        assert_eq!(tool.as_ref().unwrap().chars().count(), 100);
        assert_eq!(logged.len(), 512);
        assert_eq!(summary.current.as_deref(), Some(logged.as_str()));

        let mut summary = sample_summary();
        let mut log = started_log(1_000);
        summary.apply_event(
            &mut log,
            &AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: Some(format!("{}\nmore", "w".repeat(600))),
                request_id: Some(format!("\x1b[0m{}", "r".repeat(200))),
            },
            2_000,
            None,
        );
        let waiting = summary.waiting.as_ref().unwrap();
        assert_eq!(waiting.summary.as_ref().unwrap().len(), 512);
        assert_eq!(
            waiting.request_id.as_ref().unwrap().chars().count(),
            MAX_AGENT_SESSION_REQUEST_ID_CHARS
        );
        assert!(!waiting.request_id.as_ref().unwrap().contains('\x1b'));
        assert!(matches!(
            &log.last().unwrap().event,
            AgentSessionEventKind::Waiting { summary: Some(s), request_id: Some(r), .. }
                if s.len() == 512 && r.chars().count() == 128
        ));
    }

    #[test]
    fn event_carrier_and_free_functions_match_methods() {
        let mut a = sample_summary();
        let mut b = sample_summary();
        let mut log_a = started_log(1_000);
        let mut log_b = started_log(1_000);
        let event = AgentSessionEvent::new(
            2_000,
            AgentSessionEventKind::Prompt {
                text: "hello".to_string(),
            },
        );
        let ra = reduce_agent_session_event(&mut a, &mut log_a, &event, Some(ReportedBy::Trace));
        let rb = b.apply_event(
            &mut log_b,
            &event.kind,
            event.at_ms,
            Some(ReportedBy::Trace),
        );
        assert_eq!(ra, rb);
        assert_eq!(a, b);
        assert_eq!(log_a, log_b);

        let mut c = sample_summary();
        let mut d = sample_summary();
        let mut log_c = started_log(1_000);
        let mut log_d = started_log(1_000);
        let rc = reduce_agent_session_event_kind(
            &mut c,
            &mut log_c,
            &AgentSessionEventKind::TurnDone,
            3_000,
            None,
        );
        let rd = reduce_agent_session_event(
            &mut d,
            &mut log_d,
            &AgentSessionEvent::new(3_000, AgentSessionEventKind::TurnDone),
            None,
        );
        assert_eq!(rc, rd);
        assert_eq!(c, d);
        assert_eq!(log_c, log_d);
    }

    #[test]
    fn decision_capability_is_limited_to_real_hook_agents() {
        for agent in ["claude", "claude-code", " Claude ", "codex", "codex-cli"] {
            assert!(agent_supports_hook_decisions(agent), "{agent}");
        }
        for agent in ["", "pi", "cursor", "gemini", "qwen", "unknown"] {
            assert!(!agent_supports_hook_decisions(agent), "{agent}");
        }
        assert_eq!(AgentSessionDecision::Allow.as_str(), "allow");
        assert_eq!(AgentSessionDecision::Deny.as_str(), "deny");
        assert_eq!(
            serde_json::to_value(AgentSessionDecision::Allow).unwrap(),
            serde_json::json!("allow")
        );
        assert_eq!(
            serde_json::from_value::<AgentSessionDecision>(serde_json::json!("deny")).unwrap(),
            AgentSessionDecision::Deny
        );
    }

    #[test]
    fn decision_request_id_validation_bounds_and_charset() {
        assert!(validate_decision_request_id("a").is_ok());
        assert!(validate_decision_request_id(&"x".repeat(128)).is_ok());
        assert!(validate_decision_request_id("A-z_0.9:foo").is_ok());
        for bad in [
            "",
            "has space",
            "line\nbreak",
            "esc\x1b[31m",
            "slash/id",
            "quote\"id",
            &"x".repeat(129),
            "ü",
        ] {
            assert!(
                validate_decision_request_id(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }

    fn resumable(agent: &str, external_id: &str, phase: SessionPhase) -> AgentSessionSummary {
        let mut summary = sample_summary();
        summary.agent = agent.to_string();
        summary.external_id = Some(external_id.to_string());
        summary.resumable = true;
        summary.phase = phase;
        summary
    }

    #[test]
    fn resume_and_fork_plan_gate_and_build_agent_specific_commands() {
        let claude = resumable("claude-code", "abc-123", SessionPhase::Ended);
        let plan =
            plan_agent_session_action(&claude, AgentSessionAction::Resume, false, false, None)
                .unwrap();
        assert_eq!(plan.action, AgentSessionAction::Resume);
        assert_eq!(plan.agent, CLIAgent::Claude);
        assert_eq!(plan.command, "claude --resume abc-123");
        assert_eq!(plan.cwd.as_deref(), Some("/tmp/project"));

        let fork = plan_agent_session_action(&claude, AgentSessionAction::Fork, false, false, None)
            .unwrap();
        assert_eq!(fork.action, AgentSessionAction::Fork);
        assert_eq!(fork.command, "claude --resume abc-123 --fork-session");
        assert_ne!(plan.command, fork.command);

        let codex = resumable("codex-cli", "0199-x", SessionPhase::Lost);
        assert_eq!(
            plan_agent_session_action(&codex, AgentSessionAction::Resume, false, false, None)
                .unwrap()
                .command,
            "codex resume 0199-x"
        );
        assert_eq!(
            plan_agent_session_action(&codex, AgentSessionAction::Fork, false, false, None)
                .unwrap()
                .command,
            "codex fork 0199-x"
        );

        let pi = resumable("pi", "0199-pi", SessionPhase::Ended);
        assert_eq!(
            plan_agent_session_action(&pi, AgentSessionAction::Resume, false, false, None)
                .unwrap()
                .command,
            "pi --session 0199-pi"
        );
        assert_eq!(
            plan_agent_session_action(&pi, AgentSessionAction::Fork, false, false, None)
                .unwrap_err(),
            AgentSessionActionBlocker::UnsupportedFork
        );

        // Configured launch flags replay only on the agent's safe flag subset.
        let flags: Vec<String> = ["claude", "--model", "opus"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            plan_agent_session_action(
                &claude,
                AgentSessionAction::Resume,
                false,
                false,
                Some(&flags)
            )
            .unwrap()
            .command,
            "claude --model opus --resume abc-123"
        );
        // --no-session opts out of saved sessions entirely.
        let no_session: Vec<String> = ["pi", "--no-session"]
            .into_iter()
            .map(str::to_string)
            .collect();
        assert_eq!(
            plan_agent_session_action(
                &pi,
                AgentSessionAction::Resume,
                false,
                false,
                Some(&no_session)
            )
            .unwrap_err(),
            AgentSessionActionBlocker::NotResumable
        );
    }

    #[test]
    fn resume_and_fork_plan_rejects_every_disabled_state_with_a_reason() {
        let ended = resumable("claude", "abc-123", SessionPhase::Ended);
        assert_eq!(
            plan_agent_session_action(&ended, AgentSessionAction::Resume, true, false, None)
                .unwrap_err(),
            AgentSessionActionBlocker::RemoteWorkspace
        );
        assert_eq!(
            plan_agent_session_action(&ended, AgentSessionAction::Resume, false, true, None)
                .unwrap_err(),
            AgentSessionActionBlocker::RemoteOffline
        );
        for phase in [SessionPhase::Starting, SessionPhase::Running] {
            assert_eq!(
                plan_agent_session_action(
                    &resumable("claude", "abc-123", phase),
                    AgentSessionAction::Resume,
                    false,
                    false,
                    None
                )
                .unwrap_err(),
                AgentSessionActionBlocker::StillRunning
            );
        }
        let mut not_resumable = ended.clone();
        not_resumable.resumable = false;
        assert_eq!(
            plan_agent_session_action(
                &not_resumable,
                AgentSessionAction::Resume,
                false,
                false,
                None
            )
            .unwrap_err(),
            AgentSessionActionBlocker::NotResumable
        );
        let mut no_id = ended.clone();
        no_id.external_id = Some("   ".into());
        assert_eq!(
            plan_agent_session_action(&no_id, AgentSessionAction::Resume, false, false, None)
                .unwrap_err(),
            AgentSessionActionBlocker::NoExternalId
        );
        assert_eq!(
            plan_agent_session_action(
                &resumable("aider", "abc-123", SessionPhase::Ended),
                AgentSessionAction::Resume,
                false,
                false,
                None
            )
            .unwrap_err(),
            AgentSessionActionBlocker::UnsupportedAgent
        );
        assert_eq!(
            plan_agent_session_action(
                &resumable("claude", "x; rm -rf ~", SessionPhase::Ended),
                AgentSessionAction::Resume,
                false,
                false,
                None
            )
            .unwrap_err(),
            AgentSessionActionBlocker::InvalidSessionId
        );
        assert!(
            AgentSessionActionBlocker::NotResumable
                .message()
                .contains("--no-session")
        );
        assert_eq!(AgentSessionAction::Resume.as_str(), "resume");
        assert_eq!(AgentSessionAction::Fork.as_str(), "fork");
    }
}
