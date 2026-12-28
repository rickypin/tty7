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
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use tty7_core::core::agent_session::{
    AgentSessionAction, AgentSessionActionBlocker, AgentSessionDecision, AgentSessionId,
    AgentSessionSummary, ParentRef, SessionOutcome, SessionPhase, WaitingKind,
    agent_supports_hook_decisions, normalize_agent_key, normalize_title, plan_agent_session_action,
    sanitize_single_line, validate_decision_request_id,
};
use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};
use tty7_core::core::tool_operation::ToolOperation;

use crate::core::session::WorkspaceStore;
use crate::ui::agent_session_data::{
    AgentSessionDecisionStatus, AgentSessionLogAvailability, AgentSessionLogStatus,
    CachedAgentSessionLog,
};
use crate::ui::agent_session_timeline::{AgentSessionTimelineView, timeline_view};
use crate::ui::app::Tty7App;
use crate::ui::home::compact_age;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::tab_sidebar::{
    virtual_session_elapsed_text, virtual_session_status, virtual_session_status_label,
};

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
    /// Capability and host checks passed, so the request can be answered here.
    /// What with depends on `operation`; see [`AgentSessionDecisionView::can`].
    pub available: bool,
    pub blocker: Option<AgentSessionDecisionBlocker>,
    pub reason: Option<String>,
    pub request_id: Option<String>,
    pub kind: Option<WaitingKind>,
    pub summary: Option<String>,
    /// What the request asks for. `None` when it cannot be answered here.
    pub operation: Option<OperationView>,
    pub status: Option<AgentSessionDecisionStatus>,
}

impl AgentSessionDecisionView {
    /// Allow approves the whole operation, so it takes the whole operation on
    /// the page. Deny approves nothing.
    pub(crate) fn can(&self, decision: AgentSessionDecision) -> bool {
        self.available
            && match decision {
                AgentSessionDecision::Allow => {
                    matches!(self.operation, Some(OperationView::Whole(_)))
                }
                AgentSessionDecision::Deny => true,
            }
    }
}

/// How much the page has of what a request asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OperationView {
    /// The log that carries it has not been read since the request came.
    Loading,
    Whole(ToolOperation),
    /// Not all of it: a text too long, or a daemon or a hook that does not
    /// say.
    Part(Option<ToolOperation>),
}

