//! Phase 2d hook ownership routing.
//!
//! The decision whether a hook report belongs to the pane's own agent or to a
//! virtual child is a pure function of pane facts and the report fields. The
//! daemon fills `PaneHookFacts` from its foreground process cache and from the
//! registry, and calls [`route_hook`] regardless of the host platform so the
//! non-Linux/macOS fallback path is exercised by ordinary unit tests too.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::agent_session::{
    ActivityCall, ActivityPhase, AgentSessionEventKind, AgentSessionId, AgentSessionInputError,
    MAX_AGENT_SESSION_EXTERNAL_SUB_ID_BYTES, ParentRef, SessionOutcome, WaitingKind,
    normalize_activity_summary, normalize_agent_key, normalize_prompt, normalize_reply,
    normalize_request_id, normalize_task, normalize_title, normalize_tool_name,
};
use crate::core::cli_agent::{AgentPrompt, AgentPromptKind, AgentReadout, CLIAgent};
use crate::core::tool_operation::ToolOperation;

/// Caps agreed for the hook fields that were not frozen by Phase 0.
pub const HOOK_MODE_MAX_BYTES: usize = 128;
pub const HOOK_AGENT_ID_MAX_BYTES: usize = MAX_AGENT_SESSION_EXTERNAL_SUB_ID_BYTES;
pub const HOOK_AGENT_TYPE_MAX_BYTES: usize = 512;

/// Sentinel event names the hook bridge can produce. Unknown additive events
/// map to `Unknown` so the daemon can acknowledge and drop them without
/// sending the hook back to its tty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEventName {
    SessionStart,
    PromptSubmit,
    PermissionRequest,
    QuestionAsked,
    ToolStart,
    ToolEnd,
    ToolComplete,
    /// All the calls that the agent made together have ended.
    ToolBatchEnd,
    Notification,
    Stop,
    SessionEnd,
    SubagentStart,
    SubagentStop,
    UiPromptEnd,
    Unknown,
}

impl HookEventName {
    pub fn is_known(self) -> bool {
        !matches!(self, HookEventName::Unknown)
    }
}

/// A subagent whose name and task a report knows. For Claude that is the result
/// of the tool that launched it, reported by whoever used the tool: the
/// subagent's own reports carry only its id and its type. A Codex subagent says
/// its name itself when it starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookLaunch {
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// The subagent is still at work, so a missing row may be created for it.
    #[serde(default)]
    pub running: bool,
    /// The subagent ran in the foreground, so it is over now that the tool
    /// returns. Neither of the two when the result says something else.
    #[serde(default)]
    pub finished: bool,
}

/// What Claude still has running in the background when a turn of its own ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookBackground {
    pub ids: Vec<String>,
    /// When the hook got the list, in Unix milliseconds. The report can take a
    /// while to arrive, and says nothing about what has started since.
    pub at_ms: u64,
}

impl HookBackground {
    /// All of it or nothing: whoever is missing from it is taken to be over.
    pub fn normalized(&self) -> Option<Self> {
        Some(Self {
            ids: self
                .ids
                .iter()
                .map(|id| hook_subagent_id(id))
                .collect::<Option<_>>()?,
            at_ms: self.at_ms,
        })
    }
}

/// A subagent's id as rows are looked up by. `None` when it breaks the identity
/// rules: it is never clipped, since two ids clipped alike would be one row.
pub fn hook_subagent_id(id: &str) -> Option<String> {
    if id.trim().len() > HOOK_AGENT_ID_MAX_BYTES {
        return None;
    }
    let id = crate::core::agent_session::sanitize_single_line(id, HOOK_AGENT_ID_MAX_BYTES);
    (!id.is_empty()).then_some(id)
}

impl HookLaunch {
    /// Every text sanitized and clipped. `None` when the id breaks the identity
    /// rules.
    pub fn normalized(&self) -> Option<Self> {
        Some(Self {
            agent_id: hook_subagent_id(&self.agent_id)?,
            name: self
                .name
                .as_deref()
                .map(normalize_title)
                .filter(|name| !name.is_empty()),
            task: self
                .task
                .as_deref()
                .map(normalize_task)
                .filter(|task| !task.trim().is_empty()),
            running: self.running,
            finished: self.finished,
        })
    }
}

/// The allowlisted fields of a hook report, parsed and sanitized for virtual
/// session consumption. The pane path continues to use the existing
/// `parse_agent_event_body` parser and its semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookPayload {
    pub agent_key: String,
    pub agent: Option<CLIAgent>,
    pub event: HookEventName,
    pub raw_event: String,
    pub session_id: Option<String>,
    pub message: Option<String>,
    /// What a `Notification` of Claude's is about, where the hook says so.
    pub notification_type: Option<String>,
    pub cwd: Option<String>,
    pub source: Option<String>,
    pub readout: AgentReadout,
    /// Pi metadata cap 128 bytes; never used alone to classify ownership.
    pub mode: Option<String>,
    pub agent_pid: Option<u32>,
    /// Claude subagent id, capped to 256 bytes.
    pub agent_id: Option<String>,
    /// Claude subagent type, capped to 512 bytes.
    pub agent_type: Option<String>,
    /// Canonical spelling preferred; `isSidechain` is accepted as an alias.
    pub is_sidechain: bool,
    pub tool_name: Option<String>,
    /// Canonical summary for tool activity; `summary` is accepted as fallback.
    pub tool_summary: Option<String>,
    /// Canonical summary for settled replies/waiting; `tool_summary` is
    /// accepted as fallback when the bridge emitted only one alias.
    pub summary: Option<String>,
    pub prompt_text: Option<String>,
    pub prompt: Option<AgentPrompt>,
    /// Opaque daemon-bound decision request id minted by the hook bridge.
    pub request_id: Option<String>,
    /// The hook bridge can wait for an allow/deny decision through this hook.
    pub decision_via_hook: bool,
    /// All of what the tool call a decision is asked about would do. It goes
    /// with the pending decision, and not into the session's events.
    pub operation: Option<ToolOperation>,
    /// What the host says about the tool call a tool report is about.
    pub call: Option<ActivityCall>,
    /// What the agent handed back, in full rather than as a summary.
    pub reply: Option<String>,
    pub launched: Option<HookLaunch>,
    /// `None` when the report does not say.
    pub background: Option<HookBackground>,
}

impl HookPayload {
    /// The background work a session still has, by id, and as of when, from a
    /// report that speaks for all of it: the end of a turn that says so, or the
    /// end of the session, which leaves none under its id for good. After a `/clear` or a `/resume` as well:
    /// a subagent in the background goes on, and reports under the id of the
    /// session that comes next. Only Claude's, whose subagents do not all
    /// report their own end.
    pub fn session_background(&self) -> Option<(&[String], u64)> {
        if self.agent != Some(CLIAgent::Claude) || self.agent_id.is_some() || self.is_sidechain {
            return None;
        }
        match self.event {
            HookEventName::Stop => self
                .background
                .as_ref()
                .map(|background| (background.ids.as_slice(), background.at_ms)),
            HookEventName::SessionEnd => Some((&[], u64::MAX)),
            _ => None,
        }
    }

    /// Whether this is Claude saying that a request for permission is still
    /// open. It says so some seconds after the request itself, which only an
    /// older Claude does not report, and never for whom: a request of a
    /// subagent reads as one of the main agent. A hook from before
    /// `notification_type` is taken to say the same.
    pub fn repeats_a_request(&self) -> bool {
        self.agent == Some(CLIAgent::Claude)
            && self.event == HookEventName::Notification
            && self
                .notification_type
                .as_deref()
                .is_none_or(|kind| kind == "permission_prompt")
    }
}

fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    })
}

