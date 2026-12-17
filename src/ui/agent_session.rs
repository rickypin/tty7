//! Read-only main-area view for a virtual agent session.
//!
//! A virtual session is never a tab or a terminal. This module turns the
//! selected summary and its cached `AgentSessionLog` into a read-only detail
//! page: header facts, the normalized activity timeline, and the explicit
//! actions (go to parent, dismiss, continue or fork in a new pane). Nothing
//! here owns a PTY, accepts keystrokes, or moves keyboard focus.

use std::path::PathBuf;

use gpui::{AnyElement, App, Context, Window, div, prelude::*, px, rems};
use gpui_component::input::Input;
use gpui_component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use tty7_core::core::agent_session::{
    ActivityPhase, AgentSessionAction, AgentSessionActionBlocker, AgentSessionDecision,
    AgentSessionEventKind, AgentSessionId, AgentSessionLogEntry, AgentSessionSummary, ParentRef,
    SessionOutcome, SessionPhase, WaitingKind, agent_supports_hook_decisions, normalize_agent_key,
    normalize_agent_session_event, normalize_error_message, normalize_prompt, normalize_reply,
    normalize_title, plan_agent_session_action, sanitize_single_line, validate_decision_request_id,
};
use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};

use crate::core::session::WorkspaceStore;
use crate::ui::agent_session_data::{
    AgentSessionDecisionStatus, AgentSessionLogAvailability, AgentSessionLogStatus,
    CachedAgentSessionLog,
};
use crate::ui::app::Tty7App;
use crate::ui::home::compact_age;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// Maximum bytes the detail view will render for a header identity/summary
/// field even if a peer sent something unexpected. The daemon already clips
/// these; this is the UI-side privacy backstop.
const HEADER_TEXT_BYTES: usize = 512;
const HEADER_PATH_BYTES: usize = 4096;
const HEADER_EXTERNAL_ID_BYTES: usize = 256;