/// The operation behind `request_id`. One that belongs to another request is
/// as good as none.
fn operation_view(
    request_id: &str,
    revision: u64,
    log_status: &AgentSessionLogStatus,
    log: Option<&CachedAgentSessionLog>,
) -> OperationView {
    if let Some(asked) = log
        .and_then(|log| log.operation.as_ref())
        .filter(|asked| asked.request_id == request_id)
    {
        let operation = asked.operation.clone();
        return if operation.complete {
            OperationView::Whole(operation)
        } else {
            OperationView::Part(Some(operation))
        };
    }
    let read = log.is_some_and(|log| log.revision >= revision);
    if read || matches!(log_status, AgentSessionLogStatus::Failed { .. }) {
        OperationView::Part(None)
    } else {
        OperationView::Loading
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionDetailModel {
    pub id: AgentSessionId,
    pub agent: String,
    pub agent_key: String,
    pub title: String,
    /// What the session was asked to do, when the title does not say it all.
    pub task: Option<String>,
    /// How the session stands, in one word: its outcome once it has one.
    pub state: String,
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

/// The sidebar's word for the session, or what became of it when that is known.
pub(crate) fn state_label(summary: &AgentSessionSummary) -> &'static str {
    summary
        .outcome
        .filter(|_| summary.phase == SessionPhase::Ended)
        .and_then(outcome_label)
        .unwrap_or_else(|| virtual_session_status_label(virtual_session_status(summary)))
}

/// `None` when nobody said how it ended, which is no news to the reader.
pub(crate) fn outcome_label(outcome: SessionOutcome) -> Option<&'static str> {
    Some(match outcome {
        SessionOutcome::Succeeded => t(L10nKey::AgentSessionOutcomeSucceeded),
        SessionOutcome::Failed => t(L10nKey::AgentSessionOutcomeFailed),
        SessionOutcome::Cancelled => t(L10nKey::AgentSessionOutcomeCancelled),
        SessionOutcome::Unknown => return None,
    })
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

fn session_label(name: &str) -> String {
    t_fmt(
        L10nKey::AgentSessionParentSession,
        &[("id", &normalize_title(name))],
    )
}

/// What the session waits for, as a line of the header. The start of a request
/// that is answered below is not repeated here: it would be read in place of
/// the whole.
pub(crate) fn waiting_line(
    summary: &AgentSessionSummary,
    decision: &AgentSessionDecisionView,
    now_ms: u64,
) -> Option<String> {
    let waiting = summary.waiting.as_ref()?;
    let kind = waiting_kind_label(waiting.kind);
    let summary_text = waiting
        .summary
        .as_deref()
        .filter(|_| !decision.available)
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

/// Whether Allow/Deny controls can be offered for the summary, and the
/// waiting details they apply to. Buttons appear only when the session is
/// actively Waiting, the summary declares `decision_via_hook`, the agent has a
/// real decision-capable hook, and the connected daemon negotiated the
/// additive decision feature. Allow needs the whole operation in the cached
/// log on top of that.
pub(crate) fn decision_view(
    summary: &AgentSessionSummary,
    availability: AgentSessionLogAvailability,
    stale: bool,
    log_status: &AgentSessionLogStatus,
    log: Option<&CachedAgentSessionLog>,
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
            operation: None,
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
        operation: raw_request_id
            .filter(|_| blocker.is_none())
            .map(|id| operation_view(id, summary.revision, log_status, log)),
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
    let decision = decision_view(summary, availability, stale, log_status, cached_log, None);
    let waiting = waiting_line(summary, &decision, now_ms);
    let active = matches!(
        summary.phase,
        SessionPhase::Starting | SessionPhase::Running
    );
    let mut timeline = timeline_view(log_status, cached_log, stale, active);
    let title = normalize_title(&summary.title);
    let task = cached_log
        .and_then(|cached| cached.task.clone())
        .filter(|task| task.trim() != title);
    if let Some(task) = &task {
        timeline.drop_prompt(task);
    }
    // `summary.current` still names the last tool after it ended, so with a
    // log to go by only a call that is running counts as current.
    let current = match timeline.running_tool() {
        Some(row) => Some(match row.tool.as_ref() {
            Some(tool) if tool.purpose.is_some() => tool.purpose.clone().unwrap_or_default(),
            Some(tool) if !tool.line.is_empty() => tool.line.clone(),
            _ => row.heading.clone(),
        }),
        None if timeline.rows.is_empty() => summary
            .current
            .as_deref()
            .map(|s| sanitize_single_line(s, HEADER_TEXT_BYTES))
            .filter(|s| !s.is_empty()),
        None => None,
    };
    AgentSessionDetailModel {
        id: summary.id,
        agent: agent_display_name(&agent_key),
        agent_key,
        title,
        task,
        state: state_label(summary).to_string(),
        duration: virtual_session_elapsed_text(summary, now_ms),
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
        timeline,
        dismiss: AgentSessionDismissView {
            enabled: dismiss_reason.is_none(),
            reason: dismiss_reason,
        },
        resume,
        fork,
        decision,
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let danger = theme.danger;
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
        model.decision = decision_view(
            &summary,
            decision_availability,
            stale,
            &log_status,
            cached.as_ref(),
            decision_status,
        );
        model.waiting = waiting_line(&summary, &model.decision, now_ms);
        // A subagent launched by another is under a row with a name of its own.
        if let Some(ParentRef::Session { id: parent }) = &summary.parent
            && let Some(parent) =
                WorkspaceStore::agent_session_in_mirror(cx, self.workspace, *parent)
        {
            model.parent.label = session_label(&parent.title);
        }

        let status = virtual_session_status(&summary);
        let details_open = self.agent_session_detail_ui.details_open;

        // One line for what it is, one for how it stands and what can be done
        // about it. The rest is behind "Details".
        let mut header = v_flex()
            .id("agent-session-header")
            .min_h_0()
            .overflow_y_scroll()
            .gap_2()
            .child(
                div()
                    .debug_selector(|| "agent-session-title".into())
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_size(rems(1.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(foreground)
                    .child(model.title.clone()),
            )
            .children(
                model
                    .task
                    .clone()
                    .map(|task| self.render_agent_session_task(id, task, cx)),
            );
        let meta = h_flex()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(muted)
            .child(
                h_flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .size(px(6.))
                            .rounded_full()
                            .bg(gpui::rgb(status.dot_rgb())),
                    )
                    .child(div().text_color(foreground).child(model.state.clone())),
            )
            .child("·")
            .child(
                div()
                    .font_features(crate::ui::diff_overlay::tabular())
                    .child(model.duration.clone()),
            )
            .child("·")
            .child(model.agent.clone());

        // Only what can be done now. An action that cannot is under "Details"
        // with the reason.
        let mut actions = h_flex().flex_wrap().items_center().gap_2();
        if model.parent.available {
            actions = actions.child(
                action_button(
                    "agent-session-go-parent",
                    t(L10nKey::AgentSessionActionGoToParent).to_string(),
                    true,
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.go_to_agent_session_parent_by_id(id, window, cx);
                })),
            );
        }
        if model.resume.enabled {
            actions = actions.child(
                action_button(
                    "agent-session-resume",
                    t(L10nKey::AgentSessionActionContinue).to_string(),
                    true,
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.resume_agent_session_by_id(id, window, cx);
                })),
            );
        }
        if model.fork.enabled {
            actions = actions.child(
                action_button(
                    "agent-session-fork",
                    t(L10nKey::AgentSessionActionFork).to_string(),
                    true,
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.fork_agent_session_by_id(id, window, cx);
                })),
            );
        }
        if model.dismiss.enabled {
            actions = actions.child(
                action_button(
                    "agent-session-dismiss",
                    t(L10nKey::AgentSessionActionDismiss).to_string(),
                    true,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.dismiss_agent_session(id, cx);
                })),
            );
        }
        actions = actions.child(
            action_button(
                "agent-session-details-toggle",
                t(L10nKey::AgentSessionDetails).to_string(),
                true,
                cx,
            )
            .debug_selector(|| "agent-session-details-toggle".into())
            .role(gpui::Role::Button)
            .aria_expanded(details_open)
            .gap(px(4.))
            .child(
                Icon::new(if details_open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(10.)),
            )
            .on_click(cx.listener(|this, _, _window, cx| {
                let ui = &mut this.agent_session_detail_ui;
                ui.details_open = !ui.details_open;
                cx.notify();
            })),
        );
        header = header.child(
            h_flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(meta)
                .child(actions),
        );
        if let Some(waiting) = model.waiting.clone() {
            header = header.child(
                div()
                    .text_sm()
                    .text_color(gpui::rgb(0xF59E0B))
                    .child(waiting),
            );
        }
        // The rest of the page gives way to the question and its buttons.
        let decision = model
            .decision
            .visible
            .then(|| self.render_agent_session_decision(id, &model.decision, window, cx));
        let mut below = Vec::new();
        if let Some(current) = model.current.clone() {
            below.push(
                h_flex()
                    .debug_selector(|| "agent-session-current".into())
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .flex_none()
                            .text_color(muted)
                            .child(t(L10nKey::AgentSessionCurrent)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(foreground)
                            .child(current),
                    )
                    .into_any_element(),
            );
        }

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
                let color = if status.danger { danger } else { muted };
                input_panel = input_panel.child(
                    div()
                        .id("agent-session-input-status")
                        .text_xs()
                        .text_color(color)
                        .child(status.text),
                );
            }
            below.push(input_panel.into_any_element());
        }

        if details_open {
            below.push(self.render_agent_session_facts(
                &model,
                input_view.notice.clone().filter(|_| !input_view.visible),
                cx,
            ));
        }

        v_flex()
            .id("agent-session-detail")
            .size_full()
            .bg(crate::ui::theme::workspace_surface_color(cx))
            .text_color(foreground)
            .p(px(24.))
            .gap_4()
            .child(
                v_flex()
                    .min_h_0()
                    .gap_2()
                    .child(header)
                    .children(decision)
                    .when(!below.is_empty(), |page| {
                        page.child(
                            v_flex()
                                .id("agent-session-below")
                                .min_h_0()
                                .overflow_y_scroll()
                                .gap_2()
                                .children(below),
                        )
                    }),
            )
            .child(self.render_agent_session_timeline(id, &model.timeline, now_ms, cx))
            .into_any_element()
    }

    /// What the agent waits for a yes to, and the buttons to answer it with.
    fn render_agent_session_decision(
        &self,
        id: AgentSessionId,
        decision: &AgentSessionDecisionView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let danger = theme.danger;
        let operation = match &decision.operation {
            Some(OperationView::Whole(operation) | OperationView::Part(Some(operation))) => {
                Some(operation)
            }
            _ => None,
        };
        let note = |text: String, color| div().text_xs().text_color(color).child(text);
        let mut block = v_flex()
            .id("agent-session-decision")
            .debug_selector(|| "agent-session-decision".into())
            .flex_none()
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
            // The summary is only the start of what is shown whole below.
            let summary = decision.summary.clone().filter(|_| operation.is_none());
            block = block.child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(foreground)
                    .child(
                        div()
                            .flex_none()
                            .child(waiting_kind_label(kind).to_string()),
                    )
                    .when_some(summary, |row, summary| {
                        row.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(muted)
                                .child(summary),
                        )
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
        if let Some(operation) = operation {
            let request_id = decision.request_id.as_deref().unwrap_or_default();
            block = block.child(render_operation(request_id, operation, window, cx));
        }
        if let Some(status) = decision.status.as_ref() {
            let (message, failed) = decision_status_message(status);
            block = block.child(note(message, if failed { danger } else { muted }));
        }
        match &decision.operation {
            Some(OperationView::Loading) => {
                let text = t(L10nKey::AgentSessionDecisionLoading).to_string();
                block = block.child(note(text, muted));
            }
            Some(OperationView::Part(_)) => {
                let text = t(L10nKey::AgentSessionDecisionIncomplete).to_string();
                block = block.child(note(text, danger));
            }
            Some(OperationView::Whole(_)) | None => {}
        }
        if decision.available {
            let answered = decision.status.as_ref().is_some_and(|status| {
                matches!(
                    status,
                    AgentSessionDecisionStatus::Sending { .. }
                        | AgentSessionDecisionStatus::Sent { .. }
                        | AgentSessionDecisionStatus::Gone { .. }
                        | AgentSessionDecisionStatus::Resolved { .. }
                )
            });
            let request_id = decision.request_id.clone().unwrap_or_default();
            let button = |button_id, label, reply| {
                let enabled = !answered && decision.can(reply);
                let request_id = request_id.clone();
                action_button(button_id, t(label).to_string(), enabled, cx)
                    .debug_selector(move || button_id.into())
                    .when(enabled, |button| {
                        button.on_click(cx.listener(move |this, _, _window, cx| {
                            this.decide_agent_session(id, request_id.clone(), reply, cx);
                        }))
                    })
            };
            // Allow keeps its place when it does nothing: a request can become
            // one it answers at any moment, and it must not turn up under a
            // click meant for Deny.
            let allow = button(
                "agent-session-decision-allow",
                L10nKey::AgentSessionDecisionAllow,
                AgentSessionDecision::Allow,
            );
            let deny = button(
                "agent-session-decision-deny",
                L10nKey::AgentSessionDecisionDeny,
                AgentSessionDecision::Deny,
            );
            block = block.child(h_flex().items_center().gap_2().child(allow).child(deny));
        } else if let Some(reason) = decision.reason.clone() {
            block = block.child(note(reason, muted));
        }
        block.into_any_element()
    }

    /// What the session was asked to do: how it begins, or the whole of it in a
    /// box that scrolls, so that a long task leaves room for the timeline.
    fn render_agent_session_task(
        &self,
        id: AgentSessionId,
        task: String,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let open = self.agent_session_detail_ui.is_task_open(id);
        let first_line = task
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_string();
        v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .child(
                h_flex()
                    .id("agent-session-task")
                    .debug_selector(|| "agent-session-task".into())
                    .role(gpui::Role::Button)
                    .aria_label(gpui::SharedString::from(t(L10nKey::AgentSessionTask)))
                    .aria_expanded(open)
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap(px(4.))
                    .text_xs()
                    .text_color(muted)
                    .cursor_pointer()
                    .child(
                        Icon::new(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(10.)),
                    )
                    .child(div().flex_none().child(t(L10nKey::AgentSessionTask)))
                    .when(!open, |line| {
                        line.child(div().flex_1().min_w_0().truncate().child(first_line))
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.agent_session_detail_ui.toggle_task(id);
                        cx.notify();
                    })),
            )
            .when(open, |block| {
                block.child(
                    div()
                        .id("agent-session-task-text")
                        .debug_selector(|| "agent-session-task-text".into())
                        .w_full()
                        .min_w_0()
                        .max_h(rems(16.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(crate::ui::rounding::ROW_RADIUS)
                        .bg(theme.secondary.opacity(0.35))
                        .text_sm()
                        .whitespace_normal()
                        .child(task),
                )
            })
            .into_any_element()
    }

    /// Where the session runs, what it is called elsewhere, and why an action
    /// is not on offer.
    fn render_agent_session_facts(
        &self,
        model: &AgentSessionDetailModel,
        input_notice: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let line = |label, value| header_line(label, value, false, muted, foreground);
        let mut facts = v_flex()
            .id("agent-session-facts")
            .debug_selector(|| "agent-session-facts".into())
            .w_full()
            .min_w_0()
            .gap_1()
            .p_2()
            .rounded(crate::ui::rounding::ROW_RADIUS)
            .bg(theme.secondary.opacity(0.35))
            .child(line(
                t(L10nKey::AgentSessionParent),
                match &model.parent.reason {
                    Some(reason) => format!("{} · {reason}", model.parent.label),
                    None => model.parent.label.clone(),
                },
            ));
        if let Some(cwd) = model.cwd.clone() {
            facts = facts.child(line(t(L10nKey::AgentSessionCwd), cwd));
        }
        // Nearly always the same directory; saying it twice says nothing.
        if let Some(project) = model.project_root.clone()
            && model.cwd.as_ref() != Some(&project)
        {
            facts = facts.child(line(t(L10nKey::AgentSessionProject), project));
        }
        for (button, label, value) in [
            (
                "agent-session-copy-external",
                L10nKey::AgentSessionExternalId,
                model.external_id.clone(),
            ),
            (
                "agent-session-copy-external-sub",
                L10nKey::AgentSessionExternalSubId,
                model.external_sub_id.clone(),
            ),
        ] {
            let Some(value) = value else { continue };
            let copy_text = value.clone();
            facts = facts.child(header_line(t(label), value, true, muted, foreground).child(
                action_button(button, t(L10nKey::CmdCopy).to_string(), true, cx).on_click(
                    cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_text.clone()));
                    }),
                ),
            ));
        }
        facts = facts
            .child(line(
                t(L10nKey::AgentSessionResumable),
                t(if model.resumable {
                    L10nKey::AgentSessionResumableYes
                } else {
                    L10nKey::AgentSessionResumableNo
                })
                .to_string(),
            ))
            .child(line(
                t(L10nKey::AgentSessionCapabilities),
                model.capabilities.clone(),
            ));
        for (action, reason) in [
            (L10nKey::AgentSessionActionContinue, &model.resume.reason),
            (L10nKey::AgentSessionActionFork, &model.fork.reason),
            (L10nKey::AgentSessionActionDismiss, &model.dismiss.reason),
        ] {
            if let Some(reason) = reason.clone() {
                facts = facts.child(line(t(action), reason));
            }
        }
        if let Some(notice) = input_notice {
            facts = facts.child(
                div()
                    .id("agent-session-input-unavailable")
                    .text_xs()
                    .text_color(muted)
                    .child(notice),
            );
        }
        facts.into_any_element()
    }
}

