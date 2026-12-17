//! Parent-tab attention and Waiting notification state for virtual agent
//! sessions.
//!
//! The daemon pushes summary deltas; the GUI decides from those summaries and
//! the notification policy whether a Waiting transition starts a new episode
//! eligible for one notification. Keeping the rules here, free of gpui and of
//! any desktop backend, lets the tests exercise every dedup/cleanup branch
//! without a DBus session.

use std::collections::{HashMap, HashSet};

use tty7_core::core::agent_session::{
    AgentSessionId, AgentSessionSummary, ParentRef, SessionPhase, WaitingKind, WaitingSummary,
    normalize_agent_key, sanitize_single_line, sanitize_single_line_chars,
};
use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};
use tty7_core::core::config::NotifyMode;
use tty7_core::core::session::WorkspaceId;

use crate::ui::i18n::{L10nKey, t, t_fmt};

/// Whether `summary` is currently in a waiting state. Mirrors the sidebar
/// predicate: a virtual session only waits while its phase is `running`, and a
/// waiting summary is authoritative, with `status == waiting` as a defensive
/// fallback for an older/partial summary.
pub(crate) fn session_is_waiting(summary: &AgentSessionSummary) -> bool {
    matches!(summary.phase, SessionPhase::Running)
        && (summary.waiting.is_some() || summary.status == AgentStatus::Waiting)
}

/// A single waiting episode as the UI last observed it. Two summaries belong
/// to the same episode when the request id matches (or both are absent and
/// `(kind, summary)` are unchanged) and `since_ms` did not move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WaitingEpisode {
    pub kind: WaitingKind,
    pub summary: Option<String>,
    pub request_id: Option<String>,
    pub since_ms: u64,
}

impl WaitingEpisode {
    fn from_summary(summary: &AgentSessionSummary) -> Option<Self> {
        if !session_is_waiting(summary) {
            return None;
        }
        Some(match &summary.waiting {
            Some(waiting) => Self::from_waiting(waiting),
            // A summary that says `status: waiting` without a WaitingSummary
            // still counts as waiting for attention, but carries no request id
            // or detail to distinguish updates.
            None => Self {
                kind: WaitingKind::Other,
                summary: None,
                request_id: None,
                since_ms: 0,
            },
        })
    }

    fn from_waiting(waiting: &WaitingSummary) -> Self {
        Self {
            kind: waiting.kind,
            summary: waiting.summary.clone(),
            request_id: waiting.request_id.clone(),
            since_ms: waiting.since_ms,
        }
    }

    fn is_same_episode(&self, next: &Self) -> bool {
        if self.since_ms != next.since_ms {
            return false;
        }
        match (&self.request_id, &next.request_id) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.kind == next.kind && self.summary == next.summary,
            _ => false,
        }
    }
}

/// The policy inputs for one Waiting observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WaitingNotificationPolicy {
    /// `notify_on_agent_session_waiting`.
    pub enabled: bool,
    /// The existing `notify_on_command_finish` policy.
    pub mode: NotifyMode,
    /// Whether the reader is already looking at the window.
    pub watched: bool,
    /// The parent pane itself is in `AgentStatus::Waiting`, so its own
    /// notification path already covers the wait.
    pub parent_pane_waiting: bool,
}

impl WaitingNotificationPolicy {
    pub(crate) fn allows(&self) -> bool {
        self.enabled && self.mode.allows(self.watched) && !self.parent_pane_waiting
    }
}

/// A notification-worthy Waiting episode. The backend/click handler only needs
/// the session id; the rest is rendered into the notification text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionWaitingNotice {
    pub id: AgentSessionId,
    pub workspace: WorkspaceId,
    pub agent: String,
    pub title: String,
    pub waiting_kind: WaitingKind,
    pub summary: Option<String>,
    pub since_ms: u64,
    pub request_id: Option<String>,
}

/// What a click on a waiting notification asks for. Kept abstract so the
/// platform layer and tests can assert the action without a desktop session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitingNotificationAction {
    OpenAgentSession(AgentSessionId),
}