fn pid_value(value: &Value) -> Option<u32> {
    let raw = match value {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    if raw == 0 {
        return None;
    }
    u32::try_from(raw).ok()
}

fn parse_pid(value: &Value) -> Option<u32> {
    for key in [
        "agent_pid",
        "agentPid",
        "CLAUDE_PID",
        "claude_pid",
        "claudePid",
    ] {
        if let Some(pid) = value.get(key).and_then(pid_value) {
            return Some(pid);
        }
    }
    None
}

fn parse_event_name(raw: &str, value: &Value) -> HookEventName {
    match raw {
        "session-start" => HookEventName::SessionStart,
        "prompt-submit" | "before_agent_start" | "before-agent-start" | "beforeAgentStart" => {
            HookEventName::PromptSubmit
        }
        "permission-request" => HookEventName::PermissionRequest,
        "question-asked" => HookEventName::QuestionAsked,
        "tool-start" | "tool_execution_start" => HookEventName::ToolStart,
        "tool-end" | "tool_execution_end" => HookEventName::ToolEnd,
        "tool-complete" => HookEventName::ToolComplete,
        "tool-batch-end" => HookEventName::ToolBatchEnd,
        "notification" => HookEventName::Notification,
        "stop" | "agent_settled" => HookEventName::Stop,
        "session-end" | "session_shutdown" | "session-shutdown" => HookEventName::SessionEnd,
        "subagent-start" => HookEventName::SubagentStart,
        "subagent-stop" => HookEventName::SubagentStop,
        "ui_prompt_end" => HookEventName::UiPromptEnd,
        "ui_prompt_start" => {
            let confirm = str_field(value, &["kind"]).is_some_and(|kind| {
                kind.eq_ignore_ascii_case("confirm") || kind.eq_ignore_ascii_case("permission")
            });
            if confirm {
                HookEventName::PermissionRequest
            } else {
                HookEventName::QuestionAsked
            }
        }
        _ => HookEventName::Unknown,
    }
}

/// A hook body that is not a hook report at all, or one whose identity field
/// breaks the frozen identity rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookParseError {
    NotHook,
    InvalidIdentity,
}

/// Parse a hook JSON body, distinguishing a non-hook body from a report whose
/// `agent_id` exceeds the frozen 256-byte identity cap. Overlong ids are
/// rejected, never clipped, because clipping distinct ids together would
/// collide their virtual-session identities.
pub fn parse_hook_payload_checked(json: &[u8]) -> Result<HookPayload, HookParseError> {
    let value: Value = serde_json::from_slice(json).map_err(|_| HookParseError::NotHook)?;
    let raw_event = value
        .get("event")
        .and_then(Value::as_str)
        .ok_or(HookParseError::NotHook)?
        .to_string();
    let event = parse_event_name(&raw_event, &value);

    let agent_key = str_field(&value, &["agent"])
        .map(normalize_agent_key)
        .unwrap_or_default();
    let agent = CLIAgent::from_slug(&agent_key);

    let session_id = str_field(&value, &["session_id", "sessionId", "conversation_id"])
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let message = str_field(&value, &["message"])
        .map(normalize_activity_summary)
        .filter(|text| !text.is_empty());
    let cwd = str_field(&value, &["cwd", "working_dir"])
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let source = str_field(&value, &["source"]).map(str::to_string);
    let mode = str_field(&value, &["mode"])
        .map(|text| crate::core::agent_session::sanitize_single_line(text, HOOK_MODE_MAX_BYTES))
        .filter(|text| !text.is_empty());
    let agent_id = match str_field(&value, &["agent_id", "agentId"]) {
        Some(text) if text.trim().len() > HOOK_AGENT_ID_MAX_BYTES => {
            return Err(HookParseError::InvalidIdentity);
        }
        Some(text) => Some(crate::core::agent_session::sanitize_single_line(
            text,
            HOOK_AGENT_ID_MAX_BYTES,
        ))
        .filter(|text| !text.is_empty()),
        None => None,
    };
    let agent_type = str_field(&value, &["agent_type", "agentType"])
        .map(|text| {
            crate::core::agent_session::sanitize_single_line(text, HOOK_AGENT_TYPE_MAX_BYTES)
        })
        .filter(|text| !text.is_empty());
    let is_sidechain = is_sidechain(&value);
    let tool_name = str_field(&value, &["tool_name", "toolName", "name"])
        .map(normalize_tool_name)
        .filter(|text| !text.is_empty());

    let explicit_tool_summary = str_field(&value, &["tool_summary", "toolSummary"]);
    let explicit_summary = str_field(
        &value,
        &[
            "summary",
            "last_reply",
            "lastReply",
            "last_assistant_message",
            "lastAssistantMessage",
        ],
    );
    let tool_summary = explicit_tool_summary
        .or(explicit_summary)
        .map(normalize_activity_summary)
        .filter(|text| !text.is_empty());
    let summary = explicit_summary
        .or(explicit_tool_summary)
        .map(normalize_activity_summary)
        .filter(|text| !text.is_empty());

    let (prompt_text, prompt) = match value.get("prompt") {
        Some(Value::String(text)) => {
            let text = normalize_prompt(text);
            ((!text.is_empty()).then_some(text), None)
        }
        Some(value @ Value::Object(_)) => {
            let prompt = serde_json::from_value::<AgentPrompt>(value.clone())
                .ok()
                .and_then(AgentPrompt::sanitized);
            (None, prompt)
        }
        _ => (None, None),
    };
    let mut readout = AgentReadout::default();
    readout.permission_mode = str_field(&value, &["permission_mode"]).map(str::to_string);
    readout.model = str_field(&value, &["model"]).map(str::to_string);
    readout.effort = str_field(&value, &["effort"]).map(str::to_string);
    let request_id = str_field(&value, &["request_id"])
        .map(|text| crate::core::agent_session::sanitize_single_line(text, usize::MAX))
        .filter(|text| !text.is_empty());
    let decision_via_hook = value
        .get("decision_via_hook")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Additive objects: one that does not parse is left out, the report stays.
    let call = value
        .get("call")
        .and_then(|call| ActivityCall::deserialize(call).ok())
        .and_then(|call| call.normalized());
    let operation = value
        .get("operation")
        .and_then(|operation| ToolOperation::deserialize(operation).ok())
        .and_then(ToolOperation::normalized);
    let launched = value
        .get("launched")
        .and_then(|launched| HookLaunch::deserialize(launched).ok())
        .and_then(|launched| launched.normalized())
        .map(|launched| HookLaunch {
            // Only the result of the tool that launched it says so.
            finished: launched.finished
                && !launched.running
                && agent == Some(CLIAgent::Claude)
                && event == HookEventName::ToolComplete,
            ..launched
        });
    let background = value
        .get("background")
        .and_then(|background| HookBackground::deserialize(background).ok())
        .and_then(|background| background.normalized());
    let reply = str_field(&value, &["reply"])
        .map(normalize_reply)
        .filter(|text| !text.trim().is_empty());

    Ok(HookPayload {
        agent_key,
        agent,
        event,
        raw_event,
        session_id,
        message,
        notification_type: str_field(&value, &["notification_type"]).map(str::to_string),
        cwd,
        source,
        readout,
        mode,
        agent_pid: parse_pid(&value),
        agent_id,
        agent_type,
        is_sidechain,
        tool_name,
        tool_summary,
        summary,
        prompt_text,
        prompt,
        request_id,
        decision_via_hook,
        operation,
        call,
        reply,
        launched,
        background,
    })
}

/// Parse a hook JSON body without letting unknown additive fields or events
/// fail the report. Returns `None` when the body is not JSON, has no event
/// name, or carries an overlong identity field.
pub fn parse_hook_payload(json: &[u8]) -> Option<HookPayload> {
    parse_hook_payload_checked(json).ok()
}

/// Whether `json` is the report of a subagent, whose directory and calls are
/// its own and not those of the agent the user talks to.
///
/// An id too long to be kept is one all the same, so this does not go by
/// [`parse_hook_payload_checked`]. Only of Claude and Codex is it known that an
/// id is a subagent's; another agent may mean itself.
pub fn is_a_subagents(json: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(json) else {
        return false;
    };
    let agent = str_field(&value, &["agent"]).map(normalize_agent_key);
    let agent = agent.as_deref().and_then(CLIAgent::from_slug);
    matches!(agent, Some(CLIAgent::Claude | CLIAgent::Codex))
        && (str_field(&value, &["agent_id", "agentId"]).is_some() || is_sidechain(&value))
}

