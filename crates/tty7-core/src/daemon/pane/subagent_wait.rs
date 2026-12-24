//! The wait of a pane for the answer to a subagent of its agent.
//!
//! Claude puts the requests of its subagents up in its own window, and says
//! some seconds later that it needs the user, not for whom. The pane then waits
//! until no subagent of the session asks any more. Its own agent can be at work
//! all the while, or have ended its turn. So the wait is laid over that turn:
//! what the agent reports changes the turn beneath, which shows again when the
//! wait is over. What the agent asks for itself is shown before it.
//!
//! Which subagents ask, their rows say. That is not known again after a daemon
//! handoff, and nor is the turn beneath: see [`to_hand_over`].

use super::{DaemonPane, PaneState, facts_changed, notify, observed_facts, publish_facts, unix_ms};
use crate::core::agent_hook_route::HookPayload;
use crate::core::cli_agent::{AgentSessionState, AgentStatus};
use crate::daemon::agent_sessions::AgentSessionRegistry;
use crate::daemon::protocol::DaemonMsg;
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(super) struct SubagentWait {
    /// Whose subagent it is for.
    session_id: Option<String>,
    message: Option<String>,
    since_ms: u64,
    /// The turn beneath, while the wait is what the pane shows.
    over: Option<OwnTurn>,
}

struct OwnTurn {
    status: AgentStatus,
    message: Option<String>,
    since_ms: Option<u64>,
    inferred: bool,
}

impl OwnTurn {
    fn show(&self, session: &mut AgentSessionState) {
        session.status = self.status;
        session.message = self.message.clone();
        session.since_ms = self.since_ms;
        session.inferred = self.inferred;
    }
}

/// Have the state of `st` be that of the pane's own agent, for it to change.
/// Whether it was not.
pub(super) fn lift(st: &mut PaneState) -> bool {
    let turn = st.subagent_wait.as_mut().and_then(|wait| wait.over.take());
    let (Some(turn), Some(session)) = (turn, st.agent_session.as_mut()) else {
        return false;
    };
    turn.show(session);
    true
}

/// Lay the wait over the turn again, if there is one and the pane's own agent
/// asks nothing. With another session it is gone.
pub(super) fn lay(st: &mut PaneState) {
    let (Some(wait), Some(session)) = (&mut st.subagent_wait, &mut st.agent_session) else {
        return;
    };
    if session.session_id != wait.session_id {
        st.subagent_wait = None;
        return;
    }
    if !matches!(session.status, AgentStatus::Working | AgentStatus::Done) {
        return;
    }
    let turn = OwnTurn {
        status: session.status,
        message: std::mem::replace(&mut session.message, wait.message.clone()),
        since_ms: session.since_ms.replace(wait.since_ms),
        inferred: session.inferred,
    };
    session.status = AgentStatus::Waiting;
    session.inferred = turn.status == AgentStatus::Done;
    wait.over = Some(turn);
}

/// What the next daemon gets to know of the agent's session. It does not know of
/// the wait. That is over there when the agent reports something, which an agent
/// that is done may not do for long: of that one it gets the turn.
#[cfg(unix)]
pub(super) fn to_hand_over(st: &PaneState) -> Option<AgentSessionState> {
    let mut session = st.agent_session.clone()?;
    let turn = st
        .subagent_wait
        .as_ref()
        .and_then(|wait| wait.over.as_ref());
    if let Some(turn) = turn.filter(|turn| turn.status == AgentStatus::Done) {
        turn.show(&mut session);
    }
    Some(session)
}

impl DaemonPane {
    /// Claude needs the user for what a row asks already. The pane waits if that
    /// is the row of a subagent.
    pub(super) fn wait_for_subagent(
        &self,
        notification: &HookPayload,
        sessions: &AgentSessionRegistry,
    ) {
        self.change_agent_session(|st| {
            if st.subagent_wait.is_none() {
                st.subagent_wait = Some(SubagentWait {
                    session_id: notification.session_id.clone(),
                    message: notification.message.clone(),
                    since_ms: unix_ms(),
                    over: None,
                });
                lay(st);
            }
        });
        // No subagent, or its answer came before there was a wait to end.
        self.end_subagent_wait(sessions);
    }

    /// End the wait if no subagent asks any more. To be called whenever the row
    /// of one changes.
    pub fn end_subagent_wait(&self, sessions: &AgentSessionRegistry) {
        let waits = self.state.lock().is_ok_and(|st| st.subagent_wait.is_some());
        if !waits || self.a_subagent_asks(sessions) {
            return;
        }
        self.change_agent_session(|st| {
            if lift(st) {
                // A key that was to interrupt the turn has answered the
                // subagent instead, and the turn was not silent but waited.
                st.agent_clock.generation = st.agent_clock.generation.wrapping_add(1);
                st.agent_clock.last_event = Some(Instant::now());
            }
            st.subagent_wait = None;
        });
    }

    pub(super) fn a_subagent_asks(&self, sessions: &AgentSessionRegistry) -> bool {
        let session = self.state.lock().ok().and_then(|st| {
            let session = st.agent_session.as_ref()?;
            session.session_id.clone()
        });
        session.is_some_and(|session| sessions.a_subagent_asks(self.id, &session))
    }

    fn change_agent_session(&self, change: impl FnOnce(&mut PaneState)) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if !st.alive {
            return;
        }
        let (facts, shown) = (observed_facts(&st), st.agent_session.clone());
        change(&mut st);
        if st.agent_session != shown {
            let shown = st.agent_session.clone();
            notify(&mut st, DaemonMsg::AgentStatus(shown));
        }
        let after = observed_facts(&st);
        drop(st);
        if !self.shutting_down.load(Ordering::SeqCst) && facts_changed(&facts, &after) {
            publish_facts(&self.state);
        }
    }
}