// ---------------------------------------------------------------------------
// Pure view model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionParentTarget {
    Root,
    Pane(u64),
    Session(AgentSessionId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionParentView {
    pub target: AgentSessionParentTarget,
    pub label: String,
    pub available: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionTimelineKind {
    Start,
    Prompt,
    ActivityStart,
    ActivityEnd,
    Waiting,
    Reply,
    TurnDone,
    Error,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionTimelineRow {
    pub seq: u64,
    pub at_ms: u64,
    pub kind: AgentSessionTimelineKind,
    pub heading: String,
    /// Tool name or waiting kind, when the event carries one.
    pub detail: Option<String>,
    /// Sanitized, clipped event text (or the outcome label for `End`).
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionTimelineNotice {
    Loading,
    Unsupported,
    Offline,
    Failed(String),
    Empty,
    OlderDropped,
}

impl AgentSessionTimelineNotice {
    pub(crate) fn message(&self) -> String {
        match self {
            AgentSessionTimelineNotice::Loading => t(L10nKey::AgentSessionLogLoading).to_string(),
            AgentSessionTimelineNotice::Unsupported => {
                t(L10nKey::AgentSessionLogUnsupported).to_string()
            }
            AgentSessionTimelineNotice::Offline => t(L10nKey::AgentSessionLogOffline).to_string(),
            AgentSessionTimelineNotice::Failed(error) => {
                t_fmt(L10nKey::AgentSessionLogError, &[("error", error)])
            }
            AgentSessionTimelineNotice::Empty => t(L10nKey::AgentSessionLogEmpty).to_string(),
            AgentSessionTimelineNotice::OlderDropped => {
                t(L10nKey::AgentSessionLogOlderDropped).to_string()
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentSessionTimelineView {
    pub rows: Vec<AgentSessionTimelineRow>,
    pub notices: Vec<AgentSessionTimelineNotice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionResumeBlocker {
    StillRunning,
    NotResumable,
    NoExternalId,
    RemoteWorkspace,
    RemoteOffline,
    UnsupportedAgent,
    UnsupportedFork,
    InvalidSessionId,
}

impl AgentSessionResumeBlocker {
    pub(crate) fn message(self) -> String {
        let key = match self {
            Self::StillRunning => L10nKey::AgentSessionResumeStillRunning,
            Self::NotResumable => L10nKey::AgentSessionResumeNotResumable,
            Self::NoExternalId => L10nKey::AgentSessionResumeNoExternalId,
            Self::RemoteWorkspace => L10nKey::AgentSessionResumeRemote,
            Self::RemoteOffline => L10nKey::AgentSessionResumeOffline,
            Self::UnsupportedAgent => L10nKey::AgentSessionResumeUnsupportedAgent,
            Self::UnsupportedFork => L10nKey::AgentSessionResumeUnsupportedFork,
            Self::InvalidSessionId => L10nKey::AgentSessionResumeInvalidId,
        };
        t(key).to_string()
    }
}

fn map_action_blocker(blocker: AgentSessionActionBlocker) -> AgentSessionResumeBlocker {
    match blocker {
        AgentSessionActionBlocker::StillRunning => AgentSessionResumeBlocker::StillRunning,
        AgentSessionActionBlocker::NotResumable => AgentSessionResumeBlocker::NotResumable,
        AgentSessionActionBlocker::NoExternalId => AgentSessionResumeBlocker::NoExternalId,
        AgentSessionActionBlocker::RemoteWorkspace => AgentSessionResumeBlocker::RemoteWorkspace,
        AgentSessionActionBlocker::RemoteOffline => AgentSessionResumeBlocker::RemoteOffline,
        AgentSessionActionBlocker::UnsupportedAgent => AgentSessionResumeBlocker::UnsupportedAgent,
        AgentSessionActionBlocker::UnsupportedFork => AgentSessionResumeBlocker::UnsupportedFork,
        AgentSessionActionBlocker::InvalidSessionId => AgentSessionResumeBlocker::InvalidSessionId,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionResumePlan {
    pub agent: CLIAgent,
    pub command: String,
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionResumeView {
    pub enabled: bool,
    pub blocker: Option<AgentSessionResumeBlocker>,
    pub reason: Option<String>,
    pub command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionDismissView {
    pub enabled: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionDecisionBlocker {
    UnsupportedCapability,
    UnsupportedServer,
    Offline,
    UnsupportedKind,
    MissingRequestId,
    NotWaiting,
}

impl AgentSessionDecisionBlocker {
    pub(crate) fn message(self) -> String {
        let key = match self {
            Self::UnsupportedCapability => L10nKey::AgentSessionDecisionUnsupportedCapability,
            Self::UnsupportedServer => L10nKey::AgentSessionDecisionUnsupportedServer,
            Self::Offline => L10nKey::AgentSessionDecisionOffline,
            Self::UnsupportedKind => L10nKey::AgentSessionDecisionUnsupportedKind,
            Self::MissingRequestId => L10nKey::AgentSessionDecisionMissingRequestId,
            Self::NotWaiting => L10nKey::AgentSessionDecisionNotWaiting,
        };
        t(key).to_string()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentSessionDecisionView {
    /// Render the waiting/decision block at all (only while actively Waiting).
    pub visible: bool,
    /// Capability and host checks passed, so Allow/Deny controls can appear.
    pub available: bool,
    pub blocker: Option<AgentSessionDecisionBlocker>,
    pub reason: Option<String>,
    pub request_id: Option<String>,
    pub kind: Option<WaitingKind>,
    pub summary: Option<String>,
    pub status: Option<AgentSessionDecisionStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionDetailModel {
    pub id: AgentSessionId,
    pub agent: String,
    pub agent_key: String,
    pub title: String,
    pub phase: String,
    pub status: String,
    pub outcome: Option<String>,
    pub duration: String,
    pub waiting: Option<String>,
    pub current: Option<String>,
    pub parent: AgentSessionParentView,
    pub cwd: Option<String>,
    pub project_root: Option<String>,
    pub external_id: Option<String>,
    pub external_sub_id: Option<String>,
    pub resumable: bool,
    pub capabilities: String,
    pub timeline: AgentSessionTimelineView,
    pub dismiss: AgentSessionDismissView,
    pub resume: AgentSessionResumeView,
    pub fork: AgentSessionResumeView,
    pub decision: AgentSessionDecisionView,
}

pub(crate) fn phase_label(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Starting => t(L10nKey::AgentSessionPhaseStarting),
        SessionPhase::Running => t(L10nKey::AgentSessionPhaseRunning),
        SessionPhase::Ended => t(L10nKey::AgentSessionPhaseEnded),
        SessionPhase::Lost => t(L10nKey::AgentSessionPhaseLost),
    }
}

pub(crate) fn status_label(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => t(L10nKey::AgentSessionStatusIdle),
        AgentStatus::Working => t(L10nKey::AgentStatusWorking),
        AgentStatus::Waiting => t(L10nKey::AgentStatusWaiting),
        AgentStatus::Done => t(L10nKey::AgentStatusDone),
    }
}

pub(crate) fn outcome_label(outcome: SessionOutcome) -> &'static str {
    match outcome {
        SessionOutcome::Succeeded => t(L10nKey::AgentSessionOutcomeSucceeded),
        SessionOutcome::Failed => t(L10nKey::AgentSessionOutcomeFailed),
        SessionOutcome::Cancelled => t(L10nKey::AgentSessionOutcomeCancelled),
        SessionOutcome::Unknown => t(L10nKey::AgentSessionOutcomeUnknown),
    }
}

pub(crate) fn waiting_kind_label(kind: WaitingKind) -> &'static str {
    match kind {
        WaitingKind::Permission => t(L10nKey::AgentSessionWaitingKindPermission),
        WaitingKind::Question => t(L10nKey::AgentSessionWaitingKindQuestion),
        WaitingKind::Input => t(L10nKey::AgentSessionWaitingKindInput),
        WaitingKind::Other => t(L10nKey::AgentSessionWaitingKindOther),
    }
}

pub(crate) fn agent_display_name(agent_key: &str) -> String {
    let normalized = normalize_agent_key(agent_key);
    match CLIAgent::from_slug(&normalized) {
        Some(agent) => agent.display_name().to_string(),
        None => {
            if normalized.is_empty() {
                "agent".to_string()
            } else {
                normalized
            }
        }
    }
}

pub(crate) fn parent_view(
    summary: &AgentSessionSummary,
    parent_available: bool,
) -> AgentSessionParentView {
    match &summary.parent {
        None => AgentSessionParentView {
            target: AgentSessionParentTarget::Root,
            label: t(L10nKey::AgentSessionRootSession).to_string(),
            available: false,
            reason: None,
        },
        Some(ParentRef::Pane { pane }) => AgentSessionParentView {
            target: AgentSessionParentTarget::Pane(*pane),
            label: t_fmt(
                L10nKey::AgentSessionParentPane,
                &[("pane", &pane.to_string())],
            ),
            available: parent_available,
            reason: (!parent_available).then(|| t(L10nKey::AgentSessionParentClosed).to_string()),
        },
        Some(ParentRef::Session { id }) => AgentSessionParentView {
            target: AgentSessionParentTarget::Session(*id),
            label: t_fmt(
                L10nKey::AgentSessionParentSession,
                &[("id", &id.to_string())],
            ),
            available: parent_available,
            reason: (!parent_available).then(|| t(L10nKey::AgentSessionParentClosed).to_string()),
        },
    }
}

pub(crate) fn duration_label(summary: &AgentSessionSummary, now_ms: u64) -> String {
    let start = summary.started_at.unwrap_or(summary.created_at);
    let end = summary
        .ended_at
        .or(summary.lost_at)
        .unwrap_or(now_ms.max(start));
    compact_age(end.saturating_sub(start) / 1000)
}

pub(crate) fn waiting_line(summary: &AgentSessionSummary, now_ms: u64) -> Option<String> {
    let waiting = summary.waiting.as_ref()?;
    let kind = waiting_kind_label(waiting.kind);
    let summary_text = waiting
        .summary
        .as_deref()
        .map(|s| sanitize_single_line(s, HEADER_TEXT_BYTES))
        .filter(|s| !s.is_empty());
    let waited = compact_age(now_ms.saturating_sub(waiting.since_ms) / 1000);
    Some(match summary_text {
        Some(text) => format!(
            "{}: {kind} · {text} · {waited}",
            t(L10nKey::AgentSessionWaiting)
        ),
        None => format!("{}: {kind} · {waited}", t(L10nKey::AgentSessionWaiting)),
    })
}

pub(crate) fn capabilities_label(summary: &AgentSessionSummary) -> String {
    if !summary.capabilities.decision_via_hook && !summary.capabilities.input_channel {
        return t(L10nKey::AgentSessionCapabilitiesNone).to_string();
    }
    let yes_no = |on: bool| {
        if on {
            t(L10nKey::AgentSessionResumableYes)
        } else {
            t(L10nKey::AgentSessionResumableNo)
        }
    };
    format!(
        "{}: {} · {}: {}",
        t(L10nKey::AgentSessionCapabilityDecision),
        yes_no(summary.capabilities.decision_via_hook),
        t(L10nKey::AgentSessionCapabilityInput),
        yes_no(summary.capabilities.input_channel),
    )
}

pub(crate) fn dismiss_blocker(
    summary: &AgentSessionSummary,
    availability: AgentSessionLogAvailability,
    stale: bool,
) -> Option<String> {
    if !matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost) {
        return Some(t(L10nKey::AgentSessionDismissActive).to_string());
    }
    if stale || availability == AgentSessionLogAvailability::Offline {
        return Some(t(L10nKey::AgentSessionDismissOffline).to_string());
    }
    if availability != AgentSessionLogAvailability::Supported {
        return Some(t(L10nKey::AgentSessionDismissUnsupported).to_string());
    }
    None
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn resume_plan(
    summary: &AgentSessionSummary,
    remote_workspace: bool,
    offline: bool,
) -> Result<AgentSessionResumePlan, AgentSessionResumeBlocker> {
    resume_plan_for_launch(summary, remote_workspace, offline, None)
}

/// Like [`resume_plan`], but also honours the configured launch arguments for
/// the agent. A launch line carrying `--no-session` (or another flag that opts
/// out of session persistence) cannot be resumed.
fn action_plan_for_launch(
    summary: &AgentSessionSummary,
    action: AgentSessionAction,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> Result<AgentSessionResumePlan, AgentSessionResumeBlocker> {
    let plan = plan_agent_session_action(summary, action, remote_workspace, offline, launch_argv)
        .map_err(map_action_blocker)?;
    Ok(AgentSessionResumePlan {
        agent: plan.agent,
        command: plan.command,
        cwd: plan.cwd,
    })
}

pub(crate) fn resume_plan_for_launch(
    summary: &AgentSessionSummary,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> Result<AgentSessionResumePlan, AgentSessionResumeBlocker> {
    action_plan_for_launch(
        summary,
        AgentSessionAction::Resume,
        remote_workspace,
        offline,
        launch_argv,
    )
}

pub(crate) fn fork_plan_for_launch(
    summary: &AgentSessionSummary,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> Result<AgentSessionResumePlan, AgentSessionResumeBlocker> {
    action_plan_for_launch(
        summary,
        AgentSessionAction::Fork,
        remote_workspace,
        offline,
        launch_argv,
    )
}

pub(crate) fn action_view_with_launch(
    summary: &AgentSessionSummary,
    action: AgentSessionAction,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> AgentSessionResumeView {
    match action_plan_for_launch(summary, action, remote_workspace, offline, launch_argv) {
        Ok(plan) => AgentSessionResumeView {
            enabled: true,
            blocker: None,
            reason: None,
            command: Some(plan.command),
        },
        Err(blocker) => AgentSessionResumeView {
            enabled: false,
            blocker: Some(blocker),
            reason: Some(blocker.message()),
            command: None,
        },
    }
}

pub(crate) fn resume_view_with_launch(
    summary: &AgentSessionSummary,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> AgentSessionResumeView {
    action_view_with_launch(
        summary,
        AgentSessionAction::Resume,
        remote_workspace,
        offline,
        launch_argv,
    )
}

pub(crate) fn fork_view_with_launch(
    summary: &AgentSessionSummary,
    remote_workspace: bool,
    offline: bool,
    launch_argv: Option<&[String]>,
) -> AgentSessionResumeView {
    action_view_with_launch(
        summary,
        AgentSessionAction::Fork,
        remote_workspace,
        offline,
        launch_argv,
    )
}

pub(crate) fn timeline_row(entry: &AgentSessionLogEntry) -> AgentSessionTimelineRow {
    let event = normalize_agent_session_event(&entry.event);
    let (kind, heading, detail, body) = match event {
        AgentSessionEventKind::Start => (
            AgentSessionTimelineKind::Start,
            t(L10nKey::AgentSessionEventStart),
            None,
            String::new(),
        ),
        AgentSessionEventKind::Prompt { text } => (
            AgentSessionTimelineKind::Prompt,
            t(L10nKey::AgentSessionEventPrompt),
            None,
            normalize_prompt(&text),
        ),
        AgentSessionEventKind::Activity {
            phase,
            tool,
            summary,
        } => {
            let (kind, heading) = match phase {
                ActivityPhase::Start => (
                    AgentSessionTimelineKind::ActivityStart,
                    t(L10nKey::AgentSessionEventActivityStart),
                ),
                ActivityPhase::End => (
                    AgentSessionTimelineKind::ActivityEnd,
                    t(L10nKey::AgentSessionEventActivityEnd),
                ),
            };
            (kind, heading, tool, summary)
        }
        AgentSessionEventKind::Waiting {
            kind,
            summary,
            request_id: _,
        } => (
            AgentSessionTimelineKind::Waiting,
            t(L10nKey::AgentSessionEventWaiting),
            Some(waiting_kind_label(kind).to_string()),
            summary
                .map(|s| sanitize_single_line(&s, HEADER_TEXT_BYTES))
                .unwrap_or_default(),
        ),
        AgentSessionEventKind::Reply { text } => (
            AgentSessionTimelineKind::Reply,
            t(L10nKey::AgentSessionEventReply),
            None,
            normalize_reply(&text),
        ),
        AgentSessionEventKind::TurnDone => (
            AgentSessionTimelineKind::TurnDone,
            t(L10nKey::AgentSessionEventTurnDone),
            None,
            String::new(),
        ),
        AgentSessionEventKind::Error { message } => (
            AgentSessionTimelineKind::Error,
            t(L10nKey::AgentSessionEventError),
            None,
            normalize_error_message(&message),
        ),
        AgentSessionEventKind::End { outcome } => (
            AgentSessionTimelineKind::End,
            t(L10nKey::AgentSessionEventEnd),
            None,
            outcome_label(outcome).to_string(),
        ),
    };
    AgentSessionTimelineRow {
        seq: entry.seq,
        at_ms: entry.at_ms,
        kind,
        heading: heading.to_string(),
        detail: detail
            .map(|d| sanitize_single_line(&d, HEADER_TEXT_BYTES))
            .filter(|d| !d.is_empty()),
        body,
    }
}

fn rows_from_cached(cached: &CachedAgentSessionLog) -> Vec<AgentSessionTimelineRow> {
    let mut entries = cached.entries.clone();
    entries.sort_by_key(|entry| entry.seq);
    entries.iter().map(timeline_row).collect()
}

pub(crate) fn timeline_view(
    status: &AgentSessionLogStatus,
    cached: Option<&CachedAgentSessionLog>,
    stale: bool,
) -> AgentSessionTimelineView {
    if stale || matches!(status, AgentSessionLogStatus::Offline) {
        let mut view = AgentSessionTimelineView {
            rows: cached.map(rows_from_cached).unwrap_or_default(),
            notices: vec![AgentSessionTimelineNotice::Offline],
        };
        if let Some(cached) = cached {
            if !cached.entries.is_empty() && cached.older_entries_dropped() {
                view.notices.push(AgentSessionTimelineNotice::OlderDropped);
            }
        }
        return view;
    }
    match status {
        AgentSessionLogStatus::Idle | AgentSessionLogStatus::Loading { .. } => {
            AgentSessionTimelineView {
                rows: Vec::new(),
                notices: vec![AgentSessionTimelineNotice::Loading],
            }
        }
        AgentSessionLogStatus::Unsupported => AgentSessionTimelineView {
            rows: Vec::new(),
            notices: vec![AgentSessionTimelineNotice::Unsupported],
        },
        AgentSessionLogStatus::Offline => unreachable!("handled above"),
        AgentSessionLogStatus::Failed { message, .. } => AgentSessionTimelineView {
            rows: cached.map(rows_from_cached).unwrap_or_default(),
            notices: vec![AgentSessionTimelineNotice::Failed(sanitize_single_line(
                message,
                HEADER_TEXT_BYTES,
            ))],
        },
        AgentSessionLogStatus::Ready { .. } => {
            let Some(cached) = cached else {
                return AgentSessionTimelineView {
                    rows: Vec::new(),
                    notices: vec![AgentSessionTimelineNotice::Empty],
                };
            };
            let rows = rows_from_cached(cached);
            let mut notices = Vec::new();
            if rows.is_empty() {
                notices.push(AgentSessionTimelineNotice::Empty);
            } else if cached.older_entries_dropped() {
                notices.push(AgentSessionTimelineNotice::OlderDropped);
            }
            AgentSessionTimelineView { rows, notices }
        }
    }
}

/// Whether Allow/Deny controls can be offered for the summary, and the
/// waiting details they apply to. Buttons appear only when the session is
/// actively Waiting, the summary declares `decision_via_hook`, the agent has a
/// real decision-capable hook, and the connected daemon negotiated the
/// additive decision feature.
pub(crate) fn decision_view(
    summary: &AgentSessionSummary,
    availability: AgentSessionLogAvailability,
    stale: bool,
    status: Option<&AgentSessionDecisionStatus>,
) -> AgentSessionDecisionView {
    let Some(waiting) = summary.waiting.as_ref() else {
        return AgentSessionDecisionView::default();
    };
    let active_waiting = matches!(
        summary.phase,
        SessionPhase::Starting | SessionPhase::Running
    ) && summary.status == AgentStatus::Waiting;
    let raw_request_id = waiting.request_id.as_deref();
    let request_id = raw_request_id
        .map(|id| sanitize_single_line(id, 128))
        .filter(|id| !id.is_empty());
    let waiting_summary = waiting
        .summary
        .as_deref()
        .map(|text| sanitize_single_line(text, HEADER_TEXT_BYTES))
        .filter(|text| !text.is_empty());
    if !active_waiting {
        let blocker = Some(AgentSessionDecisionBlocker::NotWaiting);
        return AgentSessionDecisionView {
            visible: false,
            available: false,
            reason: blocker.map(AgentSessionDecisionBlocker::message),
            blocker,
            request_id,
            kind: Some(waiting.kind),
            summary: waiting_summary,
            status: status.cloned(),
        };
    }
    let blocker = if stale || availability == AgentSessionLogAvailability::Offline {
        Some(AgentSessionDecisionBlocker::Offline)
    } else if availability != AgentSessionLogAvailability::Supported {
        Some(AgentSessionDecisionBlocker::UnsupportedServer)
    } else if !summary.capabilities.decision_via_hook
        || !agent_supports_hook_decisions(&summary.agent)
    {
        Some(AgentSessionDecisionBlocker::UnsupportedCapability)
    } else if !matches!(
        waiting.kind,
        WaitingKind::Permission | WaitingKind::Question
    ) {
        Some(AgentSessionDecisionBlocker::UnsupportedKind)
    } else if raw_request_id.is_none_or(|id| validate_decision_request_id(id).is_err()) {
        Some(AgentSessionDecisionBlocker::MissingRequestId)
    } else {
        None
    };
    AgentSessionDecisionView {
        visible: true,
        available: blocker.is_none(),
        reason: blocker.map(AgentSessionDecisionBlocker::message),
        blocker,
        request_id,
        kind: Some(waiting.kind),
        summary: waiting_summary,
        status: status.cloned(),
    }
}

fn decision_status_message(status: &AgentSessionDecisionStatus) -> (String, bool) {
    match status {
        AgentSessionDecisionStatus::Sending { .. } => {
            (t(L10nKey::AgentSessionDecisionSending).to_string(), false)
        }
        AgentSessionDecisionStatus::Sent { .. } => {
            (t(L10nKey::AgentSessionDecisionSent).to_string(), false)
        }
        AgentSessionDecisionStatus::Failed {
            timed_out: true, ..
        } => (t(L10nKey::AgentSessionDecisionTimedOut).to_string(), true),
        AgentSessionDecisionStatus::Failed { message, .. } => (
            t_fmt(
                L10nKey::AgentSessionDecisionFailed,
                &[("error", &sanitize_single_line(message, HEADER_TEXT_BYTES))],
            ),
            true,
        ),
        AgentSessionDecisionStatus::Gone { .. } => {
            (t(L10nKey::AgentSessionDecisionGone).to_string(), true)
        }
        AgentSessionDecisionStatus::Resolved { .. } => {
            (t(L10nKey::AgentSessionDecisionResolved).to_string(), false)
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn detail_view(
    summary: &AgentSessionSummary,
    now_ms: u64,
    availability: AgentSessionLogAvailability,
    stale: bool,
    parent_available: bool,
    remote_workspace: bool,
    log_status: &AgentSessionLogStatus,
    cached_log: Option<&CachedAgentSessionLog>,
) -> AgentSessionDetailModel {
    detail_view_with_launch(
        summary,
        now_ms,
        availability,
        stale,
        parent_available,
        remote_workspace,
        log_status,
        cached_log,
        None,
    )
}

pub(crate) fn detail_view_with_launch(
    summary: &AgentSessionSummary,
    now_ms: u64,
    availability: AgentSessionLogAvailability,
    stale: bool,
    parent_available: bool,
    remote_workspace: bool,
    log_status: &AgentSessionLogStatus,
    cached_log: Option<&CachedAgentSessionLog>,
    launch_argv: Option<&[String]>,
) -> AgentSessionDetailModel {
    let agent_key = normalize_agent_key(&summary.agent);
    let offline = stale || availability == AgentSessionLogAvailability::Offline;
    let dismiss_reason = dismiss_blocker(summary, availability, stale);
    let resume = resume_view_with_launch(summary, remote_workspace, offline, launch_argv);
    let fork = fork_view_with_launch(summary, remote_workspace, offline, launch_argv);
    let waiting = waiting_line(summary, now_ms);
    let current = summary
        .current
        .as_deref()
        .map(|s| sanitize_single_line(s, HEADER_TEXT_BYTES))
        .filter(|s| !s.is_empty());
    AgentSessionDetailModel {
        id: summary.id,
        agent: agent_display_name(&agent_key),
        agent_key,
        title: normalize_title(&summary.title),
        phase: phase_label(summary.phase).to_string(),
        status: status_label(summary.status).to_string(),
        outcome: summary.outcome.map(|o| outcome_label(o).to_string()),
        duration: duration_label(summary, now_ms),
        waiting,
        current,
        parent: parent_view(summary, parent_available),
        cwd: summary
            .cwd
            .as_deref()
            .map(|p| sanitize_single_line(p, HEADER_PATH_BYTES))
            .filter(|p| !p.is_empty()),
        project_root: summary
            .project_root
            .as_deref()
            .map(|p| sanitize_single_line(p, HEADER_PATH_BYTES))
            .filter(|p| !p.is_empty()),
        external_id: summary
            .external_id
            .as_deref()
            .map(|s| sanitize_single_line(s, HEADER_EXTERNAL_ID_BYTES))
            .filter(|s| !s.is_empty()),
        external_sub_id: summary
            .external_sub_id
            .as_deref()
            .map(|s| sanitize_single_line(s, HEADER_EXTERNAL_ID_BYTES))
            .filter(|s| !s.is_empty()),
        resumable: summary.resumable,
        capabilities: capabilities_label(summary),
        timeline: timeline_view(log_status, cached_log, stale),
        dismiss: AgentSessionDismissView {
            enabled: dismiss_reason.is_none(),
            reason: dismiss_reason,
        },
        resume,
        fork,
        decision: decision_view(summary, availability, stale, None),
    }
}

// ---------------------------------------------------------------------------
// App wiring
// ---------------------------------------------------------------------------

impl Tty7App {
    fn agent_launch_argv_for(agent: CLIAgent, cx: &App) -> Vec<String> {
        let config = cx.global::<crate::core::config::Config>();
        agent
            .launch_command(&config.agent_launch)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    fn parent_pane_location(
        &self,
        pane_id: u64,
        cx: &App,
    ) -> Option<(usize, crate::ui::pane::PaneSlot)> {
        self.tabs.iter().enumerate().find_map(|(index, tab)| {
            tab.pane
                .leaves()
                .into_iter()
                .find(|slot| {
                    slot.terminal()
                        .is_some_and(|view| view.read(cx).pane_id == pane_id)
                })
                .map(|slot| (index, slot))
        })
    }

    fn agent_session_parent_available(&self, summary: &AgentSessionSummary, cx: &App) -> bool {
        match summary.parent {
            Some(ParentRef::Pane { pane }) => self.parent_pane_location(pane, cx).is_some(),
            Some(ParentRef::Session { id }) => {
                WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id).is_some()
            }
            None => false,
        }
    }

    /// Reveal the parent pane/tab or select the parent virtual session. Returns
    /// false and leaves the selection untouched when the parent is gone.
    pub(crate) fn go_to_agent_session_parent_by_id(
        &mut self,
        id: AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(summary) = WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id) else {
            return false;
        };
        match summary.parent {
            None => false,
            Some(ParentRef::Pane { pane }) => {
                let Some((index, slot)) = self.parent_pane_location(pane, cx) else {
                    return false;
                };
                self.activate(index, window, cx);
                let handle = slot.focus_handle(cx);
                window.focus(&handle, cx);
                cx.notify();
                true
            }
            Some(ParentRef::Session { id: parent_id }) => self.select_agent_session(parent_id, cx),
        }
    }

    /// Open a brand-new real tab/pane in the same local workspace/cwd and type
    /// the resume command there. Never touches the running headless session.
    pub(crate) fn resume_agent_session_by_id(
        &mut self,
        id: AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(summary) = WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id) else {
            return false;
        };
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let offline = self.agent_sessions_stale(cx)
            || self.agent_session_log_availability(cx) == AgentSessionLogAvailability::Offline;
        let launch_argv = CLIAgent::from_slug(&normalize_agent_key(&summary.agent))
            .map(|agent| Self::agent_launch_argv_for(agent, cx));
        let Ok(plan) = resume_plan_for_launch(&summary, remote, offline, launch_argv.as_deref())
        else {
            return false;
        };
        let cwd = plan.cwd.map(PathBuf::from);
        let Some(slot) = self.new_tab_slot(cwd, None, window, cx) else {
            return false;
        };
        crate::ui::agent_launch::run_when_ready(&slot, plan.command, cx);
        true
    }

    /// Open a brand-new real tab/pane for a capability-gated fork. The old
    /// headless row and the source agent session are left untouched.
    pub(crate) fn fork_agent_session_by_id(
        &mut self,
        id: AgentSessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(summary) = WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id) else {
            return false;
        };
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let offline = self.agent_sessions_stale(cx)
            || self.agent_session_log_availability(cx) == AgentSessionLogAvailability::Offline;
        let launch_argv = CLIAgent::from_slug(&normalize_agent_key(&summary.agent))
            .map(|agent| Self::agent_launch_argv_for(agent, cx));
        let Ok(plan) = fork_plan_for_launch(&summary, remote, offline, launch_argv.as_deref())
        else {
            return false;
        };
        let cwd = plan.cwd.map(PathBuf::from);
        let Some(slot) = self.new_tab_slot(cwd, None, window, cx) else {
            return false;
        };
        crate::ui::agent_launch::run_when_ready(&slot, plan.command, cx);
        true
    }

    pub(crate) fn render_agent_session_detail(
        &self,
        id: AgentSessionId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let Some(summary) = WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id) else {
            return v_flex()
                .id("agent-session-detail-missing")
                .size_full()
                .items_center()
                .justify_center()
                .bg(theme.background)
                .text_sm()
                .text_color(muted)
                .child(t(L10nKey::AgentSessionNotFound))
                .into_any_element();
        };
        let now_ms = crate::core::config::unix_now().saturating_mul(1000);
        let availability = self.agent_session_log_availability(cx);
        let stale = self.agent_sessions_stale(cx);
        let parent_available = self.agent_session_parent_available(&summary, cx);
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let log_status = self.agent_session_logs.status().clone();
        let cached = self.agent_session_logs.cached_log(id).cloned();
        let launch_argv = CLIAgent::from_slug(&normalize_agent_key(&summary.agent))
            .map(|agent| Self::agent_launch_argv_for(agent, cx));
        let mut model = detail_view_with_launch(
            &summary,
            now_ms,
            availability,
            stale,
            parent_available,
            remote,
            &log_status,
            cached.as_ref(),
            launch_argv.as_deref(),
        );
        let decision_availability = self.agent_session_decision_availability(cx);
        let decision_request_id = summary
            .waiting
            .as_ref()
            .and_then(|waiting| waiting.request_id.as_deref());
        let decision_status = decision_request_id
            .and_then(|request_id| self.agent_session_decisions.status_for(id, request_id));
        model.decision = decision_view(&summary, decision_availability, stale, decision_status);

        let mut meta = h_flex().flex_wrap().items_center().gap_3();
        meta = meta.child(
            h_flex()
                .items_center()
                .gap_1()
                .text_xs()
                .child(div().text_color(muted).child(model.phase.clone()))
                .child(div().text_color(foreground).child(model.status.clone())),
        );
        if let Some(outcome) = model.outcome.clone() {
            meta = meta.child(div().text_xs().text_color(foreground).child(outcome));
        }
        meta = meta.child(
            h_flex()
                .items_center()
                .gap_1()
                .text_xs()
                .child(
                    div()
                        .text_color(muted)
                        .child(t(L10nKey::AgentSessionDuration)),
                )
                .child(div().text_color(foreground).child(model.duration.clone())),
        );

        let mut header = v_flex().gap_2().child(
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(muted)
                        .child(model.agent.clone()),
                )
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(foreground)
                        .child(model.title.clone()),
                ),
        );
        header = header.child(meta);
        if let Some(waiting) = model.waiting.clone() {
            header = header.child(
                div()
                    .text_sm()
                    .text_color(gpui::rgb(0xF59E0B))
                    .child(waiting),
            );
        }
        if model.decision.visible {
            let decision = &model.decision;
            let mut block = v_flex()
                .id("agent-session-decision")
                .gap_1()
                .p_2()
                .rounded(crate::ui::rounding::ROW_RADIUS)
                .bg(theme.secondary.opacity(0.35))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(muted)
                        .child(t(L10nKey::AgentSessionDecisionTitle)),
                );
            if let Some(kind) = decision.kind {
                block = block.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(foreground)
                        .child(waiting_kind_label(kind).to_string())
                        .when_some(decision.summary.clone(), |row, summary| {
                            row.child(div().text_color(muted).child(summary))
                        }),
                );
            }
            if let Some(request_id) = decision.request_id.clone() {
                block = block.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(t(L10nKey::AgentSessionDecisionRequestId))
                        .child(
                            div()
                                .font_family("monospace")
                                .text_color(foreground)
                                .child(request_id),
                        ),
                );
            }
            if let Some(status) = decision.status.as_ref() {
                let (message, danger) = decision_status_message(status);
                block = block.child(
                    div()
                        .text_xs()
                        .text_color(if danger { theme.danger } else { muted })
                        .child(message),
                );
            }
            if decision.available {
                let locked = decision.status.as_ref().is_some_and(|status| {
                    matches!(
                        status,
                        AgentSessionDecisionStatus::Sending { .. }
                            | AgentSessionDecisionStatus::Sent { .. }
                            | AgentSessionDecisionStatus::Gone { .. }
                            | AgentSessionDecisionStatus::Resolved { .. }
                    )
                });
                let enabled = !locked;
                let request_id = decision.request_id.clone().unwrap_or_default();
                let allow_request_id = request_id.clone();
                let allow_id = id;
                let mut allow = action_button(
                    "agent-session-decision-allow",
                    t(L10nKey::AgentSessionDecisionAllow).to_string(),
                    enabled,
                    cx,
                );
                if enabled {
                    allow = allow.on_click(cx.listener(move |this, _, _window, cx| {
                        this.decide_agent_session(
                            allow_id,
                            allow_request_id.clone(),
                            AgentSessionDecision::Allow,
                            cx,
                        );
                    }));
                }
                let deny_request_id = request_id;
                let deny_id = id;
                let mut deny = action_button(
                    "agent-session-decision-deny",
                    t(L10nKey::AgentSessionDecisionDeny).to_string(),
                    enabled,
                    cx,
                );
                if enabled {
                    deny = deny.on_click(cx.listener(move |this, _, _window, cx| {
                        this.decide_agent_session(
                            deny_id,
                            deny_request_id.clone(),
                            AgentSessionDecision::Deny,
                            cx,
                        );
                    }));
                }
                block = block.child(h_flex().items_center().gap_2().child(allow).child(deny));
            } else if let Some(reason) = decision.reason.clone() {
                block = block.child(div().text_xs().text_color(muted).child(reason));
            }
            header = header.child(block);
        }
        if let Some(current) = model.current.clone() {
            header = header.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .text_color(muted)
                            .child(t(L10nKey::AgentSessionCurrent)),
                    )
                    .child(div().text_color(foreground).child(current)),
            );
        }

        // Parent link.
        let mut parent_row = h_flex().items_center().gap_2().text_sm();
        parent_row = parent_row.child(
            div()
                .text_color(muted)
                .child(t(L10nKey::AgentSessionParent)),
        );
        parent_row = parent_row.child(
            div()
                .text_color(foreground)
                .child(model.parent.label.clone()),
        );
        if model.parent.target != AgentSessionParentTarget::Root {
            let parent_enabled = model.parent.available;
            let click_id = id;
            let mut button = action_button(
                "agent-session-go-parent",
                t(L10nKey::AgentSessionActionGoToParent).to_string(),
                parent_enabled,
                cx,
            );
            if parent_enabled {
                button = button.on_click(cx.listener(move |this, _, window, cx| {
                    this.go_to_agent_session_parent_by_id(click_id, window, cx);
                }));
            }
            parent_row = parent_row.child(button);
            if let Some(reason) = model.parent.reason.clone() {
                parent_row = parent_row.child(div().text_xs().text_color(muted).child(reason));
            }
        }
        header = header.child(parent_row);

        // Paths and external ids.
        if let Some(cwd) = model.cwd.clone() {
            header = header.child(header_line(
                t(L10nKey::AgentSessionCwd),
                cwd,
                false,
                muted,
                foreground,
            ));
        }
        if let Some(project) = model.project_root.clone() {
            header = header.child(header_line(
                t(L10nKey::AgentSessionProject),
                project,
                false,
                muted,
                foreground,
            ));
        }
        if let Some(external_id) = model.external_id.clone() {
            let copy_text = external_id.clone();
            let copy = action_button(
                "agent-session-copy-external",
                t(L10nKey::CmdCopy).to_string(),
                true,
                cx,
            )
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_text.clone()));
            }));
            header = header.child(
                header_line(
                    t(L10nKey::AgentSessionExternalId),
                    external_id,
                    true,
                    muted,
                    foreground,
                )
                .child(copy),
            );
        }
        if let Some(external_sub_id) = model.external_sub_id.clone() {
            let copy_text = external_sub_id.clone();
            let copy = action_button(
                "agent-session-copy-external-sub",
                t(L10nKey::CmdCopy).to_string(),
                true,
                cx,
            )
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_text.clone()));
            }));
            header = header.child(
                header_line(
                    t(L10nKey::AgentSessionExternalSubId),
                    external_sub_id,
                    true,
                    muted,
                    foreground,
                )
                .child(copy),
            );
        }

        // Resumable/capabilities state.
        header = header.child(
            h_flex()
                .flex_wrap()
                .items_center()
                .gap_4()
                .text_xs()
                .text_color(muted)
                .child(format!(
                    "{}: {}",
                    t(L10nKey::AgentSessionResumable),
                    if model.resumable {
                        t(L10nKey::AgentSessionResumableYes)
                    } else {
                        t(L10nKey::AgentSessionResumableNo)
                    }
                ))
                .child(format!(
                    "{}: {}",
                    t(L10nKey::AgentSessionCapabilities),
                    model.capabilities
                )),
        );
        // Input channel: shown only when the session advertised it and the
        // local daemon negotiated the feature. The field is never focused
        // automatically and never writes to a pane/PTY.
        let input_feature_supported =
            crate::ui::tree_sync::supports_agent_session_input_on(cx, self.workspace);
        let input_view = crate::ui::agent_session_input::view(
            &summary,
            input_feature_supported,
            remote,
            stale
                || matches!(
                    self.remote_status(cx),
                    Some(status)
                        if status != crate::ui::remote_workspace::RemoteStatus::Attached
                ),
            &self.agent_session_input_ui,
        );
        if input_view.visible {
            let can_submit =
                input_view.enabled && !self.agent_session_input.read(cx).value().is_empty();
            let mut send = action_button(
                "agent-session-input-send",
                input_view.send_label.clone(),
                can_submit,
                cx,
            );
            if can_submit {
                send = send.on_click(cx.listener(|this, _, window, cx| {
                    this.submit_agent_session_input(window, cx);
                }));
            }
            let mut input_panel = v_flex().id("agent-session-input").w_full().gap_1().child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.agent_session_input).xsmall()),
                    )
                    .child(send),
            );
            if let Some(notice) = input_view.notice.clone() {
                input_panel = input_panel.child(div().text_xs().text_color(muted).child(notice));
            }
            if let Some(status) = input_view.status.clone() {
                let color = if status.danger { theme.danger } else { muted };
                input_panel = input_panel.child(
                    div()
                        .id("agent-session-input-status")
                        .text_xs()
                        .text_color(color)
                        .child(status.text),
                );
            }
            header = header.child(input_panel);
        } else if let Some(reason) = input_view.notice.clone() {
            header = header.child(
                div()
                    .id("agent-session-input-unavailable")
                    .text_xs()
                    .text_color(muted)
                    .child(reason),
            );
        }

        // Actions.
        let dismiss_enabled = model.dismiss.enabled;
        let resume_enabled = model.resume.enabled;
        let fork_enabled = model.fork.enabled;
        let dismiss_id = id;
        let mut dismiss = action_button(
            "agent-session-dismiss",
            t(L10nKey::AgentSessionActionDismiss).to_string(),
            dismiss_enabled,
            cx,
        );
        if dismiss_enabled {
            dismiss = dismiss.on_click(cx.listener(move |this, _, _window, cx| {
                this.dismiss_agent_session(dismiss_id, cx);
            }));
        }
        let resume_id = id;
        let mut resume = action_button(
            "agent-session-resume",
            t(L10nKey::AgentSessionActionContinue).to_string(),
            resume_enabled,
            cx,
        );
        if resume_enabled {
            resume = resume.on_click(cx.listener(move |this, _, window, cx| {
                this.resume_agent_session_by_id(resume_id, window, cx);
            }));
        }
        let fork_id = id;
        let mut fork = action_button(
            "agent-session-fork",
            t(L10nKey::AgentSessionActionFork).to_string(),
            fork_enabled,
            cx,
        );
        if fork_enabled {
            fork = fork.on_click(cx.listener(move |this, _, window, cx| {
                this.fork_agent_session_by_id(fork_id, window, cx);
            }));
        }
        let mut actions = h_flex().flex_wrap().items_center().gap_2().child(dismiss);
        if let Some(reason) = model.dismiss.reason.clone() {
            actions = actions.child(div().text_xs().text_color(muted).child(reason));
        }
        actions = actions.child(resume);
        if let Some(reason) = model.resume.reason.clone() {
            actions = actions.child(div().text_xs().text_color(muted).child(reason));
        }
        actions = actions.child(fork);
        if let Some(reason) = model.fork.reason.clone() {
            actions = actions.child(div().text_xs().text_color(muted).child(reason));
        }
        header = header.child(actions);

        // Timeline.
        let mut timeline = v_flex()
            .id("agent-session-timeline")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.agent_session_scroll)
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(t(L10nKey::AgentSessionTimeline)),
            );
        for (index, notice) in model.timeline.notices.iter().enumerate() {
            let color = match notice {
                AgentSessionTimelineNotice::Failed(_) => theme.danger,
                _ => muted,
            };
            timeline = timeline.child(
                div()
                    .id(("agent-session-timeline-notice", index))
                    .text_sm()
                    .text_color(color)
                    .child(notice.message()),
            );
        }
        for (index, row) in model.timeline.rows.iter().enumerate() {
            let mut row_el = v_flex()
                .id(("agent-session-timeline-row", index))
                .w_full()
                .gap_1()
                .p_2()
                .rounded(crate::ui::rounding::ROW_RADIUS)
                .bg(theme.secondary.opacity(0.35))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(row.heading.clone())
                        .when_some(row.detail.clone(), |line, detail| line.child(detail)),
                );
            if !row.body.is_empty() {
                row_el = row_el.child(
                    div()
                        .text_sm()
                        .text_color(foreground)
                        .whitespace_normal()
                        .child(row.body.clone()),
                );
            }
            timeline = timeline.child(row_el);
        }

        v_flex()
            .id("agent-session-detail")
            .size_full()
            .bg(crate::ui::theme::workspace_surface_color(cx))
            .text_color(foreground)
            .p(px(24.))
            .gap_4()
            .child(header)
            .child(timeline)
            .into_any_element()
    }
}