/// Text with every tab as something that spaces are not: what looks like one
/// argument can be two, or a line of a makefile no recipe.
fn show_tabs(text: &str) -> String {
    text.replace('\t', "→   ")
}

/// The operation in a frame of its own, so that none of its text passes for a
/// part of the page, and never so high that the buttons leave the window. The
/// bar stays: a line that is out of sight has to be known to be there.
fn render_operation(
    request_id: &str,
    operation: &ToolOperation,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Its own for each request, or the next one opens where this one was left.
    let key = format!("agent-session-operation-{request_id}");
    let scroll = window
        .use_keyed_state(key, cx, |_, _| gpui::ScrollHandle::new())
        .read(cx)
        .clone();
    let theme = cx.theme();
    let most = rems(16.)
        .to_pixels(window.rem_size())
        .min(window.viewport_size().height * 0.3);
    v_flex()
        .debug_selector(|| "agent-session-operation".into())
        .w_full()
        .min_w_0()
        .rounded(crate::ui::rounding::ROW_RADIUS)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .font_family(theme.mono_font_family.clone())
        .text_xs()
        .text_color(theme.foreground)
        .child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .text_color(theme.muted_foreground)
                .child(operation.tool.clone()),
        )
        .child(
            div()
                .relative()
                .child(
                    div()
                        .id("agent-session-operation-text")
                        .debug_selector(|| "agent-session-operation-text".into())
                        .w_full()
                        .max_h(most)
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .p_2()
                        .whitespace_normal()
                        .child(
                            div()
                                .debug_selector(|| "agent-session-operation-lines".into())
                                .child(show_tabs(&operation.text)),
                        ),
                )
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&scroll)
                            .id("agent-session-operation-bar")
                            .scrollbar_show(ScrollbarShow::Always),
                    ),
                ),
        )
        .into_any_element()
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

