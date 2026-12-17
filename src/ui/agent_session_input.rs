//! GUI-side state for the optional virtual-session text input channel.
//!
//! The view model only shows an input box when the session summary advertises
//! `input_channel` and the local daemon negotiated the input feature. Remote
//! workspaces hide input because sensitive text is never synced or forwarded
//! across a peer/mobile boundary. A daemon acknowledgement means "queued";
//! an ack from the host means "accepted", never "completed".

use gpui::{Context, Window};
use tty7_core::core::agent_input::{
    AgentSessionInputAck, AgentSessionInputState, AgentSessionInputStatusReply,
    MAX_AGENT_SESSION_INPUT_ITEM_BYTES,
};
use tty7_core::core::agent_session::{AgentSessionId, AgentSessionSummary, SessionPhase};

use crate::core::session::WorkspaceStore;
use crate::ui::app::{MainSelection, Tty7App};
use crate::ui::i18n::{L10nKey, t, t_fmt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionInputAvailability {
    Available,
    NoCapability,
    Unsupported,
    RemoteWorkspace,
    Offline,
    Inactive,
}

impl AgentSessionInputAvailability {
    pub(crate) fn reason(self) -> Option<String> {
        let key = match self {
            Self::Available => return None,
            Self::NoCapability => L10nKey::AgentSessionInputNoCapability,
            Self::Unsupported => L10nKey::AgentSessionInputUnsupported,
            Self::RemoteWorkspace => L10nKey::AgentSessionInputRemote,
            Self::Offline => L10nKey::AgentSessionInputOffline,
            Self::Inactive => L10nKey::AgentSessionInputInactive,
        };
        Some(t(key).to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionInputPhase {
    Idle,
    Sending,
    Queued {
        message_id: String,
        expires_at_ms: u64,
    },
    Accepted {
        message_id: String,
        acked_at_ms: Option<u64>,
    },
    Expired {
        message_id: String,
    },
    Timeout {
        message_id: String,
    },
    Failed {
        message: String,
    },
    Unknown {
        message_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionInputStatusView {
    pub text: String,
    pub danger: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionInputView {
    pub availability: AgentSessionInputAvailability,
    pub visible: bool,
    pub enabled: bool,
    pub notice: Option<String>,
    pub placeholder: String,
    pub send_label: String,
    pub status: Option<AgentSessionInputStatusView>,
}

/// Submission/status state for the selected virtual session. Only one message
/// is tracked at a time; the user can submit another after acceptance, expiry,
/// failure or timeout. No raw input text is stored here.
#[derive(Clone, Debug)]
pub(crate) struct AgentSessionInputUiState {
    session_id: Option<AgentSessionId>,
    operation: u64,
    phase: AgentSessionInputPhase,
    status_attempts: u8,
    status_message_id: Option<String>,
}

impl Default for AgentSessionInputUiState {
    fn default() -> Self {
        Self {
            session_id: None,
            operation: 0,
            phase: AgentSessionInputPhase::Idle,
            status_attempts: 0,
            status_message_id: None,
        }
    }
}

/// How many transient status-query failures are retried before surfacing one.
pub(crate) const AGENT_SESSION_INPUT_STATUS_RETRIES: u8 = 3;
/// GUI polling cadence while a queued message awaits host acceptance.
pub(crate) const AGENT_SESSION_INPUT_STATUS_POLL_MS: u64 = 500;
/// Extra time past the item's expiry before the UI gives up waiting.
pub(crate) const AGENT_SESSION_INPUT_EXPIRY_GRACE_MS: u64 = 2_000;

impl AgentSessionInputUiState {
    pub(crate) fn session_id(&self) -> Option<AgentSessionId> {
        self.session_id
    }

    pub(crate) fn phase(&self) -> &AgentSessionInputPhase {
        &self.phase
    }

    pub(crate) fn reset(&mut self) {
        self.session_id = None;
        self.operation = self.operation.wrapping_add(1);
        self.phase = AgentSessionInputPhase::Idle;
        self.status_attempts = 0;
        self.status_message_id = None;
    }

    /// Keep state only while the same session stays selected; changing
    /// selection cancels any in-flight status tracking.
    pub(crate) fn select(&mut self, id: AgentSessionId) {
        if self.session_id != Some(id) {
            self.session_id = Some(id);
            self.operation = self.operation.wrapping_add(1);
            self.phase = AgentSessionInputPhase::Idle;
            self.status_attempts = 0;
            self.status_message_id = None;
        }
    }

    pub(crate) fn can_send(&self) -> bool {
        !matches!(
            self.phase,
            AgentSessionInputPhase::Sending | AgentSessionInputPhase::Queued { .. }
        )
    }

    pub(crate) fn begin_send(&mut self, id: AgentSessionId) -> u64 {
        self.session_id = Some(id);
        self.operation = self.operation.wrapping_add(1);
        self.phase = AgentSessionInputPhase::Sending;
        self.status_attempts = 0;
        self.status_message_id = None;
        self.operation
    }

    pub(crate) fn is_current(&self, id: AgentSessionId, operation: u64) -> bool {
        self.session_id == Some(id) && self.operation == operation
    }

    pub(crate) fn set_failed(
        &mut self,
        id: AgentSessionId,
        operation: u64,
        message: String,
    ) -> bool {
        if !self.is_current(id, operation) {
            return false;
        }
        self.phase = AgentSessionInputPhase::Failed { message };
        self.status_message_id = None;
        true
    }

    pub(crate) fn send_failed(&mut self, id: AgentSessionId, operation: u64, error: &str) -> bool {
        let error = sanitize_error(error);
        self.set_failed(
            id,
            operation,
            t_fmt(L10nKey::AgentSessionInputError, &[("error", &error)]),
        )
    }

    pub(crate) fn send_succeeded(
        &mut self,
        id: AgentSessionId,
        operation: u64,
        ack: &AgentSessionInputAck,
    ) -> bool {
        if !self.is_current(id, operation) {
            return false;
        }
        self.phase = AgentSessionInputPhase::Queued {
            message_id: ack.message_id.clone(),
            expires_at_ms: ack.expires_at_ms,
        };
        self.status_message_id = Some(ack.message_id.clone());
        self.status_attempts = 0;
        true
    }

    /// Apply a status reply. Returns true when the caller should schedule
    /// another poll (only while the item is still queued and not expired).
    pub(crate) fn status_succeeded(
        &mut self,
        id: AgentSessionId,
        operation: u64,
        now_ms: u64,
        reply: &AgentSessionInputStatusReply,
    ) -> bool {
        if !self.is_current(id, operation) {
            return false;
        }
        if self.status_message_id.as_deref() != Some(reply.message_id.as_str()) {
            return false;
        }
        self.status_attempts = 0;
        match reply.state {
            AgentSessionInputState::Queued => {
                let expires = reply.expires_at_ms.unwrap_or(0);
                self.phase = AgentSessionInputPhase::Queued {
                    message_id: reply.message_id.clone(),
                    expires_at_ms: expires,
                };
                if now_ms >= expires.saturating_add(AGENT_SESSION_INPUT_EXPIRY_GRACE_MS) {
                    self.phase = AgentSessionInputPhase::Timeout {
                        message_id: reply.message_id.clone(),
                    };
                    self.status_message_id = None;
                    false
                } else {
                    true
                }
            }
            AgentSessionInputState::Accepted => {
                self.phase = AgentSessionInputPhase::Accepted {
                    message_id: reply.message_id.clone(),
                    acked_at_ms: reply.acked_at_ms,
                };
                self.status_message_id = None;
                false
            }
            AgentSessionInputState::Expired => {
                self.phase = AgentSessionInputPhase::Expired {
                    message_id: reply.message_id.clone(),
                };
                self.status_message_id = None;
                false
            }
            AgentSessionInputState::Unknown => {
                self.phase = AgentSessionInputPhase::Unknown {
                    message_id: reply.message_id.clone(),
                };
                self.status_message_id = None;
                false
            }
        }
    }

    /// Returns true when a transient status-query failure should be retried.
    pub(crate) fn status_failed(
        &mut self,
        id: AgentSessionId,
        operation: u64,
        error: &str,
    ) -> bool {
        if !self.is_current(id, operation) || self.status_message_id.is_none() {
            return false;
        }
        self.status_attempts = self.status_attempts.saturating_add(1);
        if self.status_attempts < AGENT_SESSION_INPUT_STATUS_RETRIES {
            return true;
        }
        let error = sanitize_error(error);
        self.phase = AgentSessionInputPhase::Failed {
            message: t_fmt(L10nKey::AgentSessionInputStatusError, &[("error", &error)]),
        };
        self.status_message_id = None;
        false
    }

    pub(crate) fn mark_timed_out(&mut self, id: AgentSessionId, operation: u64) -> bool {
        if !self.is_current(id, operation) {
            return false;
        }
        let Some(message_id) = self.status_message_id.clone() else {
            return false;
        };
        self.phase = AgentSessionInputPhase::Timeout { message_id };
        self.status_message_id = None;
        true
    }

    pub(crate) fn pending_status_message_id(&self) -> Option<&str> {
        self.status_message_id.as_deref()
    }
}

fn sanitize_error(error: &str) -> String {
    let single = error
        .chars()
        .take(512)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    if single.trim().is_empty() {
        "unknown error".to_string()
    } else {
        single
    }
}

pub(crate) fn availability(
    summary: &AgentSessionSummary,
    input_feature_supported: bool,
    remote_workspace: bool,
    offline: bool,
) -> AgentSessionInputAvailability {
    if !matches!(
        summary.phase,
        SessionPhase::Starting | SessionPhase::Running
    ) {
        return AgentSessionInputAvailability::Inactive;
    }
    if !summary.capabilities.input_channel {
        return AgentSessionInputAvailability::NoCapability;
    }
    if remote_workspace {
        return AgentSessionInputAvailability::RemoteWorkspace;
    }
    if offline {
        return AgentSessionInputAvailability::Offline;
    }
    if !input_feature_supported {
        return AgentSessionInputAvailability::Unsupported;
    }
    AgentSessionInputAvailability::Available
}

pub(crate) fn view(
    summary: &AgentSessionSummary,
    input_feature_supported: bool,
    remote_workspace: bool,
    offline: bool,
    ui: &AgentSessionInputUiState,
) -> AgentSessionInputView {
    let availability = availability(summary, input_feature_supported, remote_workspace, offline);
    let visible = availability == AgentSessionInputAvailability::Available;
    let enabled = visible && ui.can_send();
    let notice = if visible {
        Some(t(L10nKey::AgentSessionInputNotice).to_string())
    } else {
        availability.reason()
    };
    let status = if !visible || ui.session_id() != Some(summary.id) {
        None
    } else {
        phase_status(&ui.phase)
    };
    AgentSessionInputView {
        availability,
        visible,
        enabled,
        notice,
        placeholder: t(L10nKey::AgentSessionInputPlaceholder).to_string(),
        send_label: t(L10nKey::AgentSessionInputSend).to_string(),
        status,
    }
}

fn phase_status(phase: &AgentSessionInputPhase) -> Option<AgentSessionInputStatusView> {
    let (text, danger) = match phase {
        AgentSessionInputPhase::Idle => return None,
        AgentSessionInputPhase::Sending => {
            (t(L10nKey::AgentSessionInputSending).to_string(), false)
        }
        AgentSessionInputPhase::Queued { .. } => {
            (t(L10nKey::AgentSessionInputQueued).to_string(), false)
        }
        AgentSessionInputPhase::Accepted { .. } => {
            (t(L10nKey::AgentSessionInputAccepted).to_string(), false)
        }
        AgentSessionInputPhase::Expired { .. } => {
            (t(L10nKey::AgentSessionInputExpired).to_string(), true)
        }
        AgentSessionInputPhase::Timeout { .. } => {
            (t(L10nKey::AgentSessionInputTimeout).to_string(), true)
        }
        AgentSessionInputPhase::Unknown { .. } => {
            (t(L10nKey::AgentSessionInputStatusUnknown).to_string(), true)
        }
        AgentSessionInputPhase::Failed { message } => (message.clone(), true),
    };
    Some(AgentSessionInputStatusView { text, danger })
}

/// Maximum input bytes the UI lets the user submit before the daemon rejects
/// it; the UI shows the same clear limit message and never truncates.
pub(crate) const MAX_INPUT_BYTES: usize = MAX_AGENT_SESSION_INPUT_ITEM_BYTES;

impl Tty7App {
    pub(crate) fn agent_session_input_availability(
        &self,
        summary: &AgentSessionSummary,
        cx: &gpui::App,
    ) -> AgentSessionInputAvailability {
        let feature_supported =
            crate::ui::tree_sync::supports_agent_session_input_on(cx, self.workspace);
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let offline = self.agent_sessions_stale(cx)
            || matches!(
                self.remote_status(cx),
                Some(status)
                    if status != crate::ui::remote_workspace::RemoteStatus::Attached
            );
        availability(summary, feature_supported, remote, offline)
    }

    /// Queue the current draft through the local daemon. Never called for a
    /// session without the capability/feature, and never moves keyboard focus.
    pub(crate) fn submit_agent_session_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let MainSelection::AgentSession(id) = self.main_selection else {
            return;
        };
        let Some(summary) = WorkspaceStore::agent_session_in_mirror(cx, self.workspace, id) else {
            return;
        };
        if self.agent_session_input_availability(&summary, cx)
            != AgentSessionInputAvailability::Available
            || !self.agent_session_input_ui.can_send()
        {
            return;
        }
        let text = self.agent_session_input.read(cx).value().to_string();
        let host_id = WorkspaceStore::host_of(cx, self.workspace);
        let Some(host) = crate::ui::host_registry::HostRegistry::get(cx, host_id) else {
            return;
        };
        self.agent_session_input_ui.select(id);
        let operation = self.agent_session_input_ui.begin_send(id);
        if text.is_empty() {
            self.agent_session_input_ui.set_failed(
                id,
                operation,
                t(L10nKey::AgentSessionInputEmpty).to_string(),
            );
            cx.notify();
            return;
        }
        if text.len() > MAX_INPUT_BYTES {
            self.agent_session_input_ui.set_failed(
                id,
                operation,
                t_fmt(
                    L10nKey::AgentSessionInputTooLong,
                    &[("max", &MAX_INPUT_BYTES.to_string())],
                ),
            );
            cx.notify();
            return;
        }
        cx.notify();
        crate::ui::host_ops::HostOps::run_in(
            host,
            window,
            cx,
            move |host| host.agent_session_input(id, text),
            move |app, result, window, cx| {
                match result {
                    Ok(ack) => {
                        if app
                            .agent_session_input_ui
                            .send_succeeded(id, operation, &ack)
                        {
                            app.agent_session_input
                                .update(cx, |state, cx| state.set_value("", window, cx));
                            app.schedule_agent_session_input_poll(
                                id,
                                operation,
                                ack.expires_at_ms,
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        app.agent_session_input_ui
                            .send_failed(id, operation, &error.to_string());
                    }
                }
                cx.notify();
            },
        );
    }

    fn schedule_agent_session_input_poll(
        &mut self,
        id: AgentSessionId,
        operation: u64,
        expires_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        if self
            .agent_session_input_ui
            .pending_status_message_id()
            .is_none()
            || !self.agent_session_input_ui.is_current(id, operation)
        {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(
                    AGENT_SESSION_INPUT_STATUS_POLL_MS,
                ))
                .await;
            let _ = this.update(cx, |app, cx| {
                if !app.agent_session_input_ui.is_current(id, operation) {
                    return;
                }
                let Some(message_id) = app
                    .agent_session_input_ui
                    .pending_status_message_id()
                    .map(str::to_string)
                else {
                    return;
                };
                let now_ms = crate::core::config::unix_now().saturating_mul(1000);
                if now_ms >= expires_at_ms.saturating_add(AGENT_SESSION_INPUT_EXPIRY_GRACE_MS) {
                    if app.agent_session_input_ui.mark_timed_out(id, operation) {
                        cx.notify();
                    }
                    return;
                }
                let host_id = WorkspaceStore::host_of(cx, app.workspace);
                let Some(host) = crate::ui::host_registry::HostRegistry::get(cx, host_id) else {
                    return;
                };
                crate::ui::host_ops::HostOps::run(
                    host,
                    cx,
                    move |host| host.agent_session_input_status(id, message_id),
                    move |app, result, cx| {
                        match result {
                            Ok(reply) => {
                                let now_ms = crate::core::config::unix_now().saturating_mul(1000);
                                if app
                                    .agent_session_input_ui
                                    .status_succeeded(id, operation, now_ms, &reply)
                                {
                                    app.schedule_agent_session_input_poll(
                                        id,
                                        operation,
                                        expires_at_ms,
                                        cx,
                                    );
                                }
                            }
                            Err(error) => {
                                if app.agent_session_input_ui.status_failed(
                                    id,
                                    operation,
                                    &error.to_string(),
                                ) {
                                    app.schedule_agent_session_input_poll(
                                        id,
                                        operation,
                                        expires_at_ms,
                                        cx,
                                    );
                                }
                            }
                        }
                        cx.notify();
                    },
                );
            });
        })
        .detach();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn agent_session_input_phase(&self) -> &AgentSessionInputPhase {
        self.agent_session_input_ui.phase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::core::agent_session::SessionCapabilities;
    use tty7_core::core::session::WorkspaceId;

    fn session(id: u128) -> AgentSessionSummary {
        AgentSessionSummary {
            id: format!("00000000-0000-4000-8000-{id:012x}")
                .parse()
                .unwrap(),
            workspace: WorkspaceId::new(),
            parent: None,
            agent: "pi".into(),
            title: "test".into(),
            cwd: None,
            project_root: None,
            group: None,
            phase: SessionPhase::Running,
            status: tty7_core::core::cli_agent::AgentStatus::Working,
            outcome: None,
            current: None,
            waiting: None,
            created_at: 1,
            started_at: Some(1),
            last_activity_at: 1,
            ended_at: None,
            lost_at: None,
            external_id: None,
            external_sub_id: None,
            instance: None,
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: tty7_core::core::agent_session::ReportedBy::Explicit,
            revision: 1,
        }
    }

    #[test]
    fn input_is_hidden_with_reason_when_capability_or_feature_is_absent() {
        let mut s = session(1);
        let ui = AgentSessionInputUiState::default();
        assert_eq!(
            availability(&s, true, false, false),
            AgentSessionInputAvailability::NoCapability
        );
        let hidden = view(&s, true, false, false, &ui);
        assert!(!hidden.visible && !hidden.enabled);
        assert_eq!(
            hidden.notice.as_deref(),
            Some(t(L10nKey::AgentSessionInputNoCapability))
        );
        assert!(hidden.status.is_none());

        s.capabilities.input_channel = true;
        assert_eq!(
            availability(&s, false, false, false),
            AgentSessionInputAvailability::Unsupported
        );
        let hidden = view(&s, false, false, false, &ui);
        assert!(!hidden.visible);
        assert_eq!(
            hidden.notice.as_deref(),
            Some(t(L10nKey::AgentSessionInputUnsupported))
        );

        assert_eq!(
            availability(&s, true, true, false),
            AgentSessionInputAvailability::RemoteWorkspace
        );
        assert_eq!(
            availability(&s, true, false, true),
            AgentSessionInputAvailability::Offline
        );
        s.phase = SessionPhase::Ended;
        assert_eq!(
            availability(&s, true, false, false),
            AgentSessionInputAvailability::Inactive
        );
    }

    #[test]
    fn ack_and_status_never_report_completion_and_errors_are_distinct() {
        let mut s = session(2);
        s.capabilities.input_channel = true;
        let id = s.id;
        let mut ui = AgentSessionInputUiState::default();
        ui.select(id);
        let op = ui.begin_send(id);
        assert!(!ui.can_send());
        let ack = AgentSessionInputAck {
            id,
            message_id: "11111111-1111-4111-8111-111111111111".into(),
            created_at_ms: 100,
            expires_at_ms: 1_100,
            queue_len: 1,
        };
        assert!(ui.send_succeeded(id, op, &ack));
        let queued = view(&s, true, false, false, &ui);
        assert!(queued.visible && !queued.enabled);
        assert!(queued.status.as_ref().unwrap().text.contains("Queued"));

        let accepted = AgentSessionInputStatusReply {
            id,
            message_id: ack.message_id.clone(),
            state: AgentSessionInputState::Accepted,
            acked_at_ms: Some(200),
            expires_at_ms: Some(ack.expires_at_ms),
        };
        assert!(!ui.status_succeeded(id, op, 200, &accepted));
        assert!(ui.can_send());
        let accepted_view = view(&s, true, false, false, &ui);
        let status = accepted_view.status.unwrap();
        assert!(status.text.contains("Accepted"));
        assert!(!status.text.to_lowercase().contains("completed"));
        assert!(!status.text.to_lowercase().contains("finished task"));

        let mut ui2 = AgentSessionInputUiState::default();
        ui2.select(id);
        let op2 = ui2.begin_send(id);
        assert!(ui2.send_succeeded(id, op2, &ack));
        let expired = AgentSessionInputStatusReply {
            id,
            message_id: ack.message_id,
            state: AgentSessionInputState::Expired,
            acked_at_ms: None,
            expires_at_ms: Some(ack.expires_at_ms),
        };
        assert!(!ui2.status_succeeded(id, op2, 1_000, &expired));
        assert!(ui2.can_send());
        assert!(
            view(&s, true, false, false, &ui2)
                .status
                .unwrap()
                .text
                .contains("Expired")
        );
        assert!(ui2.send_failed(id, op2, "queue full\nsecret"));
        let failed = view(&s, true, false, false, &ui2).status.unwrap();
        assert!(failed.danger);
        assert!(!failed.text.contains('\n'));
    }

    #[test]
    fn status_retries_transient_failures_then_times_out() {
        let mut s = session(3);
        s.capabilities.input_channel = true;
        let id = s.id;
        let mut ui = AgentSessionInputUiState::default();
        ui.select(id);
        let op = ui.begin_send(id);
        let ack = AgentSessionInputAck {
            id,
            message_id: "22222222-2222-4222-8222-222222222222".into(),
            created_at_ms: 100,
            expires_at_ms: 10_000,
            queue_len: 1,
        };
        ui.send_succeeded(id, op, &ack);
        assert!(ui.status_failed(id, op, "temporary"));
        assert!(ui.status_failed(id, op, "temporary"));
        assert!(!ui.status_failed(id, op, "permanent"));
        assert!(ui.can_send());
        assert!(matches!(ui.phase(), AgentSessionInputPhase::Failed { .. }));

        let mut ui2 = AgentSessionInputUiState::default();
        ui2.select(id);
        let op2 = ui2.begin_send(id);
        ui2.send_succeeded(id, op2, &ack);
        assert!(ui2.mark_timed_out(id, op2));
        assert!(
            view(&s, true, false, false, &ui2)
                .status
                .unwrap()
                .text
                .contains("still be queued")
        );

        // Stale operations never apply after selection changes.
        ui2.select(session(4).id);
        assert!(!ui2.send_succeeded(id, op2, &ack));
    }
}