fn is_sidechain(value: &Value) -> bool {
    value
        .get("is_sidechain")
        .or_else(|| value.get("isSidechain"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether the platform has foreground process-group detection. Pure routing
/// tests set this either way; the daemon derives it from the target OS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForegroundDetection {
    Available,
    Unavailable,
}

/// Pane-side facts used by hook ownership routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneHookFacts {
    pub pane: u64,
    pub pane_agent: Option<CLIAgent>,
    pub pane_session_id: Option<String>,
    pub cached_agent_pid: Option<u32>,
    pub pane_cwd: Option<String>,
    pub detection: ForegroundDetection,
}

/// Hook-side identity fields used by ownership routing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookOwnershipInput {
    pub agent_key: String,
    pub event: HookEventName,
    pub session_id: Option<String>,
    pub agent_pid: Option<u32>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub is_sidechain: bool,
    pub cwd: Option<String>,
    /// Whether the payload's self-reported agent pid descends from the pane's
    /// shell. False when the process is gone or the platform cannot inspect it.
    pub agent_pid_descends_from_shell: bool,
    /// Whether that process is the agent in front of the pane, although the one
    /// that was found there is another: a script or `npx` that started it, and
    /// waits for it. False where processes in front cannot be told.
    pub agent_in_front: bool,
    /// Matching virtual session whose `external_id` is this report's
    /// `session_id`, used to nest a subagent under a trace/main row.
    pub matched_virtual_session: Option<AgentSessionId>,
    /// What the row of the subagent the report names hangs under, if it has one.
    pub known_parent: Option<ParentRef>,
}

impl HookOwnershipInput {
    pub fn from_payload(
        payload: &HookPayload,
        agent_pid_descends_from_shell: bool,
        matched_virtual_session: Option<AgentSessionId>,
    ) -> Self {
        Self {
            agent_key: payload.agent_key.clone(),
            event: payload.event,
            session_id: payload.session_id.clone(),
            agent_pid: payload.agent_pid,
            agent_id: payload.agent_id.clone(),
            agent_type: payload.agent_type.clone(),
            is_sidechain: payload.is_sidechain,
            cwd: payload.cwd.clone(),
            agent_pid_descends_from_shell,
            agent_in_front: false,
            matched_virtual_session,
            known_parent: None,
        }
    }
}

/// Why an ambiguous or unsupported report was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookIgnoreReason {
    UnsupportedAgent,
    SidechainWithoutId,
    Ambiguous,
}

/// A child virtual session target built from a confirmed hook identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookChildRoute {
    /// The pane the report comes from. What the row hangs under can be in
    /// another one: a session that was resumed here may have its row there.
    pub pane: Option<u64>,
    pub parent: ParentRef,
    pub agent: String,
    pub external_id: Option<String>,
    pub external_sub_id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
}

/// The ownership decision for one hook report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookRoute {
    /// Existing pane event path; no virtual row is created.
    Pane,
    /// Confirmed child virtual session target.
    Child(HookChildRoute),
    /// Ambiguous/unsupported; acknowledge and drop without touching anything.
    Ignore(HookIgnoreReason),
}

impl HookChildRoute {
    pub fn identity(&self) -> AgentSessionIdentity {
        AgentSessionIdentity {
            parent: Some(self.parent.clone()),
            agent: self.agent.clone(),
            external_id: self.external_id.clone(),
            external_sub_id: self.external_sub_id.clone(),
            instance: None,
        }
    }

    pub fn normalized_identity(&self) -> Result<AgentSessionIdentity, AgentSessionInputError> {
        self.identity().normalize()
    }
}

use crate::core::agent_session::AgentSessionIdentity;

/// The row the subagent a report launched belongs in. It hangs where the
/// subagent's own reports put it: under the main virtual session when there is
/// one, else under the pane. A launch by another subagent moves it from there
/// (see `AgentSessionRegistry::apply_hook_launch`).
pub fn launched_child_route(
    facts: &PaneHookFacts,
    input: &HookOwnershipInput,
    launch: &HookLaunch,
) -> HookChildRoute {
    HookChildRoute {
        pane: Some(facts.pane),
        parent: input
            .known_parent
            .clone()
            .or_else(|| {
                input
                    .matched_virtual_session
                    .map(|id| ParentRef::Session { id })
            })
            .unwrap_or(ParentRef::Pane { pane: facts.pane }),
        agent: normalize_agent_key(&input.agent_key),
        external_id: input.session_id.clone(),
        external_sub_id: Some(launch.agent_id.clone()),
        title: launch.name.clone(),
        cwd: input.cwd.clone().or_else(|| facts.pane_cwd.clone()),
    }
}