fn header_line(
    label: &'static str,
    value: String,
    mono: bool,
    muted: gpui::Hsla,
    foreground: gpui::Hsla,
) -> gpui::Div {
    h_flex()
        .items_center()
        .gap_2()
        .text_xs()
        .child(div().flex_shrink_0().text_color(muted).child(label))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(foreground)
                .when(mono, |d| d.font_family("monospace"))
                .child(value),
        )
}

fn action_button(
    id: &'static str,
    label: String,
    enabled: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let theme = cx.theme();
    let rungs = cx.global::<crate::ui::presets::Surfaces>().window;
    let (fill, hover, ink): (Option<gpui::Hsla>, Option<gpui::Hsla>, gpui::Hsla) = if enabled {
        (
            Some(gpui::rgb(rungs.hover).into()),
            Some(gpui::rgb(rungs.selected).into()),
            theme.foreground,
        )
    } else {
        (
            Some(gpui::rgb(rungs.hover).into()),
            None,
            theme.muted_foreground,
        )
    };
    h_flex()
        .id(id)
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(28.))
        .px(px(10.))
        .rounded(px(6.))
        .text_size(rems(12.5 / 16.))
        .text_color(ink)
        .when_some(fill, |b, fill| b.bg(fill))
        .when_some(hover, |b, hover| b.hover(move |s| s.bg(hover)))
        .when(enabled, |b| b.cursor_pointer())
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::group_key::{AutoKey, GroupKey, WorkspaceGroups};
    use crate::ui::agent_session_data::{AGENT_SESSION_LOG_DEBOUNCE, AgentSessionLogController};
    use crate::ui::tab_sidebar::virtual_session_group_key;
    use std::time::Instant;
    use tty7_core::core::agent_session::{
        MAX_AGENT_SESSION_PROMPT_BYTES, ReportedBy, SessionCapabilities, SessionGroup,
        WaitingSummary,
    };
    use tty7_core::core::session::WorkspaceId;

    fn session_id(n: u128) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{n:012x}").parse().unwrap()
    }

    fn summary(n: u128) -> AgentSessionSummary {
        AgentSessionSummary {
            id: session_id(n),
            workspace: WorkspaceId::new(),
            parent: None,
            agent: "pi".into(),
            title: "parser fix".into(),
            cwd: Some("/repo".into()),
            project_root: Some("/repo".into()),
            group: None,
            phase: SessionPhase::Running,
            status: AgentStatus::Working,
            outcome: None,
            current: Some("reading files".into()),
            waiting: None,
            created_at: 1_000_000,
            started_at: Some(1_001_000),
            last_activity_at: 1_001_000,
            ended_at: None,
            lost_at: None,
            external_id: Some("pi-session-1".into()),
            external_sub_id: None,
            instance: None,
            resumable: true,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Trace,
            revision: 1,
        }
    }

    fn entry(seq: u64, event: AgentSessionEventKind) -> AgentSessionLogEntry {
        AgentSessionLogEntry {
            seq,
            at_ms: seq * 1000,
            event,
        }
    }

    fn cached(
        id: AgentSessionId,
        revision: u64,
        entries: Vec<AgentSessionLogEntry>,
        truncated: bool,
    ) -> CachedAgentSessionLog {
        CachedAgentSessionLog::from_parts(id, revision, entries, truncated)
    }

    #[test]
    fn timeline_renders_every_normalized_event_kind_and_clips_untrusted_text() {
        let long_prompt = format!("{} \x1b[31msecret\x1b[0m {}", "p".repeat(10_000), "tail");
        let long_reply = format!("\x1b]0;title\x07{}", "r".repeat(20_000));
        let entries = vec![
            entry(1, AgentSessionEventKind::Start),
            entry(2, AgentSessionEventKind::Prompt { text: long_prompt }),
            entry(
                3,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".into()),
                    summary: "cargo test".into(),
                },
            ),
            entry(
                4,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::End,
                    tool: Some("Bash".into()),
                    summary: "exit 0".into(),
                },
            ),
            entry(
                5,
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Bash: rm -rf target".into()),
                    request_id: Some("req-1".into()),
                },
            ),
            entry(6, AgentSessionEventKind::Reply { text: long_reply }),
            entry(7, AgentSessionEventKind::TurnDone),
            entry(
                8,
                AgentSessionEventKind::Error {
                    message: "tool failed".into(),
                },
            ),
            entry(
                9,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded,
                },
            ),
        ];
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 9,
                truncated: false,
            },
            Some(&cached(session_id(1), 9, entries, false)),
            false,
        );
        assert!(view.notices.is_empty());
        let kinds: Vec<_> = view.rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                AgentSessionTimelineKind::Start,
                AgentSessionTimelineKind::Prompt,
                AgentSessionTimelineKind::ActivityStart,
                AgentSessionTimelineKind::ActivityEnd,
                AgentSessionTimelineKind::Waiting,
                AgentSessionTimelineKind::Reply,
                AgentSessionTimelineKind::TurnDone,
                AgentSessionTimelineKind::Error,
                AgentSessionTimelineKind::End,
            ]
        );
        let prompt = &view.rows[1];
        assert!(
            !prompt.body.contains('\x1b'),
            "ANSI is stripped: {:?}",
            prompt.body
        );
        assert!(prompt.body.len() <= MAX_AGENT_SESSION_PROMPT_BYTES);
        assert_eq!(view.rows[2].detail.as_deref(), Some("Bash"));
        assert_eq!(view.rows[2].body, "cargo test");
        assert_eq!(view.rows[3].body, "exit 0");
        assert_eq!(view.rows[4].detail.as_deref(), Some("Permission"));
        assert_eq!(view.rows[4].body, "Bash: rm -rf target");
        assert!(view.rows[5].body.len() <= 8192);
        assert!(!view.rows[5].body.contains('\x1b'));
        assert_eq!(view.rows[7].body, "tool failed");
        assert_eq!(view.rows[8].body, "Succeeded");
    }

    #[test]
    fn timeline_empty_loading_error_and_unsupported_states_are_distinct() {
        let id = session_id(2);
        let empty = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            Some(&cached(id, 1, Vec::new(), false)),
            false,
        );
        assert!(empty.rows.is_empty());
        assert_eq!(empty.notices, vec![AgentSessionTimelineNotice::Empty]);
        assert_eq!(empty.notices[0].message(), t(L10nKey::AgentSessionLogEmpty));

        let loading = timeline_view(&AgentSessionLogStatus::Loading { revision: 2 }, None, false);
        assert_eq!(loading.notices, vec![AgentSessionTimelineNotice::Loading]);

        let unsupported = timeline_view(&AgentSessionLogStatus::Unsupported, None, false);
        assert_eq!(
            unsupported.notices,
            vec![AgentSessionTimelineNotice::Unsupported]
        );
        assert_eq!(
            unsupported.notices[0].message(),
            t(L10nKey::AgentSessionLogUnsupported)
        );

        let offline = timeline_view(&AgentSessionLogStatus::Offline, None, false);
        assert_eq!(offline.notices, vec![AgentSessionTimelineNotice::Offline]);
        assert_eq!(
            offline.notices[0].message(),
            t(L10nKey::AgentSessionLogOffline)
        );

        let failed = timeline_view(
            &AgentSessionLogStatus::Failed {
                revision: 3,
                message: "timed out".into(),
            },
            None,
            false,
        );
        assert_eq!(
            failed.notices,
            vec![AgentSessionTimelineNotice::Failed("timed out".into())]
        );
        assert!(failed.notices[0].message().contains("timed out"));
    }

    #[test]
    fn evicted_ring_and_truncated_reply_show_the_older_events_notice() {
        let id = session_id(3);
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 2,
                truncated: true,
            },
            Some(&cached(
                id,
                2,
                vec![entry(6, AgentSessionEventKind::TurnDone)],
                true,
            )),
            false,
        );
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.notices, vec![AgentSessionTimelineNotice::OlderDropped]);
        assert_eq!(
            view.notices[0].message(),
            t(L10nKey::AgentSessionLogOlderDropped)
        );
    }

    #[test]
    fn detail_header_contains_facts_and_sanitized_identity() {
        let mut s = summary(4);
        s.phase = SessionPhase::Ended;
        s.status = AgentStatus::Done;
        s.outcome = Some(SessionOutcome::Failed);
        s.title = format!("  \x1b[31mtitle\x1b[0m  {}", "x".repeat(200));
        s.cwd = Some("/repo\x07".into());
        s.external_id = Some("ext-1\nmore".into());
        s.waiting = Some(WaitingSummary {
            kind: WaitingKind::Question,
            summary: Some("pick one".into()),
            request_id: None,
            since_ms: 999_000,
        });
        s.ended_at = Some(1_061_000);
        let model = detail_view(
            &s,
            2_000_000,
            AgentSessionLogAvailability::Supported,
            false,
            false,
            false,
            &AgentSessionLogStatus::Offline,
            None,
        );
        assert_eq!(model.agent, "Pi");
        assert_eq!(model.phase, "Ended");
        assert_eq!(model.status, "Done");
        assert_eq!(model.outcome.as_deref(), Some("Failed"));
        assert_eq!(model.duration, "1m");
        assert!(model.title.chars().count() <= 120);
        assert!(!model.title.contains('\x1b'));
        assert_eq!(model.cwd.as_deref(), Some("/repo"));
        assert_eq!(model.external_id.as_deref(), Some("ext-1 more"));
        assert!(model.waiting.as_deref().unwrap().contains("Question"));
        assert!(model.waiting.as_deref().unwrap().contains("pick one"));
        assert_eq!(model.capabilities, t(L10nKey::AgentSessionCapabilitiesNone));
        assert_eq!(model.parent.target, AgentSessionParentTarget::Root);
        assert_eq!(model.external_sub_id, None);
    }

    #[test]
    fn dismiss_and_resume_gates_cover_every_disabled_reason() {
        let mut active = summary(5);
        assert!(
            !detail_view(
                &active,
                1_010_000,
                AgentSessionLogAvailability::Supported,
                false,
                false,
                false,
                &AgentSessionLogStatus::Loading { revision: 1 },
                None,
            )
            .dismiss
            .enabled
        );
        assert_eq!(
            resume_plan(&active, false, false),
            Err(AgentSessionResumeBlocker::StillRunning)
        );

        active.phase = SessionPhase::Ended;
        active.status = AgentStatus::Done;
        active.outcome = Some(SessionOutcome::Succeeded);
        active.ended_at = Some(1_010_000);

        // Resumable gates.
        let plan = resume_plan(&active, false, false).unwrap();
        assert_eq!(plan.agent, CLIAgent::Pi);
        assert_eq!(plan.command, "pi --session pi-session-1");
        assert_eq!(plan.cwd.as_deref(), Some("/repo"));

        active.resumable = false;
        assert_eq!(
            resume_plan(&active, false, false),
            Err(AgentSessionResumeBlocker::NotResumable)
        );
        active.resumable = true;
        active.external_id = None;
        assert_eq!(
            resume_plan(&active, false, false),
            Err(AgentSessionResumeBlocker::NoExternalId)
        );
        active.external_id = Some("ext".into());
        assert_eq!(
            resume_plan(&active, true, false),
            Err(AgentSessionResumeBlocker::RemoteWorkspace)
        );
        assert_eq!(
            resume_plan(&active, false, true),
            Err(AgentSessionResumeBlocker::RemoteOffline)
        );
        active.agent = "generic".into();
        assert_eq!(
            resume_plan(&active, false, false),
            Err(AgentSessionResumeBlocker::UnsupportedAgent)
        );
        active.agent = "claude".into();
        active.external_id = Some("bad id;rm".into());
        assert_eq!(
            resume_plan(&active, false, false),
            Err(AgentSessionResumeBlocker::InvalidSessionId)
        );

        // Dismiss only for ended/lost and an available host.
        let ended = detail_view(
            &active,
            1_010_000,
            AgentSessionLogAvailability::Supported,
            false,
            false,
            false,
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            None,
        );
        assert!(ended.dismiss.enabled);
        let offline = detail_view(
            &active,
            1_010_000,
            AgentSessionLogAvailability::Offline,
            false,
            false,
            false,
            &AgentSessionLogStatus::Offline,
            None,
        );
        assert!(!offline.dismiss.enabled);
        assert!(
            offline
                .dismiss
                .reason
                .as_deref()
                .unwrap()
                .contains("offline")
        );
        active.phase = SessionPhase::Lost;
        let lost = detail_view(
            &active,
            1_010_000,
            AgentSessionLogAvailability::Supported,
            false,
            false,
            false,
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            None,
        );
        assert!(lost.dismiss.enabled);
        active.phase = SessionPhase::Running;
        let running = detail_view(
            &active,
            1_010_000,
            AgentSessionLogAvailability::Supported,
            false,
            false,
            false,
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            None,
        );
        assert!(!running.dismiss.enabled);
        assert!(
            running
                .dismiss
                .reason
                .as_deref()
                .unwrap()
                .contains("dismissed")
        );
    }

    #[test]
    fn resume_command_mapping_covers_pi_claude_and_codex_and_rejects_no_session() {
        for (agent, id, expected) in [
            ("pi", "pi-1", "pi --session pi-1"),
            ("claude-code", "claude-1", "claude --resume claude-1"),
            ("codex-cli", "thread-1", "codex resume thread-1"),
        ] {
            let mut s = summary(6);
            s.agent = agent.into();
            s.phase = SessionPhase::Ended;
            s.external_id = Some(id.into());
            s.resumable = true;
            let plan = resume_plan(&s, false, false).unwrap();
            assert_eq!(plan.command, expected);
        }
        let mut no_session = summary(7);
        no_session.phase = SessionPhase::Ended;
        no_session.resumable = false;
        assert_eq!(
            resume_plan(&no_session, false, false),
            Err(AgentSessionResumeBlocker::NotResumable)
        );
        // The host reports `resumable: false` for ephemeral launches; the
        // command mapping itself also refuses those argv when it sees them.
        assert_eq!(
            CLIAgent::Pi.resume_command(
                "pi-1",
                Some(&["pi".to_string(), "--no-session".to_string()])
            ),
            None
        );
        let mut launch_s = summary(13);
        launch_s.phase = SessionPhase::Ended;
        launch_s.external_id = Some("pi-1".into());
        launch_s.resumable = true;
        assert_eq!(
            resume_plan_for_launch(
                &launch_s,
                false,
                false,
                Some(&["pi".to_string(), "--no-session".to_string()])
            ),
            Err(AgentSessionResumeBlocker::NotResumable)
        );
        let claude_launch = vec![
            "claude".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        let mut claude_s = summary(14);
        claude_s.agent = "claude".into();
        claude_s.phase = SessionPhase::Ended;
        claude_s.external_id = Some("claude-1".into());
        claude_s.resumable = true;
        let plan = resume_plan_for_launch(&claude_s, false, false, Some(&claude_launch)).unwrap();
        assert!(plan.command.contains("claude"));
        assert!(plan.command.contains("--dangerously-skip-permissions"));
        assert!(plan.command.contains("--resume claude-1"));
    }

    #[test]
    fn capabilities_show_both_flags_and_virtual_rows_follow_sidebar_grouping() {
        use crate::core::group_key::PinnedGroup;
        let mut s = summary(12);
        s.capabilities.decision_via_hook = true;
        s.capabilities.input_channel = false;
        let capabilities = capabilities_label(&s);
        assert!(capabilities.contains(t(L10nKey::AgentSessionCapabilityDecision)));
        assert!(capabilities.contains(t(L10nKey::AgentSessionResumableYes)));
        assert!(capabilities.contains(t(L10nKey::AgentSessionCapabilityInput)));
        assert!(capabilities.contains(t(L10nKey::AgentSessionResumableNo)));

        let pinned = PinnedGroup::label("Pinned");
        let pinned_id = pinned.id;
        let groups = WorkspaceGroups {
            pinned: vec![pinned],
            ..Default::default()
        };
        s.group = Some(SessionGroup::Pinned { id: pinned_id });
        assert_eq!(
            virtual_session_group_key(&s, &groups, false),
            Some(GroupKey::Pinned(pinned_id))
        );
        s.group = Some(SessionGroup::SshHost {
            host: "me@box".into(),
        });
        assert_eq!(
            virtual_session_group_key(&s, &groups, true),
            Some(GroupKey::Auto(AutoKey::SshHost("me@box".into())))
        );
        assert_eq!(virtual_session_group_key(&s, &groups, false), None);
        s.group = Some(SessionGroup::Repo {
            root: "/repo".into(),
        });
        assert_eq!(
            virtual_session_group_key(&s, &groups, true),
            Some(GroupKey::Auto(AutoKey::Repo(PathBuf::from("/repo"))))
        );
        // A pinned group the workspace no longer has falls back to auto
        // grouping by project root rather than making an orphan section.
        s.group = Some(SessionGroup::Pinned {
            id: crate::core::group_key::GroupId::new(),
        });
        s.project_root = Some("/repo".into());
        assert_eq!(
            virtual_session_group_key(&s, &groups, true),
            Some(GroupKey::Auto(AutoKey::Repo(PathBuf::from("/repo"))))
        );
    }

    #[test]
    fn parent_link_shows_root_pane_and_session_and_marks_missing_parents() {
        let mut s = summary(8);
        let root = parent_view(&s, false);
        assert_eq!(root.target, AgentSessionParentTarget::Root);
        assert_eq!(root.label, t(L10nKey::AgentSessionRootSession));

        s.parent = Some(ParentRef::Pane { pane: 42 });
        let pane = parent_view(&s, true);
        assert_eq!(pane.target, AgentSessionParentTarget::Pane(42));
        assert!(pane.available);
        assert!(pane.label.contains("%42"));
        let missing = parent_view(&s, false);
        assert!(!missing.available);
        assert!(missing.reason.is_some());

        s.parent = Some(ParentRef::Session { id: session_id(9) });
        let session = parent_view(&s, true);
        assert_eq!(
            session.target,
            AgentSessionParentTarget::Session(session_id(9))
        );
        assert!(session.label.contains(&session_id(9).to_string()));
    }

    #[test]
    fn stale_parent_and_offline_cache_still_show_summary_and_last_rows() {
        let s = summary(10);
        let id = s.id;
        let log = cached(
            id,
            3,
            vec![entry(4, AgentSessionEventKind::TurnDone)],
            false,
        );
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 3,
                truncated: false,
            },
            Some(&log),
            true,
        );
        assert_eq!(view.rows.len(), 1);
        assert!(view.notices.contains(&AgentSessionTimelineNotice::Offline));
        assert!(
            view.notices
                .contains(&AgentSessionTimelineNotice::OlderDropped)
        );
    }

    #[test]
    fn detail_view_has_no_terminal_or_keyboard_injection_code() {
        let source = include_str!("agent_session.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        for forbidden in [
            "TerminalView",
            ".track_focus(",
            ".on_key_down(",
            ".on_key_up(",
            "run_command_line(",
            "send_input(",
        ] {
            assert!(
                !production.contains(forbidden),
                "detail view must not contain {forbidden}"
            );
        }
        assert!(
            production.contains("Input::new(&self.agent_session_input)"),
            "the opt-in text input widget is rendered from the agent-session input state"
        );
    }

    #[test]
    fn fork_plan_and_detail_action_share_the_gate_and_use_fork_semantics() {
        let mut claude = summary(51);
        claude.agent = "claude".into();
        claude.phase = SessionPhase::Ended;
        claude.external_id = Some("claude-1".into());
        claude.resumable = true;
        assert_eq!(
            fork_plan_for_launch(&claude, false, false, None)
                .unwrap()
                .command,
            "claude --resume claude-1 --fork-session"
        );
        let view = fork_view_with_launch(&claude, false, false, None);
        assert!(view.enabled);
        assert!(view.command.as_deref().unwrap().contains("--fork-session"));

        // Agents that only resume have no fork action.
        let mut pi = claude.clone();
        pi.agent = "pi".into();
        pi.external_id = Some("pi-1".into());
        let view = fork_view_with_launch(&pi, false, false, None);
        assert!(!view.enabled);
        assert_eq!(
            view.blocker,
            Some(AgentSessionResumeBlocker::UnsupportedFork)
        );
        assert!(view.reason.unwrap().contains("fork"));

        // Every shared gate applies to fork too.
        assert_eq!(
            fork_plan_for_launch(&claude, true, false, None),
            Err(AgentSessionResumeBlocker::RemoteWorkspace)
        );
        assert_eq!(
            fork_plan_for_launch(&claude, false, true, None),
            Err(AgentSessionResumeBlocker::RemoteOffline)
        );
        let mut running = claude.clone();
        running.phase = SessionPhase::Running;
        assert_eq!(
            fork_plan_for_launch(&running, false, false, None),
            Err(AgentSessionResumeBlocker::StillRunning)
        );
        let mut not_resumable = claude.clone();
        not_resumable.resumable = false;
        assert_eq!(
            fork_plan_for_launch(&not_resumable, false, false, None),
            Err(AgentSessionResumeBlocker::NotResumable)
        );
        let mut no_id = claude.clone();
        no_id.external_id = None;
        assert_eq!(
            fork_plan_for_launch(&no_id, false, false, None),
            Err(AgentSessionResumeBlocker::NoExternalId)
        );
        let mut qwen = claude.clone();
        qwen.agent = "qwen".into();
        qwen.external_id = Some("q-1".into());
        assert_eq!(
            fork_plan_for_launch(
                &qwen,
                false,
                false,
                Some(&["qwen".to_string(), "--no-chat-recording".to_string()])
            ),
            Err(AgentSessionResumeBlocker::NotResumable)
        );
        let mut unsupported = claude.clone();
        unsupported.agent = "aider".into();
        assert_eq!(
            fork_plan_for_launch(&unsupported, false, false, None),
            Err(AgentSessionResumeBlocker::UnsupportedAgent)
        );
        let mut bad_id = claude.clone();
        bad_id.external_id = Some("x; rm".into());
        assert_eq!(
            fork_plan_for_launch(&bad_id, false, false, None),
            Err(AgentSessionResumeBlocker::InvalidSessionId)
        );

        // The detail model exposes a separate fork view alongside resume.
        let detail = detail_view_with_launch(
            &claude,
            1_000,
            AgentSessionLogAvailability::Supported,
            false,
            false,
            false,
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            None,
            None,
        );
        assert!(detail.resume.enabled);
        assert!(detail.fork.enabled);
        assert_ne!(detail.resume.command, detail.fork.command);
    }

    #[test]
    fn controller_to_detail_view_never_requests_a_log_for_an_unfeatured_daemon() {
        let mut logs = AgentSessionLogController::default();
        let id = session_id(11);
        let now = Instant::now();
        assert!(!logs.select(id, 1, now, AgentSessionLogAvailability::Unsupported));
        let status = logs.status().clone();
        let view = timeline_view(&status, None, false);
        assert_eq!(view.notices, vec![AgentSessionTimelineNotice::Unsupported]);
        assert_eq!(logs.poll_due(now + AGENT_SESSION_LOG_DEBOUNCE), None);
    }

    fn decision_waiting_summary(n: u128, agent: &str) -> AgentSessionSummary {
        let mut s = summary(n);
        s.agent = agent.into();
        s.phase = SessionPhase::Running;
        s.status = AgentStatus::Waiting;
        s.capabilities.decision_via_hook = true;
        s.waiting = Some(WaitingSummary {
            kind: WaitingKind::Permission,
            summary: Some("Bash: cargo test".into()),
            request_id: Some("req-1".into()),
            since_ms: 1_002_000,
        });
        s
    }

    #[test]
    fn decision_view_offers_buttons_only_when_waiting_capable_and_supported() {
        let mut s = decision_waiting_summary(20, "claude");
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(view.visible && view.available);
        assert_eq!(view.blocker, None);
        assert_eq!(view.reason, None);
        assert_eq!(view.request_id.as_deref(), Some("req-1"));
        assert_eq!(view.kind, Some(WaitingKind::Permission));
        assert_eq!(view.summary.as_deref(), Some("Bash: cargo test"));

        // Capability false, unsupported agent, or unsupported kind removes the
        // buttons and keeps an explicit reason.
        s.capabilities.decision_via_hook = false;
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedCapability)
        );
        assert!(view.reason.is_some());
        s.capabilities.decision_via_hook = true;
        s.agent = "pi".into();
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedCapability)
        );
        s.agent = "codex".into();
        s.waiting.as_mut().unwrap().kind = WaitingKind::Other;
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedKind)
        );
        s.waiting.as_mut().unwrap().kind = WaitingKind::Question;
        let question = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(question.available);
        assert_eq!(question.kind, Some(WaitingKind::Question));

        // Missing/invalid request id (forgery-shaped input) is not actionable.
        for raw in [
            None,
            Some(""),
            Some("bad id"),
            Some("x".repeat(200).as_str()),
        ] {
            s.waiting.as_mut().unwrap().request_id = raw.map(str::to_string);
            let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
            assert!(view.visible && !view.available);
            assert_eq!(
                view.blocker,
                Some(AgentSessionDecisionBlocker::MissingRequestId),
                "{raw:?}"
            );
            assert!(view.reason.is_some());
        }
        s.waiting.as_mut().unwrap().request_id = Some("req-2".into());

        // Old daemon/peer, offline remote, and stale summaries hide buttons.
        let view = decision_view(&s, AgentSessionLogAvailability::Unsupported, false, None);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedServer)
        );
        let view = decision_view(&s, AgentSessionLogAvailability::Offline, false, None);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::Offline));
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, true, None);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::Offline));
        assert!(view.reason.is_some());

        // No active waiting means no decision block at all; ended waiting
        // carries the NotWaiting reason but offers no buttons.
        s.status = AgentStatus::Done;
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(!view.visible && !view.available);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::NotWaiting));
        s.waiting = None;
        let view = decision_view(&s, AgentSessionLogAvailability::Supported, false, None);
        assert!(!view.visible && !view.available);
        assert_eq!(view.blocker, None);
        assert_eq!(view.reason, None);
    }

    #[test]
    fn decision_status_messages_cover_every_state_in_four_languages() {
        use crate::core::agent_session::AgentSessionDecision;
        let statuses = [
            (
                AgentSessionDecisionStatus::Sending {
                    decision: AgentSessionDecision::Allow,
                },
                false,
            ),
            (
                AgentSessionDecisionStatus::Sent {
                    decision: AgentSessionDecision::Allow,
                },
                false,
            ),
            (
                AgentSessionDecisionStatus::Failed {
                    decision: AgentSessionDecision::Deny,
                    timed_out: false,
                    message: "boom".into(),
                },
                true,
            ),
            (
                AgentSessionDecisionStatus::Failed {
                    decision: AgentSessionDecision::Deny,
                    timed_out: true,
                    message: "timeout".into(),
                },
                true,
            ),
            (
                AgentSessionDecisionStatus::Gone {
                    decision: AgentSessionDecision::Deny,
                },
                true,
            ),
            (
                AgentSessionDecisionStatus::Resolved {
                    decision: AgentSessionDecision::Allow,
                },
                false,
            ),
        ];
        for (status, danger) in statuses {
            let (message, is_danger) = decision_status_message(&status);
            assert!(!message.is_empty());
            assert_eq!(is_danger, danger, "{status:?}");
        }
        let keys = [
            L10nKey::AgentSessionDecisionTitle,
            L10nKey::AgentSessionDecisionRequestId,
            L10nKey::AgentSessionDecisionAllow,
            L10nKey::AgentSessionDecisionDeny,
            L10nKey::AgentSessionDecisionSending,
            L10nKey::AgentSessionDecisionSent,
            L10nKey::AgentSessionDecisionFailed,
            L10nKey::AgentSessionDecisionTimedOut,
            L10nKey::AgentSessionDecisionGone,
            L10nKey::AgentSessionDecisionResolved,
            L10nKey::AgentSessionDecisionUnsupportedCapability,
            L10nKey::AgentSessionDecisionUnsupportedServer,
            L10nKey::AgentSessionDecisionOffline,
            L10nKey::AgentSessionDecisionUnsupportedKind,
            L10nKey::AgentSessionDecisionMissingRequestId,
            L10nKey::AgentSessionDecisionNotWaiting,
        ];
        for key in keys {
            assert!(L10nKey::ALL.contains(&key), "{key:?} missing from ALL");
            assert!(!t(key).is_empty(), "{key:?} rendered empty");
        }
    }
}