pub(crate) fn action_button(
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
    use crate::ui::agent_session_timeline::AgentSessionTimelineNotice;
    use crate::ui::tab_sidebar::virtual_session_group_key;
    use std::time::Instant;
    use tty7_core::core::agent_session::{
        ReportedBy, SessionCapabilities, SessionGroup, WaitingSummary,
    };
    use tty7_core::core::session::WorkspaceId;
    use tty7_core::daemon::control::RequestedOperation;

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
        assert_eq!(model.state, "Failed", "one word, and the outcome wins");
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
    fn the_page_shows_the_task_once_and_not_when_it_is_the_title() {
        use tty7_core::core::agent_session::{AgentSessionEventKind, AgentSessionLogEntry};
        let mut session = summary(9);
        session.title = "Check the parser".into();
        let page = |task: &str, prompts: &[&str]| {
            let entries = prompts
                .iter()
                .enumerate()
                .map(|(at, text)| AgentSessionLogEntry {
                    seq: at as u64,
                    at_ms: at as u64,
                    event: AgentSessionEventKind::Prompt {
                        text: (*text).into(),
                    },
                })
                .collect();
            let mut log = CachedAgentSessionLog::from_parts(session.id, 1, entries, false);
            log.task = Some(task.into());
            let model = detail_view(
                &session,
                2_000_000,
                AgentSessionLogAvailability::Supported,
                false,
                false,
                false,
                &AgentSessionLogStatus::Idle,
                Some(&log),
            );
            let shown: Vec<_> = model
                .timeline
                .rows
                .into_iter()
                .map(|row| row.body)
                .collect();
            (model.task, shown)
        };
        let shown = |texts: &[&str]| {
            texts
                .iter()
                .map(|text| text.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            page("Read it\nall", &["Read it\nall", "go on"]),
            (Some("Read it\nall".into()), shown(&["go on"]))
        );
        assert_eq!(
            page("Check the parser", &["Check the parser"]),
            (None, shown(&["Check the parser"]))
        );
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
    fn detail_view_has_no_terminal_or_keyboard_injection_code() {
        let header = include_str!("agent_session.rs");
        let timeline = include_str!("agent_session_timeline.rs");
        let production = [header, timeline]
            .map(|source| source.split("#[cfg(test)]").next().unwrap())
            .concat();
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
        let view = timeline_view(&status, None, false, true);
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

    /// The log as read since `s` began to wait, with what it waits for.
    fn asked(s: &AgentSessionSummary, complete: bool) -> CachedAgentSessionLog {
        let mut log = CachedAgentSessionLog::from_parts(s.id, s.revision, Vec::new(), false);
        log.operation = Some(RequestedOperation {
            request_id: s.waiting.as_ref().unwrap().request_id.clone().unwrap(),
            operation: ToolOperation {
                tool: "Bash".into(),
                text: "cargo test".into(),
                complete,
            },
        });
        log
    }

    fn ready(log: &CachedAgentSessionLog) -> AgentSessionLogStatus {
        AgentSessionLogStatus::Ready {
            revision: log.revision,
            truncated: false,
        }
    }

    #[test]
    fn decision_view_offers_buttons_only_when_waiting_capable_and_supported() {
        let mut s = decision_waiting_summary(20, "claude");
        let log = asked(&s, true);
        let view_of = |s: &AgentSessionSummary, availability, stale| {
            decision_view(s, availability, stale, &ready(&log), Some(&log), None)
        };
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert!(view.visible && view.available);
        assert!(view.can(AgentSessionDecision::Allow) && view.can(AgentSessionDecision::Deny));
        assert_eq!(view.blocker, None);
        assert_eq!(view.reason, None);
        assert_eq!(view.request_id.as_deref(), Some("req-1"));
        assert_eq!(view.kind, Some(WaitingKind::Permission));
        assert_eq!(view.summary.as_deref(), Some("Bash: cargo test"));
        let named = |s: &AgentSessionSummary, view: &AgentSessionDecisionView| {
            waiting_line(s, view, 1_002_000)
                .unwrap()
                .contains("cargo test")
        };
        assert!(!named(&s, &view), "the request is shown with its buttons");

        // Capability false, unsupported agent, or unsupported kind removes the
        // buttons and keeps an explicit reason.
        s.capabilities.decision_via_hook = false;
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedCapability)
        );
        assert!(view.reason.is_some());
        assert_eq!(view.operation, None);
        assert!(!view.can(AgentSessionDecision::Allow) && !view.can(AgentSessionDecision::Deny));
        assert!(named(&s, &view), "nothing else would show the request");
        s.capabilities.decision_via_hook = true;
        s.agent = "pi".into();
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedCapability)
        );
        s.agent = "codex".into();
        s.waiting.as_mut().unwrap().kind = WaitingKind::Other;
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedKind)
        );
        s.waiting.as_mut().unwrap().kind = WaitingKind::Question;
        let question = view_of(&s, AgentSessionLogAvailability::Supported, false);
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
            let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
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
        let view = view_of(&s, AgentSessionLogAvailability::Unsupported, false);
        assert!(view.visible && !view.available);
        assert_eq!(
            view.blocker,
            Some(AgentSessionDecisionBlocker::UnsupportedServer)
        );
        let view = view_of(&s, AgentSessionLogAvailability::Offline, false);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::Offline));
        let view = view_of(&s, AgentSessionLogAvailability::Supported, true);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::Offline));
        assert!(view.reason.is_some());

        // No active waiting means no decision block at all; ended waiting
        // carries the NotWaiting reason but offers no buttons.
        s.status = AgentStatus::Done;
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert!(!view.visible && !view.available);
        assert_eq!(view.blocker, Some(AgentSessionDecisionBlocker::NotWaiting));
        s.waiting = None;
        let view = view_of(&s, AgentSessionLogAvailability::Supported, false);
        assert!(!view.visible && !view.available);
        assert_eq!(view.blocker, None);
        assert_eq!(view.reason, None);
    }

    /// Allow is there when all that it approves is on the page, and for the
    /// request it was asked with. Everything else can only be denied.
    #[test]
    fn allow_takes_the_whole_operation_of_this_very_request() {
        let s = decision_waiting_summary(21, "claude");
        let view_of = |status: &AgentSessionLogStatus, log: Option<&CachedAgentSessionLog>| {
            let view = decision_view(
                &s,
                AgentSessionLogAvailability::Supported,
                false,
                status,
                log,
                None,
            );
            assert!(view.can(AgentSessionDecision::Deny));
            (view.can(AgentSessionDecision::Allow), view.operation)
        };
        let whole = asked(&s, true);
        let operation = whole.operation.clone().unwrap().operation;
        assert_eq!(
            view_of(&ready(&whole), Some(&whole)),
            (true, Some(OperationView::Whole(operation.clone())))
        );

        let cut = asked(&s, false);
        let part = ToolOperation {
            complete: false,
            ..operation
        };
        assert_eq!(
            view_of(&ready(&cut), Some(&cut)),
            (false, Some(OperationView::Part(Some(part))))
        );

        // A daemon or a hook from before there was anything to say.
        let mut silent = whole.clone();
        silent.operation = None;
        let nothing = (false, Some(OperationView::Part(None)));
        assert_eq!(view_of(&ready(&silent), Some(&silent)), nothing);

        // What was asked before is not what is asked now.
        let mut other = whole.clone();
        other.operation.as_mut().unwrap().request_id = "req-0".into();
        assert_eq!(view_of(&ready(&other), Some(&other)), nothing);
        other.revision = s.revision - 1;
        let loading = (false, Some(OperationView::Loading));
        assert_eq!(view_of(&ready(&other), Some(&other)), loading);
        assert_eq!(view_of(&AgentSessionLogStatus::Idle, None), loading);
        let failed = AgentSessionLogStatus::Failed {
            revision: s.revision,
            message: "boom".into(),
        };
        assert_eq!(view_of(&failed, None), nothing);
    }

    #[test]
    fn a_tab_does_not_pass_for_spaces() {
        assert_eq!(
            show_tabs("all:\n\trm a\tb    c"),
            "all:\n→   rm a→   b    c"
        );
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
            L10nKey::AgentSessionDecisionLoading,
            L10nKey::AgentSessionDecisionIncomplete,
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