/// Platform-independent ownership routing. All fallbacks are explicit inputs,
/// so the same tests run on every host OS.
pub fn route_hook(facts: &PaneHookFacts, input: &HookOwnershipInput) -> HookRoute {
    let agent_key = normalize_agent_key(&input.agent_key);
    let canonical = CLIAgent::from_slug(&agent_key);
    if canonical.is_none() {
        // Unknown agent names carry no identity we can place. A report with no
        // agent at all keeps the old pane behavior for old emitters.
        return if input.agent_key.trim().is_empty() {
            HookRoute::Pane
        } else {
            HookRoute::Ignore(HookIgnoreReason::UnsupportedAgent)
        };
    }
    let canonical = canonical.expect("checked above");

    let child_cwd = || input.cwd.clone().or_else(|| facts.pane_cwd.clone());
    let pane_parent = ParentRef::Pane { pane: facts.pane };

    // Codex and jcode run their hooks in one server that all their sessions
    // share, so neither the process nor its environment says whose a report is;
    // the session does. A Codex subagent's report names the session of the
    // agent the user talks to next to its own id, and belongs to the pane, or
    // the virtual session, that is known to run that session. A subagent with a
    // row keeps it when the pane goes on to another session (`/new`), or
    // nothing would ever end that row. Only its start makes one: Codex runs a
    // hook once the user trusts it, so from an older set of hooks the calls of a
    // subagent come without its start and its end. Everything else is the
    // pane's own.
    if canonical == CLIAgent::Codex && input.agent_id.is_some() {
        let in_pane = input.session_id.is_some() && input.session_id == facts.pane_session_id;
        let starts = input.event == HookEventName::SubagentStart;
        let parent = match (&input.known_parent, input.matched_virtual_session) {
            (Some(parent), _) => parent.clone(),
            (None, Some(id)) if starts => ParentRef::Session { id },
            (None, None) if starts && in_pane => pane_parent,
            _ => return HookRoute::Ignore(HookIgnoreReason::Ambiguous),
        };
        return HookRoute::Child(HookChildRoute {
            pane: Some(facts.pane),
            parent,
            agent: agent_key,
            external_id: input.session_id.clone(),
            external_sub_id: input.agent_id.clone(),
            title: input.agent_type.clone(),
            cwd: child_cwd(),
        });
    }
    if matches!(canonical, CLIAgent::Codex | CLIAgent::Jcode) {
        return HookRoute::Pane;
    }

    // Rule 3: Claude subagent identity wins over pane matching. A subagent's
    // session_id is the main session id, so it is also nested under the main
    // virtual row when that row already exists.
    if canonical == CLIAgent::Claude && input.agent_id.is_some() {
        let parent = input
            .matched_virtual_session
            .map(|id| ParentRef::Session { id })
            .unwrap_or_else(|| pane_parent.clone());
        return HookRoute::Child(HookChildRoute {
            pane: Some(facts.pane),
            parent,
            agent: "claude".to_string(),
            external_id: input.session_id.clone(),
            external_sub_id: input.agent_id.clone(),
            title: input.agent_type.clone(),
            cwd: child_cwd(),
        });
    }
    if canonical == CLIAgent::Claude && input.is_sidechain {
        // A sidechain marker without agent_id has no child key; never let it
        // overwrite the pane's main session.
        return HookRoute::Ignore(HookIgnoreReason::SidechainWithoutId);
    }

    // Prime Agent's detached background daemon reports with its own pid while
    // the pane is running Prime Agent. That is the pane's agent, not a child.
    if canonical == CLIAgent::PrimeAgent && facts.pane_agent == Some(CLIAgent::PrimeAgent) {
        return HookRoute::Pane;
    }

    // Of the others only Pi-family processes can create hook-routed children.
    if !matches!(
        canonical,
        CLIAgent::Claude | CLIAgent::Pi | CLIAgent::OhMyPi | CLIAgent::PrimeAgent
    ) {
        return HookRoute::Pane;
    }

    let session_matches_pane =
        input.session_id.is_some() && input.session_id == facts.pane_session_id;
    let pid_matches_pane = input.agent_pid.is_some() && input.agent_pid == facts.cached_agent_pid;
    if session_matches_pane || pid_matches_pane || input.agent_in_front {
        return HookRoute::Pane;
    }

    let has_new_session = input.session_id.is_some()
        && input.session_id.as_deref() != facts.pane_session_id.as_deref();
    let different_pid = input.agent_pid.is_some() && input.agent_pid != facts.cached_agent_pid;

    // Bootstrap: before the pane has either a session id or a cached agent
    // pid there is nothing to compare against. Treat this as the pane's first
    // report and let the daemon cache its agent_pid so a later child can be
    // told apart on platforms without foreground detection.
    if facts.cached_agent_pid.is_none() && facts.pane_session_id.is_none() {
        // A fresh pane with no identity evidence at all, but a session id or
        // pid, is still the pane's first hook. Explicit Claude agent_id child
        // reports were already handled above.
        return HookRoute::Pane;
    }

    let child_evidence = if facts.detection == ForegroundDetection::Available {
        // Rule 4: foreground detection is available. Whether the cache has a
        // pid yet or not, a different payload pid must be a descendant of the
        // pane's shell and carry a different or new session id.
        different_pid && input.agent_pid_descends_from_shell && has_new_session
    } else {
        // Rule 5 fallback (non-Linux/macOS or missing pid): compare payload
        // agent_pid with the cached pane pid. A different pid with a new
        // session id is a child when there was a cached pid to differ from,
        // or when the pid is a confirmed shell descendant and the pane already
        // knows its session id.
        has_new_session
            && different_pid
            && ((facts.cached_agent_pid.is_some())
                || (facts.pane_session_id.is_some() && input.agent_pid_descends_from_shell))
    };

    if child_evidence {
        return HookRoute::Child(HookChildRoute {
            pane: Some(facts.pane),
            parent: pane_parent,
            agent: agent_key,
            external_id: input.session_id.clone(),
            external_sub_id: None,
            title: None,
            cwd: child_cwd(),
        });
    }

    // Any conflicting identity that did not confirm a child is ambiguous and
    // must not touch the parent pane.
    match (input.agent_pid, facts.cached_agent_pid) {
        (Some(pid), Some(cached)) if pid != cached => {
            return HookRoute::Ignore(HookIgnoreReason::Ambiguous);
        }
        (Some(_), None) => {
            // New session id that was not confirmed as a descendant, or a
            // sessionless report once the pane already has a session id.
            if has_new_session || input.session_id.is_none() {
                return HookRoute::Ignore(HookIgnoreReason::Ambiguous);
            }
            return HookRoute::Pane;
        }
        (Some(_), Some(_)) => return HookRoute::Pane,
        (None, _) => {
            // Ordinary reports without an agent_pid or agent_id (legacy
            // emitters that do not pass CLAUDE_PID, or third-party hooks)
            // cannot be confirmed as children. Keep the existing pane event
            // path instead of guessing a child; sidechain-marked reports
            // without an agent_id were already dropped above.
            return HookRoute::Pane;
        }
    }
}

/// The tool call that a report asks the user about. Claude and Codex give the id
/// of a call with its start and its end and not with a `PermissionRequest`, so
/// it is known by what the reports of the call say about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskedCall {
    pub tool: Option<String>,
    pub summary: String,
    /// Its id, when this report is also the one that says that it begins.
    pub begins: Option<String>,
}

/// What a confirmed child hook report should apply to the virtual-session
/// registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookSessionPlan {
    /// `session-start` / `subagent-start`: resolve or (re)create the row.
    /// `kind_title` is only what kind of agent it is, so it names a row that
    /// has no name of its own and never replaces one.
    Start { kind_title: Option<String> },
    /// Normalized events, optionally creating the row if it is missing.
    Events {
        events: Vec<AgentSessionEventKind>,
        create_if_missing: bool,
        /// The call that a `Waiting` among them is about.
        asks: Option<AskedCall>,
    },
    /// End the row with this outcome, after what it handed back; never creates
    /// a row.
    End {
        outcome: SessionOutcome,
        reply: Option<String>,
    },
    /// Every call the agent had under way is over, and what it asked about one
    /// of them too. Not an event of its own: nothing of it is for the log.
    CallsOver,
    /// Known/unknown sentinel with no virtual-session effect.
    Ignore,
}

fn fallback_summary(payload: &HookPayload) -> Option<String> {
    payload
        .summary
        .clone()
        .or_else(|| payload.tool_summary.clone())
        .or_else(|| payload.message.clone())
        .or_else(|| payload.tool_name.clone())
        .filter(|text| !text.trim().is_empty())
}

/// What a report says that a tool call does.
fn call_summary(payload: &HookPayload) -> String {
    payload
        .tool_summary
        .clone()
        .or_else(|| payload.summary.clone())
        .unwrap_or_default()
}

/// Only of Claude and Codex, whose hooks do not report that a request is over.
/// Pi's do, and name no call when they ask.
fn asked_call(payload: &HookPayload) -> Option<AskedCall> {
    let prompt = payload.prompt.as_ref();
    matches!(payload.agent, Some(CLIAgent::Claude | CLIAgent::Codex)).then(|| AskedCall {
        tool: payload.tool_name.clone(),
        summary: call_summary(payload),
        begins: prompt
            .filter(|_| payload.event == HookEventName::QuestionAsked)
            .map(|prompt| prompt.id.clone()),
    })
}

/// What a request is, for the row that shows it and for the hook that waits for
/// the answer alike. What is asked says it, and not the event: Claude reports a
/// question as a request for permission as well.
pub fn waiting_kind(payload: &HookPayload, otherwise: WaitingKind) -> WaitingKind {
    match payload.prompt.as_ref().map(|prompt| &prompt.kind) {
        Some(AgentPromptKind::Question { .. }) => WaitingKind::Question,
        Some(AgentPromptKind::Permission { .. }) => WaitingKind::Permission,
        None => otherwise,
    }
}

fn waiting_event(payload: &HookPayload, default_kind: WaitingKind) -> AgentSessionEventKind {
    let mut summary = None;
    let mut fallback_tool = None;
    // The bridge's opaque decision id wins over the prompt id (which can be a
    // tool_use_id shared with other reports); old emitters keep the prompt id.
    let mut request_id = payload.request_id.clone();
    if let Some(prompt) = &payload.prompt {
        if request_id.is_none() {
            request_id = Some(prompt.id.clone());
        }
        match &prompt.kind {
            AgentPromptKind::Question { questions } => {
                summary = questions.first().map(|question| question.text.clone());
            }
            AgentPromptKind::Permission {
                tool,
                summary: prompt_summary,
                ..
            } => {
                if !prompt_summary.trim().is_empty() {
                    summary = Some(prompt_summary.clone());
                } else if !tool.trim().is_empty() {
                    fallback_tool = Some(tool.clone());
                }
            }
        }
    }
    let summary = summary
        .filter(|text| !text.trim().is_empty())
        .or_else(|| fallback_summary(payload))
        .or(fallback_tool)
        .map(|text| normalize_activity_summary(&text))
        .filter(|text| !text.is_empty());
    let request_id = request_id
        .map(|id| normalize_request_id(&id))
        .filter(|id| !id.is_empty());
    AgentSessionEventKind::Waiting {
        kind: waiting_kind(payload, default_kind),
        summary,
        request_id,
    }
}