/// Pluggable notification backend. Production delivers through the platform
/// notification path; tests use the recording implementation below.
pub(crate) trait WaitingNotificationBackend {
    fn deliver(
        &mut self,
        notice: &AgentSessionWaitingNotice,
        title: &str,
        body: &str,
        action: WaitingNotificationAction,
    );
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) struct DesktopWaitingNotificationBackend;

impl WaitingNotificationBackend for DesktopWaitingNotificationBackend {
    fn deliver(
        &mut self,
        notice: &AgentSessionWaitingNotice,
        title: &str,
        body: &str,
        _action: WaitingNotificationAction,
    ) {
        crate::terminal::notify_desktop_for_agent_session(title, body, notice.id);
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingWaitingNotificationBackend {
    pub sent: Vec<(
        AgentSessionWaitingNotice,
        String,
        String,
        WaitingNotificationAction,
    )>,
}

#[cfg(test)]
impl WaitingNotificationBackend for RecordingWaitingNotificationBackend {
    fn deliver(
        &mut self,
        notice: &AgentSessionWaitingNotice,
        title: &str,
        body: &str,
        action: WaitingNotificationAction,
    ) {
        self.sent
            .push((notice.clone(), title.to_string(), body.to_string(), action));
    }
}

/// Pure per-window Waiting episode tracker. `observe` returns a notice only on
/// the first observation of a new episode that passes policy; repeat events,
/// same-request-id updates, and non-waiting/ended transitions produce nothing.
#[derive(Debug, Default)]
pub(crate) struct AgentSessionAttentionState {
    waiting: HashMap<AgentSessionId, WaitingEpisode>,
}

impl AgentSessionAttentionState {
    pub(crate) fn observe(
        &mut self,
        summary: &AgentSessionSummary,
        policy: WaitingNotificationPolicy,
    ) -> Option<AgentSessionWaitingNotice> {
        let Some(episode) = WaitingEpisode::from_summary(summary) else {
            self.waiting.remove(&summary.id);
            return None;
        };
        let new_episode = self
            .waiting
            .get(&summary.id)
            .is_none_or(|previous| !previous.is_same_episode(&episode));
        let notice = if new_episode && policy.allows() {
            Some(AgentSessionWaitingNotice {
                id: summary.id,
                workspace: summary.workspace,
                agent: summary.agent.clone(),
                title: summary.title.clone(),
                waiting_kind: episode.kind,
                summary: episode.summary.clone(),
                since_ms: episode.since_ms,
                request_id: episode.request_id.clone(),
            })
        } else {
            None
        };
        // The episode is consumed even when policy suppresses the notification:
        // enabling the switch or the parent leaving Waiting later does not make
        // an already-entered episode eligible again.
        self.waiting.insert(summary.id, episode);
        notice
    }

    /// Establish the current waiting sessions as a baseline without notifying
    /// (initial workspace sync/reconnect replay is not an entering episode).
    pub(crate) fn prime(&mut self, summaries: &[AgentSessionSummary]) {
        self.waiting.clear();
        for summary in summaries {
            if let Some(episode) = WaitingEpisode::from_summary(summary) {
                self.waiting.insert(summary.id, episode);
            }
        }
    }

    /// Forget one removed/dismissed session so a later reattach starts fresh.
    pub(crate) fn remove(&mut self, id: AgentSessionId) -> bool {
        self.waiting.remove(&id).is_some()
    }

    /// Drop all episode state on workspace switch, reset, or resync.
    pub(crate) fn clear(&mut self) {
        self.waiting.clear();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_waiting(&self, id: AgentSessionId) -> bool {
        self.waiting.contains_key(&id)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn tracked_len(&self) -> usize {
        self.waiting.len()
    }
}

/// Resolve the pane at the root of a summary's parent chain, if any. `lookup`
/// returns the parent of a virtual parent session. Cycles stop with `None`.
pub(crate) fn parent_pane_id(
    summary: &AgentSessionSummary,
    lookup: impl Fn(AgentSessionId) -> Option<ParentRef>,
) -> Option<u64> {
    let mut seen = HashSet::new();
    let mut parent = summary.parent.clone();
    while let Some(current) = parent {
        match current {
            ParentRef::Pane { pane } => return Some(pane),
            ParentRef::Session { id } => {
                if !seen.insert(id) {
                    return None;
                }
                parent = Some(lookup(id)?);
            }
        }
    }
    None
}

fn agent_display_name(agent: &str) -> String {
    let key = normalize_agent_key(agent);
    match CLIAgent::from_slug(&key) {
        Some(agent) => agent.display_name().to_string(),
        None if key.is_empty() => "agent".to_string(),
        None => key,
    }
}

fn waiting_kind_label(kind: WaitingKind) -> String {
    match kind {
        WaitingKind::Permission => t(L10nKey::AgentSessionWaitingKindPermission),
        WaitingKind::Question => t(L10nKey::AgentSessionWaitingKindQuestion),
        WaitingKind::Input => t(L10nKey::AgentSessionWaitingKindInput),
        WaitingKind::Other => t(L10nKey::AgentSessionWaitingKindOther),
    }
    .to_string()
}

/// Render the notification title/body for a waiting episode.
pub(crate) fn waiting_notification_text(notice: &AgentSessionWaitingNotice) -> (String, String) {
    let title = format!(
        "{} · {}",
        agent_display_name(&notice.agent),
        t(L10nKey::AgentSessionWaiting)
    );
    let detail = notice
        .summary
        .as_deref()
        .map(|text| sanitize_single_line(text, 512))
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| waiting_kind_label(notice.waiting_kind));
    let session_title = sanitize_single_line_chars(&notice.title, 120);
    let body = t_fmt(
        L10nKey::NotifyAgentSessionWaitingBody,
        &[("title", &session_title), ("detail", &detail)],
    );
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::core::agent_session::{ReportedBy, SessionCapabilities};

    fn sid(n: u128) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{n:012x}").parse().unwrap()
    }

    fn summary(n: u128) -> AgentSessionSummary {
        AgentSessionSummary {
            id: sid(n),
            workspace: WorkspaceId::new(),
            parent: None,
            agent: "claude".into(),
            title: format!("session {n}"),
            cwd: None,
            project_root: None,
            group: None,
            phase: SessionPhase::Running,
            status: AgentStatus::Working,
            outcome: None,
            current: None,
            waiting: None,
            created_at: 1_000,
            started_at: Some(1_000),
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

    fn waiting(
        n: u128,
        kind: WaitingKind,
        text: Option<&str>,
        request_id: Option<&str>,
        since_ms: u64,
    ) -> AgentSessionSummary {
        let mut s = summary(n);
        s.status = AgentStatus::Waiting;
        s.waiting = Some(WaitingSummary {
            kind,
            summary: text.map(str::to_string),
            request_id: request_id.map(str::to_string),
            since_ms,
        });
        s
    }

    fn allowed() -> WaitingNotificationPolicy {
        WaitingNotificationPolicy {
            enabled: true,
            mode: NotifyMode::Always,
            watched: false,
            parent_pane_waiting: false,
        }
    }

    #[test]
    fn a_waiting_episode_notifies_once_and_changed_same_request_does_not_repeat() {
        let mut state = AgentSessionAttentionState::default();
        let id = sid(1);
        assert!(
            state.observe(&summary(1), allowed()).is_none(),
            "working is not a waiting episode"
        );
        let first = waiting(
            1,
            WaitingKind::Permission,
            Some("run rm?"),
            Some("req-1"),
            10,
        );
        let notice = state
            .observe(&first, allowed())
            .expect("new episode notifies");
        assert_eq!(notice.id, id);
        assert_eq!(notice.request_id.as_deref(), Some("req-1"));
        assert!(state.is_waiting(id));

        // Identical repeat is ignored.
        assert!(state.observe(&first, allowed()).is_none());

        // Same request id with changed kind/summary stays one episode.
        let changed = waiting(1, WaitingKind::Input, Some("type yes"), Some("req-1"), 10);
        assert!(state.observe(&changed, allowed()).is_none());
        assert!(state.observe(&changed, allowed()).is_none());

        // A different request id starts a new episode.
        let next = waiting(
            1,
            WaitingKind::Question,
            Some("which branch?"),
            Some("req-2"),
            20,
        );
        assert_eq!(
            state
                .observe(&next, allowed())
                .unwrap()
                .request_id
                .as_deref(),
            Some("req-2")
        );

        // Waiting -> working/done clears attention with no notification.
        let mut done = summary(1);
        done.status = AgentStatus::Done;
        assert!(state.observe(&done, allowed()).is_none());
        assert!(!state.is_waiting(id));

        // Waiting again after leaving waiting is a new episode even with the
        // same request id.
        assert_eq!(
            state
                .observe(&next, allowed())
                .unwrap()
                .request_id
                .as_deref(),
            Some("req-2")
        );
    }

    #[test]
    fn no_request_id_uses_kind_and_summary_to_distinguish_episodes() {
        let mut state = AgentSessionAttentionState::default();
        let first = waiting(2, WaitingKind::Question, Some("pick one"), None, 10);
        assert!(state.observe(&first, allowed()).is_some());
        assert!(state.observe(&first, allowed()).is_none());

        let changed_text = waiting(2, WaitingKind::Question, Some("pick two"), None, 10);
        assert!(state.observe(&changed_text, allowed()).is_some());
        assert!(state.observe(&changed_text, allowed()).is_none());

        let changed_kind = waiting(2, WaitingKind::Permission, Some("pick two"), None, 10);
        assert!(state.observe(&changed_kind, allowed()).is_some());

        let different_since = waiting(2, WaitingKind::Permission, Some("pick two"), None, 20);
        assert!(state.observe(&different_since, allowed()).is_some());
    }

    #[test]
    fn done_ended_error_and_lost_never_notify() {
        let mut state = AgentSessionAttentionState::default();
        for (n, phase, status, outcome) in [
            (
                3,
                SessionPhase::Ended,
                AgentStatus::Done,
                Some(tty7_core::core::agent_session::SessionOutcome::Succeeded),
            ),
            (4, SessionPhase::Lost, AgentStatus::Idle, None),
            (5, SessionPhase::Running, AgentStatus::Done, None),
            (6, SessionPhase::Running, AgentStatus::Working, None),
        ] {
            let mut s = summary(n);
            s.phase = phase;
            s.status = status;
            s.outcome = outcome;
            s.current = Some("error: failed".into());
            assert!(state.observe(&s, allowed()).is_none());
            assert!(!state.is_waiting(s.id));
        }
        // Even an ended summary carrying a stale waiting payload must not notify.
        let mut ended = waiting(7, WaitingKind::Permission, Some("stale"), Some("r"), 10);
        ended.phase = SessionPhase::Ended;
        ended.status = AgentStatus::Done;
        assert!(state.observe(&ended, allowed()).is_none());
    }

    #[test]
    fn policy_switch_mode_and_parent_pane_waiting_suppress_only_that_episode() {
        let first = waiting(8, WaitingKind::Permission, Some("run?"), Some("r1"), 10);
        let mut state = AgentSessionAttentionState::default();
        let mut policy = allowed();
        policy.enabled = false;
        assert!(state.observe(&first, policy).is_none());
        // Enabling the switch while the same episode is still waiting does not
        // make it eligible retroactively.
        policy.enabled = true;
        assert!(state.observe(&first, policy).is_none());
        // After leaving waiting, a new episode notifies.
        assert!(state.observe(&summary(8), policy).is_none());
        assert!(state.observe(&first, policy).is_some());

        for mode in [NotifyMode::Never, NotifyMode::Unfocused] {
            let mut state = AgentSessionAttentionState::default();
            let mut policy = allowed();
            policy.mode = mode;
            policy.watched = true;
            assert!(state.observe(&first, policy).is_none());
        }
        let mut state = AgentSessionAttentionState::default();
        let mut policy = allowed();
        policy.watched = true;
        policy.mode = NotifyMode::Always;
        assert!(state.observe(&first, policy).is_some());

        let mut state = AgentSessionAttentionState::default();
        policy = allowed();
        policy.parent_pane_waiting = true;
        assert!(state.observe(&first, policy).is_none());
        // The parent pane leaving Waiting while the child remains in the same
        // episode still does not emit a second/ late notification.
        policy.parent_pane_waiting = false;
        assert!(state.observe(&first, policy).is_none());
        assert!(state.observe(&summary(8), policy).is_none());
        assert!(state.observe(&first, policy).is_some());
    }

    #[test]
    fn removal_reset_and_prime_clear_episode_state() {
        let first = waiting(9, WaitingKind::Permission, Some("run?"), Some("r1"), 10);
        let mut state = AgentSessionAttentionState::default();
        assert!(state.observe(&first, allowed()).is_some());
        assert!(state.remove(first.id));
        assert_eq!(state.tracked_len(), 0);
        assert!(state.observe(&first, allowed()).is_some());
        state.clear();
        assert_eq!(state.tracked_len(), 0);
        assert!(state.observe(&first, allowed()).is_some());

        let mut primed = AgentSessionAttentionState::default();
        primed.prime(&[first.clone()]);
        assert!(primed.is_waiting(first.id));
        assert!(primed.observe(&first, allowed()).is_none());
        assert!(primed.remove(sid(999)) == false);
    }

    #[test]
    fn parent_pane_resolution_walks_session_parents_and_stops_cycles() {
        let mut child = summary(10);
        child.parent = Some(ParentRef::Session { id: sid(11) });
        let parents = HashMap::from([
            (sid(11), Some(ParentRef::Pane { pane: 42 })),
            (sid(12), Some(ParentRef::Session { id: sid(13) })),
            (sid(13), Some(ParentRef::Session { id: sid(12) })),
        ]);
        assert_eq!(
            parent_pane_id(&child, |id| parents.get(&id).cloned().flatten()),
            Some(42)
        );
        let mut direct = summary(14);
        direct.parent = Some(ParentRef::Pane { pane: 7 });
        assert_eq!(parent_pane_id(&direct, |_| None), Some(7));
        let mut cycle = summary(12);
        cycle.parent = Some(ParentRef::Session { id: sid(13) });
        assert_eq!(
            parent_pane_id(&cycle, |id| parents.get(&id).cloned().flatten()),
            None
        );
        assert_eq!(
            parent_pane_id(&summary(15), |_| Some(ParentRef::Pane { pane: 1 })),
            None
        );
    }

    #[test]
    fn waiting_text_is_localized_and_sanitized() {
        crate::ui::i18n::set_locale("en");
        let notice = AgentSessionWaitingNotice {
            id: sid(16),
            workspace: WorkspaceId::new(),
            agent: "claude-code".into(),
            title: "parser fix".into(),
            waiting_kind: WaitingKind::Permission,
            summary: Some("run \x1b[31mtest\x1b[0m".into()),
            since_ms: 10,
            request_id: None,
        };
        let (title, body) = waiting_notification_text(&notice);
        assert!(title.contains("Claude"), "{title}");
        assert!(title.contains(t(L10nKey::AgentSessionWaiting)), "{title}");
        assert!(body.contains("parser fix"), "{body}");
        assert!(body.contains("run test"), "{body}");
        assert!(!body.contains('\x1b'));
        let fallback = AgentSessionWaitingNotice {
            summary: None,
            waiting_kind: WaitingKind::Question,
            ..notice
        };
        let (_, body) = waiting_notification_text(&fallback);
        assert!(body.contains(t(L10nKey::AgentSessionWaitingKindQuestion)));
    }
}