/// Map a hook report to normalized virtual-session events. The payload fields
/// are already sanitized and clipped by [`parse_hook_payload`].
pub fn plan_hook_session(payload: &HookPayload) -> HookSessionPlan {
    match payload.event {
        HookEventName::SessionStart => HookSessionPlan::Start { kind_title: None },
        HookEventName::SubagentStart => {
            let kind_title = payload
                .agent_type
                .as_deref()
                .map(normalize_title)
                .filter(|title| !title.is_empty());
            HookSessionPlan::Start { kind_title }
        }
        HookEventName::PromptSubmit => HookSessionPlan::Events {
            events: vec![AgentSessionEventKind::Prompt {
                text: payload.prompt_text.clone().unwrap_or_default(),
            }],
            create_if_missing: true,
            asks: None,
        },
        HookEventName::ToolStart => HookSessionPlan::Events {
            events: vec![AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: payload.tool_name.clone(),
                summary: call_summary(payload),
                call: payload.call.clone(),
            }],
            create_if_missing: true,
            asks: None,
        },
        HookEventName::ToolEnd | HookEventName::ToolComplete => {
            let mut events = vec![AgentSessionEventKind::Activity {
                phase: ActivityPhase::End,
                tool: payload.tool_name.clone(),
                summary: call_summary(payload),
                call: payload.call.clone(),
            }];
            // A tool whose call is the agent handing its result back.
            if let Some(text) = payload.reply.clone() {
                events.push(AgentSessionEventKind::Reply { text });
            }
            HookSessionPlan::Events {
                events,
                create_if_missing: false,
                asks: None,
            }
        }
        HookEventName::ToolBatchEnd => HookSessionPlan::CallsOver,
        HookEventName::PermissionRequest => HookSessionPlan::Events {
            events: vec![waiting_event(payload, WaitingKind::Permission)],
            create_if_missing: true,
            asks: asked_call(payload),
        },
        HookEventName::QuestionAsked => HookSessionPlan::Events {
            events: vec![waiting_event(payload, WaitingKind::Question)],
            create_if_missing: true,
            asks: asked_call(payload),
        },
        HookEventName::Notification => HookSessionPlan::Events {
            events: vec![waiting_event(payload, WaitingKind::Other)],
            create_if_missing: false,
            asks: None,
        },
        HookEventName::Stop => {
            let mut events = Vec::new();
            let pi_family = matches!(
                payload.agent,
                Some(CLIAgent::Pi | CLIAgent::OhMyPi | CLIAgent::PrimeAgent)
            );
            if let Some(text) = payload.reply.clone() {
                events.push(AgentSessionEventKind::Reply { text });
            } else if pi_family
                && let Some(reply) = payload
                    .summary
                    .clone()
                    .or_else(|| payload.tool_summary.clone())
                    .filter(|text| !text.trim().is_empty())
            {
                // From a bridge that reports the start of it only.
                events.push(AgentSessionEventKind::Reply {
                    text: normalize_activity_summary(&reply),
                });
            }
            events.push(AgentSessionEventKind::TurnDone);
            HookSessionPlan::Events {
                events,
                create_if_missing: false,
                asks: None,
            }
        }
        HookEventName::SessionEnd | HookEventName::SubagentStop => HookSessionPlan::End {
            outcome: SessionOutcome::Unknown,
            reply: payload.reply.clone(),
        },
        HookEventName::UiPromptEnd => {
            // Bridge contract: the Pi bridge implements `ui_prompt_end` by
            // re-emitting the interrupted turn event (prompt-submit, tool
            // start/complete, stop, ...), so waiting clears through that
            // normalized event. A raw `ui_prompt_end` sentinel has no
            // normalized "restore previous turn status" event; acknowledge
            // and ignore it rather than forcing a wrong state.
            HookSessionPlan::Ignore
        }
        HookEventName::Unknown => HookSessionPlan::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::{
        MAX_AGENT_SESSION_SUMMARY_BYTES, normalize_external_id, normalize_external_sub_id,
    };

    fn facts(agent: CLIAgent, session: &str, pid: u32) -> PaneHookFacts {
        PaneHookFacts {
            pane: 7,
            pane_agent: Some(agent),
            pane_session_id: Some(session.to_string()),
            cached_agent_pid: Some(pid),
            pane_cwd: Some("/work/project".into()),
            detection: ForegroundDetection::Available,
        }
    }

    fn input(agent: &str, event: HookEventName, session: &str) -> HookOwnershipInput {
        HookOwnershipInput {
            agent_key: agent.into(),
            event,
            session_id: Some(session.into()),
            agent_pid: None,
            agent_id: None,
            agent_type: None,
            is_sidechain: false,
            cwd: None,
            agent_pid_descends_from_shell: false,
            agent_in_front: false,
            matched_virtual_session: None,
            known_parent: None,
        }
    }

    fn child(route: HookRoute) -> HookChildRoute {
        match route {
            HookRoute::Child(child) => child,
            other => panic!("expected child, got {other:?}"),
        }
    }

    #[test]
    fn payload_parser_accepts_both_prompt_shapes_and_both_aliases() {
        let body = serde_json::json!({
            "event": "permission-request",
            "agent": "claude-code",
            "session_id": " s-1 ",
            "agent_pid": "4242",
            "agent_id": "agent-1",
            "agent_type": "Explore",
            "isSidechain": true,
            "tool_name": "Bash",
            "tool_summary": "cargo test",
            "prompt": {
                "id": "req-1",
                "kind": "permission",
                "tool": "Bash",
                "summary": ""
            }
        });
        let payload = parse_hook_payload(body.to_string().as_bytes()).unwrap();
        assert_eq!(payload.agent, Some(CLIAgent::Claude));
        assert_eq!(payload.agent_key, "claude");
        assert_eq!(payload.event, HookEventName::PermissionRequest);
        assert_eq!(payload.session_id.as_deref(), Some("s-1"));
        assert_eq!(payload.agent_pid, Some(4242));
        assert_eq!(payload.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(payload.agent_type.as_deref(), Some("Explore"));
        assert!(payload.is_sidechain);
        assert_eq!(payload.tool_summary.as_deref(), Some("cargo test"));
        assert_eq!(payload.summary.as_deref(), Some("cargo test"));
        assert!(matches!(
            payload.prompt.as_ref().map(|prompt| &prompt.kind),
            Some(AgentPromptKind::Permission { summary, .. }) if summary.is_empty()
        ));

        let string_prompt = parse_hook_payload(
            br#"{"event":"before_agent_start","agent":"pi","prompt":"do the thing","agent_pid":9}"#,
        )
        .unwrap();
        assert_eq!(string_prompt.event, HookEventName::PromptSubmit);
        assert_eq!(string_prompt.prompt_text.as_deref(), Some("do the thing"));
        assert!(string_prompt.prompt.is_none());

        // Canonical and alias fields both parse; caps hold. An identity field
        // at the cap is accepted as-is.
        let long = parse_hook_payload(
            serde_json::json!({
                "event": "tool-start",
                "agent": "pi",
                "mode": "m".repeat(200),
                "agent_id": "i".repeat(HOOK_AGENT_ID_MAX_BYTES),
                "agent_type": "t".repeat(700),
                "summary": "s".repeat(700),
                "is_sidechain": true,
                "isSidechain": false,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert!(long.mode.unwrap().len() <= HOOK_MODE_MAX_BYTES);
        assert_eq!(
            long.agent_id.as_deref().map(str::len),
            Some(HOOK_AGENT_ID_MAX_BYTES)
        );
        assert!(long.agent_type.unwrap().len() <= HOOK_AGENT_TYPE_MAX_BYTES);
        assert!(long.summary.unwrap().len() <= MAX_AGENT_SESSION_SUMMARY_BYTES);
        assert!(long.tool_summary.is_some());
        assert!(long.is_sidechain, "canonical snake_case wins");
    }

    #[test]
    fn what_a_report_adds_about_a_call_or_a_launch_is_read_leniently() {
        let read = |fields: serde_json::Value| {
            let mut body = serde_json::json!({
                "event": "tool-complete",
                "agent": "claude",
                "session_id": "main",
                "agent_id": "a1",
                "tool_name": "Bash",
                "tool_summary": "make",
            });
            for (key, value) in fields.as_object().unwrap() {
                body[key] = value.clone();
            }
            parse_hook_payload(body.to_string().as_bytes()).expect("the report stays")
        };
        let report = read(serde_json::json!({
            "call": { "id": "t1", "failed": true, "error": "no\u{1b}[31m rule", "new": 1 },
            "reply": "line one\nline two",
        }));
        let call = report.call.clone().unwrap();
        assert_eq!(call.error.as_deref(), Some("no rule"));
        assert_eq!(
            plan_hook_session(&report),
            HookSessionPlan::Events {
                events: vec![
                    AgentSessionEventKind::Activity {
                        phase: ActivityPhase::End,
                        tool: Some("Bash".into()),
                        summary: "make".into(),
                        call: Some(call),
                    },
                    AgentSessionEventKind::Reply {
                        text: "line one\nline two".into()
                    },
                ],
                create_if_missing: false,
                asks: None,
            }
        );
        // A field of another shape is left out and takes nothing with it.
        let odd = read(serde_json::json!({
            "call": "t1",
            "reply": { "text": "x" },
            "launched": { "name": "no id" },
        }));
        assert_eq!((odd.call, odd.reply, odd.launched), (None, None, None));

        let launch = read(serde_json::json!({
            "launched": { "agent_id": "a2", "task": "Look into it\nand report" },
        }))
        .launched
        .unwrap();
        assert_eq!(launch.task.as_deref(), Some("Look into it\nand report"));
        assert_eq!(
            launch.name, None,
            "the task stays in memory, a name does not"
        );
        assert!(!launch.running, "only a launch that says so is running");
        assert!(!launch.finished, "and only one that says so is over");
    }

    #[test]
    fn a_request_says_what_the_call_does_and_a_question_that_it_begins() {
        let asks = |agent: &str, event: &str| {
            let body = serde_json::json!({
                "agent": agent, "event": event, "session_id": "s", "agent_id": "a1",
                "tool_name": "Bash", "summary": "make", "call": { "id": "t1" },
                "prompt": { "id": "p1", "kind": "permission", "tool": "Bash", "summary": "make it" },
            });
            match plan_hook_session(&parse_hook_payload(body.to_string().as_bytes()).unwrap()) {
                HookSessionPlan::Events { asks, .. } => asks,
                plan => panic!("{plan:?}"),
            }
        };
        let asked = |begins: Option<&str>| {
            Some(AskedCall {
                tool: Some("Bash".into()),
                summary: "make".into(),
                begins: begins.map(str::to_string),
            })
        };
        for agent in ["claude", "codex"] {
            assert_eq!(asks(agent, "permission-request"), asked(None));
            assert_eq!(asks(agent, "question-asked"), asked(Some("p1")));
            for event in ["tool-start", "tool-complete", "notification", "stop"] {
                assert_eq!(asks(agent, event), None, "{event}");
            }
        }
        assert_eq!(asks("pi", "permission-request"), None);
    }

    #[test]
    fn a_session_speaks_for_its_background_work_at_the_end_of_a_turn_and_its_own() {
        let read = |event: &str, fields: serde_json::Value| {
            let mut body = serde_json::json!({
                "event": event, "agent": "claude", "session_id": "main",
            });
            for (key, value) in fields.as_object().unwrap() {
                body[key] = value.clone();
            }
            parse_hook_payload(body.to_string().as_bytes()).expect("the report stays")
        };
        let says = |event: &str, fields: serde_json::Value| {
            read(event, fields)
                .session_background()
                .map(|(ids, at)| (ids.to_vec(), at))
        };
        let list = |ids: serde_json::Value| serde_json::json!({ "background": { "ids": ids, "at_ms": 7 } });
        assert_eq!(
            says("stop", list(serde_json::json!(["a1", " a2 "]))),
            Some((vec!["a1".to_string(), "a2".to_string()], 7))
        );
        assert_eq!(says("stop", list(serde_json::json!([]))), Some((vec![], 7)));
        assert_eq!(
            says("session-end", serde_json::json!({})),
            Some((vec![], u64::MAX))
        );

        // An older hook does not say, and a list that cannot be read whole is
        // no list: who is missing from it would be taken to be over.
        for fields in [
            serde_json::json!({}),
            serde_json::json!({ "background": null }),
            serde_json::json!({ "background": [] }),
            serde_json::json!({ "background": { "ids": [] } }),
            list(serde_json::json!("a1")),
            list(serde_json::json!(["a1", 2])),
            list(serde_json::json!(["a1", ""])),
            list(serde_json::json!([
                "a1",
                "x".repeat(HOOK_AGENT_ID_MAX_BYTES + 1)
            ])),
        ] {
            assert_eq!(says("stop", fields.clone()), None, "{fields}");
        }
        // Nor does anybody else speak for the session.
        let none = serde_json::json!({ "ids": [], "at_ms": 7 });
        for (event, fields) in [
            ("tool-complete", serde_json::json!({ "background": none })),
            (
                "stop",
                serde_json::json!({ "background": none, "agent_id": "a1" }),
            ),
            (
                "stop",
                serde_json::json!({ "background": none, "is_sidechain": true }),
            ),
            (
                "stop",
                serde_json::json!({ "background": none, "agent": "codex" }),
            ),
            ("session-end", serde_json::json!({ "agent": "pi" })),
        ] {
            assert_eq!(says(event, fields.clone()), None, "{event} {fields}");
        }
    }

    #[test]
    fn only_the_tool_that_launched_a_claude_subagent_says_that_it_is_over() {
        for (agent, event, running, finished) in [
            ("claude", "tool-complete", false, true),
            ("claude", "tool-complete", true, false),
            ("claude", "tool-start", false, false),
            ("claude", "stop", false, false),
            ("codex", "tool-complete", false, false),
        ] {
            let body = serde_json::json!({
                "event": event, "agent": agent, "session_id": "main",
                "launched": { "agent_id": "a1", "running": running, "finished": true },
            });
            let launched = parse_hook_payload(body.to_string().as_bytes())
                .unwrap()
                .launched
                .expect("the rest of it stays");
            assert_eq!(
                (launched.running, launched.finished),
                (running, finished),
                "{body}"
            );
        }
    }

    #[test]
    fn overlong_agent_id_is_rejected_not_clipped() {
        let overlong = serde_json::json!({
            "event": "subagent-start",
            "agent": "claude",
            "session_id": "main",
            "agent_id": "i".repeat(HOOK_AGENT_ID_MAX_BYTES + 1),
            "is_sidechain": true,
        })
        .to_string();
        assert_eq!(
            parse_hook_payload_checked(overlong.as_bytes()),
            Err(HookParseError::InvalidIdentity)
        );
        assert!(
            parse_hook_payload(overlong.as_bytes()).is_none(),
            "overlong agent_id must not be clipped into a colliding identity"
        );
    }

    #[test]
    fn pane_events_match_by_pid_or_session_and_never_become_children() {
        let facts = facts(CLIAgent::Claude, "main", 100);
        let mut own = input("claude", HookEventName::PromptSubmit, "main");
        own.agent_pid = Some(100);
        assert_eq!(route_hook(&facts, &own), HookRoute::Pane);

        let mut pid_match = input("claude", HookEventName::ToolComplete, "new-session");
        pid_match.agent_pid = Some(100);
        assert_eq!(route_hook(&facts, &pid_match), HookRoute::Pane);

        let mut session_match = input("claude", HookEventName::Notification, "main");
        session_match.agent_pid = Some(999);
        assert_eq!(route_hook(&facts, &session_match), HookRoute::Pane);
    }

    #[test]
    fn claude_subagent_routes_as_child_and_nests_under_main_virtual_session() {
        let facts = facts(CLIAgent::Claude, "main", 100);
        let parent_id = AgentSessionId::new();
        let mut sub = input("claude", HookEventName::SubagentStart, "main");
        sub.agent_id = Some("agent-1".into());
        sub.agent_type = Some("Explore".into());
        sub.is_sidechain = true;
        let route = child(route_hook(&facts, &sub));
        assert_eq!(route.parent, ParentRef::Pane { pane: 7 });
        assert_eq!(route.agent, "claude");
        assert_eq!(route.external_id.as_deref(), Some("main"));
        assert_eq!(route.external_sub_id.as_deref(), Some("agent-1"));
        assert_eq!(route.title.as_deref(), Some("Explore"));
        assert_eq!(route.cwd.as_deref(), Some("/work/project"));

        sub.matched_virtual_session = Some(parent_id);
        let nested = child(route_hook(&facts, &sub));
        assert_eq!(nested.parent, ParentRef::Session { id: parent_id });

        // A sidechain marker without an agent_id must not touch the pane.
        let mut no_id = input("claude", HookEventName::PromptSubmit, "main");
        no_id.is_sidechain = true;
        assert_eq!(
            route_hook(&facts, &no_id),
            HookRoute::Ignore(HookIgnoreReason::SidechainWithoutId)
        );
    }

    #[test]
    fn a_codex_subagent_belongs_to_the_pane_that_runs_its_session() {
        let facts = facts(CLIAgent::Codex, "main", 100);
        let mut sub = input("codex", HookEventName::SubagentStart, "main");
        sub.agent_id = Some("thread-1".into());
        let route = child(route_hook(&facts, &sub));
        assert_eq!(route.parent, ParentRef::Pane { pane: 7 });
        assert_eq!(route.agent, "codex");
        assert_eq!(route.external_id.as_deref(), Some("main"));
        assert_eq!(route.external_sub_id.as_deref(), Some("thread-1"));

        let parent_id = AgentSessionId::new();
        sub.matched_virtual_session = Some(parent_id);
        assert_eq!(
            child(route_hook(&facts, &sub)).parent,
            ParentRef::Session { id: parent_id }
        );

        // Codex's shared server serves other windows and other programs too:
        // a subagent of a session this pane is not known to run is not its own.
        let mut foreign = input("codex", HookEventName::SubagentStart, "other");
        foreign.agent_id = Some("thread-2".into());
        foreign.agent_pid = Some(200);
        foreign.agent_pid_descends_from_shell = true;
        let ambiguous = HookRoute::Ignore(HookIgnoreReason::Ambiguous);
        assert_eq!(route_hook(&facts, &foreign), ambiguous);
        let mut unknown = foreign.clone();
        unknown.session_id = None;
        assert_eq!(route_hook(&facts, &unknown), ambiguous);
        let fresh = PaneHookFacts {
            pane_session_id: None,
            ..facts.clone()
        };
        assert_eq!(route_hook(&fresh, &foreign), ambiguous);
        assert_eq!(route_hook(&fresh, &unknown), ambiguous);

        // One with a row keeps it, whatever session the pane runs now.
        let elsewhere = ParentRef::Pane { pane: 8 };
        foreign.event = HookEventName::SubagentStop;
        assert_eq!(route_hook(&facts, &foreign), ambiguous);
        foreign.known_parent = Some(elsewhere.clone());
        assert_eq!(child(route_hook(&facts, &foreign)).parent, elsewhere);

        // Hooks from before subagents had rows report the calls only. A row
        // made from those would never end.
        let mut call = input("codex", HookEventName::ToolStart, "main");
        call.agent_id = Some("thread-3".into());
        assert_eq!(route_hook(&facts, &call), ambiguous);

        // What the pane's own Codex reports stays the pane's.
        let own = input("codex", HookEventName::ToolComplete, "main");
        assert_eq!(route_hook(&facts, &own), HookRoute::Pane);
    }

    #[test]
    fn pi_child_process_pid_and_new_session_route_to_a_pane_child() {
        let facts = facts(CLIAgent::Pi, "main", 100);
        let mut child_event = input("pi", HookEventName::PromptSubmit, "pi-child");
        child_event.agent_pid = Some(200);
        child_event.agent_pid_descends_from_shell = true;
        let route = child(route_hook(&facts, &child_event));
        assert_eq!(route.parent, ParentRef::Pane { pane: 7 });
        assert_eq!(route.agent, "pi");
        assert_eq!(route.external_id.as_deref(), Some("pi-child"));
        assert_eq!(route.external_sub_id, None);
        assert_eq!(route.cwd.as_deref(), Some("/work/project"));

        // Different pid but same session belongs to the pane.
        child_event.session_id = Some("main".into());
        assert_eq!(route_hook(&facts, &child_event), HookRoute::Pane);

        // Different pid with a new session but no shell-descendant proof is
        // ambiguous while foreground detection is available.
        let mut stranger = input("pi", HookEventName::PromptSubmit, "other");
        stranger.agent_pid = Some(200);
        assert_eq!(
            route_hook(&facts, &stranger),
            HookRoute::Ignore(HookIgnoreReason::Ambiguous)
        );
    }

    #[test]
    fn the_agent_in_front_is_the_panes_own_behind_whatever_started_it() {
        let facts = facts(CLIAgent::Claude, "main", 100);
        let mut own = input("claude", HookEventName::SessionStart, "cleared");
        own.agent_pid = Some(200);
        own.agent_pid_descends_from_shell = true;
        assert!(matches!(route_hook(&facts, &own), HookRoute::Child(_)));
        own.agent_in_front = true;
        assert_eq!(route_hook(&facts, &own), HookRoute::Pane);

        // Its subagents report from the same process.
        own.agent_id = Some("a1".into());
        assert!(matches!(route_hook(&facts, &own), HookRoute::Child(_)));
        own.agent_id = None;
        own.is_sidechain = true;
        assert!(matches!(route_hook(&facts, &own), HookRoute::Ignore(_)));
    }

    #[test]
    fn fallback_platform_uses_payload_agent_pid_and_agent_id_without_cfg() {
        // Simulates a platform with no foreground detection, on Linux CI.
        let mut facts = facts(CLIAgent::Claude, "main", 100);
        facts.detection = ForegroundDetection::Unavailable;

        let mut different = input("claude", HookEventName::PromptSubmit, "child-session");
        different.agent_pid = Some(200);
        // Unknown platforms cannot prove descent; a different pid from the
        // cached pane pid plus a new session id is still a clear child.
        let route = child(route_hook(&facts, &different));
        assert_eq!(route.parent, ParentRef::Pane { pane: 7 });
        assert_eq!(route.external_id.as_deref(), Some("child-session"));

        // An ordinary report with no pid and no agent_id cannot be confirmed
        // as a child; it keeps the existing pane path (no virtual row).
        let no_pid = input("claude", HookEventName::PromptSubmit, "child-session");
        assert_eq!(route_hook(&facts, &no_pid), HookRoute::Pane);
        let mut no_pid_no_session = input("claude", HookEventName::PromptSubmit, "unused");
        no_pid_no_session.session_id = None;
        assert_eq!(route_hook(&facts, &no_pid_no_session), HookRoute::Pane);
        let mut sidechain = input("claude", HookEventName::PromptSubmit, "child-session");
        sidechain.is_sidechain = true;
        assert_eq!(
            route_hook(&facts, &sidechain),
            HookRoute::Ignore(HookIgnoreReason::SidechainWithoutId)
        );

        // Matching the cached pane pid or session stays on the pane.
        different.agent_pid = Some(100);
        assert_eq!(route_hook(&facts, &different), HookRoute::Pane);
        let mut same_session = input("claude", HookEventName::ToolComplete, "main");
        same_session.agent_pid = Some(200);
        assert_eq!(route_hook(&facts, &same_session), HookRoute::Pane);

        // Fresh pane bootstraps from the first payload and matches session
        // ids when no foreground pid cache exists yet.
        let fresh = PaneHookFacts {
            pane: 7,
            pane_agent: None,
            pane_session_id: None,
            cached_agent_pid: None,
            pane_cwd: Some("/work".into()),
            detection: ForegroundDetection::Unavailable,
        };
        let first = input("claude", HookEventName::PromptSubmit, "main");
        assert_eq!(route_hook(&fresh, &first), HookRoute::Pane);
        let known_session = PaneHookFacts {
            pane_session_id: Some("main".into()),
            cached_agent_pid: None,
            ..fresh.clone()
        };
        assert_eq!(route_hook(&known_session, &first), HookRoute::Pane);
        let mut confirmed = input("pi", HookEventName::PromptSubmit, "pi-child");
        confirmed.agent_pid = Some(300);
        confirmed.agent_pid_descends_from_shell = true;
        assert!(matches!(
            route_hook(&known_session, &confirmed),
            HookRoute::Child(_)
        ));
        confirmed.agent_pid_descends_from_shell = false;
        assert_eq!(
            route_hook(&known_session, &confirmed),
            HookRoute::Ignore(HookIgnoreReason::Ambiguous)
        );
    }

    #[test]
    fn ambiguous_foreign_codex_and_prime_reports_never_create_children() {
        let claude = facts(CLIAgent::Claude, "main", 100);
        let missing_evidence = input("claude", HookEventName::Notification, "main");
        assert_eq!(route_hook(&claude, &missing_evidence), HookRoute::Pane);
        let mut wrong_session = input("claude", HookEventName::Notification, "other");
        wrong_session.session_id = Some("other".into());
        assert_eq!(
            route_hook(&claude, &wrong_session),
            HookRoute::Pane,
            "no pid and no agent_id stays on the existing pane path"
        );
        let mut no_evidence = input("claude", HookEventName::Notification, "main");
        no_evidence.session_id = None;
        assert_eq!(route_hook(&claude, &no_evidence), HookRoute::Pane);

        // A confirmed descendant process with a new session id is a child
        // even when it names another supported agent (a Claude pane can spawn
        // a Pi child process).
        let mut foreign_child = input("pi", HookEventName::PromptSubmit, "other");
        foreign_child.agent_pid = Some(200);
        foreign_child.agent_pid_descends_from_shell = true;
        assert!(matches!(
            route_hook(&claude, &foreign_child),
            HookRoute::Child(_)
        ));
        let mut foreign_no_evidence = input("pi", HookEventName::Notification, "main");
        foreign_no_evidence.session_id = None;
        assert_eq!(
            route_hook(&claude, &foreign_no_evidence),
            HookRoute::Pane,
            "without pid or agent_id an ordinary report is not guessed into a child"
        );

        let mut codex_child = input("codex", HookEventName::PromptSubmit, "thread-2");
        codex_child.agent_pid = Some(200);
        codex_child.agent_pid_descends_from_shell = true;
        assert_eq!(route_hook(&claude, &codex_child), HookRoute::Pane);

        let mut prime = facts(CLIAgent::PrimeAgent, "prime-main", 400);
        prime.detection = ForegroundDetection::Unavailable;
        let mut detached = input("prime-agent", HookEventName::PromptSubmit, "prime-other");
        detached.agent_pid = Some(std::process::id() as u32);
        assert_eq!(route_hook(&prime, &detached), HookRoute::Pane);
    }

    #[test]
    fn hook_session_plan_maps_summaries_waiting_reply_and_turn_end() {
        let pi = parse_hook_payload(
            serde_json::json!({
                "event": "stop",
                "agent": "pi",
                "summary": "finished the task",
                "session_id": "child"
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let HookSessionPlan::Events { events, .. } = plan_hook_session(&pi) else {
            panic!("stop must map to events");
        };
        assert_eq!(
            events,
            vec![
                AgentSessionEventKind::Reply {
                    text: "finished the task".into()
                },
                AgentSessionEventKind::TurnDone
            ]
        );

        let prompt = parse_hook_payload(
            serde_json::json!({
                "event": "permission-request",
                "agent": "pi",
                "summary": "run cargo test",
                "prompt": {
                    "id": "req-1",
                    "kind": "permission",
                    "tool": "Bash",
                    "summary": ""
                }
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let HookSessionPlan::Events { events, .. } = plan_hook_session(&prompt) else {
            panic!("permission must map to waiting");
        };
        assert!(matches!(
            &events[0],
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: Some(summary),
                request_id: Some(id),
            } if summary == "run cargo test" && id == "req-1"
        ));

        let ended = parse_hook_payload(
            br#"{"event":"session_shutdown","agent":"pi","session_id":"child"}"#,
        )
        .unwrap();
        assert_eq!(
            plan_hook_session(&ended),
            HookSessionPlan::End {
                outcome: SessionOutcome::Unknown,
                reply: None,
            }
        );

        let prompt_end =
            parse_hook_payload(br#"{"event":"ui_prompt_end","agent":"pi","session_id":"child"}"#)
                .unwrap();
        assert_eq!(prompt_end.event, HookEventName::UiPromptEnd);
        assert!(prompt_end.event.is_known());
        assert_eq!(plan_hook_session(&prompt_end), HookSessionPlan::Ignore);

        let unknown = parse_hook_payload(br#"{"event":"future-sentinel","agent":"pi"}"#).unwrap();
        assert_eq!(plan_hook_session(&unknown), HookSessionPlan::Ignore);
        assert!(unknown.event.is_known() == false);
    }

    #[test]
    fn identity_normalization_reuses_phase_one_helpers() {
        let route = HookChildRoute {
            pane: Some(1),
            parent: ParentRef::Pane { pane: 1 },
            agent: " Claude-Code ".into(),
            external_id: Some(" ext ".into()),
            external_sub_id: Some(" sub ".into()),
            title: None,
            cwd: None,
        };
        let identity = route.normalized_identity().unwrap();
        assert_eq!(identity.agent, "claude");
        assert_eq!(identity.external_id.as_deref(), Some("ext"));
        assert_eq!(identity.external_sub_id.as_deref(), Some("sub"));
        assert_eq!(
            normalize_external_id(identity.external_id.as_deref()).unwrap(),
            identity.external_id
        );
        assert_eq!(
            normalize_external_sub_id(identity.external_sub_id.as_deref()).unwrap(),
            identity.external_sub_id
        );
    }

    #[test]
    fn payload_parser_reads_decision_request_id_and_flag_tolerantly() {
        let payload = parse_hook_payload(
            br#"{"event":"permission-request","agent":"claude","request_id":"req_1-2","decision_via_hook":true,"prompt":{"id":"toolu_1","kind":"permission","tool":"Bash","summary":"ls"}}"#,
        )
        .unwrap();
        assert!(payload.decision_via_hook);
        assert_eq!(payload.request_id.as_deref(), Some("req_1-2"));
        let plan = plan_hook_session(&payload);
        match plan {
            HookSessionPlan::Events { events, .. } => {
                assert!(
                    events.iter().any(|event| matches!(
                        event,
                        AgentSessionEventKind::Waiting {
                            kind: WaitingKind::Permission,
                            request_id: Some(id),
                            ..
                        } if id == "req_1-2"
                    )),
                    "bridge request id wins over prompt id: {events:?}"
                );
                assert!(!events.iter().any(|event| matches!(
                    event,
                    AgentSessionEventKind::Waiting { request_id: Some(id), .. } if id == "toolu_1"
                )));
            }
            other => panic!("expected events, got {other:?}"),
        }

        // Unknown shapes keep old fail-closed defaults: false flag and no id.
        let old = parse_hook_payload(
            br#"{"event":"permission-request","agent":"claude","prompt":{"id":"toolu_2","kind":"permission","tool":"Bash","summary":"ls"}}"#,
        )
        .unwrap();
        assert!(!old.decision_via_hook);
        assert_eq!(old.request_id, None);
        let spaced = parse_hook_payload(
            br#"{"event":"permission-request","agent":"claude","request_id":"  req 3  ","decision_via_hook":"yes"}"#,
        )
        .unwrap();
        assert_eq!(spaced.request_id.as_deref(), Some("req 3"));
        assert!(!spaced.decision_via_hook);
    }
}
