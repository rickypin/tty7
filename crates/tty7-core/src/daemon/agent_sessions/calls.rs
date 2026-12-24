//! The tool calls that a session's agent has under way, and which of them wait
//! for the user.
//!
//! An agent can make several calls at once, and then a report of one says
//! nothing about a request that another one waits for. So a request stays open
//! until its own call ends, or until a report says that the agent is past all
//! of them. The hosts do not say when the user answers in the agent itself. An
//! approval shows in the end of the call. A refusal shows in the end of all the
//! calls that were made together, where the host reports that, or else in the
//! next call: an agent makes that once it has the results of the ones before.
//!
//! Where it is not known which call a request or a report is about, any report
//! of a call ends the request. That is wrong when the request is still open,
//! but the agent asks in its own window as well, and the other mistake would
//! leave a session waiting that nobody has a question from.

use crate::core::agent_hook_route::AskedCall;
use crate::core::agent_session::{
    ActivityPhase, AgentSessionEventKind, WaitingSummary, normalize_agent_session_event,
};

/// How long after a request a call can begin and still count as one that was
/// made together with it: an agent can start on the first call while the model
/// is still writing the next. No host says which it is, so this is a guess. Too
/// short, and a request is dropped that is still open; too long, and one that
/// was refused at once shows for one call more. It takes a moment to read and
/// refuse a request, and the model another one to make its next call.
const MADE_TOGETHER_MS: u64 = 3_000;

/// A client shows the next request where the one was that is answered. Nobody
/// has read it this soon after.
const ANSWERS_APART_MS: u64 = 1_000;

/// More than an agent makes at once. A call that was refused or interrupted has
/// no end to be reported, and stays until the turn is over.
const MAX_OPEN_CALLS: usize = 64;

struct OpenCall {
    id: String,
    tool: Option<String>,
    summary: String,
    /// The request it waits for, as the row shows it.
    request: Option<WaitingSummary>,
}

impl OpenCall {
    fn does(&self, tool: &Option<String>, summary: &str) -> bool {
        self.tool == *tool && self.summary == summary
    }

    fn waits_for(&self, request_id: &str) -> Option<&WaitingSummary> {
        self.request
            .as_ref()
            .filter(|request| request.request_id.as_deref() == Some(request_id))
    }
}

#[derive(Default)]
pub(in crate::daemon) struct OpenCalls {
    /// In the order they began, and the ones that ask after those, in the order
    /// they asked.
    open: Vec<OpenCall>,
    /// The agent says when all that it made together is over, so a call that
    /// begins before that was made together with the others, however late.
    batches: bool,
    /// When a request was last answered here.
    answered_ms: Option<u64>,
}

impl OpenCalls {
    /// Take in an event that the row took. `waiting` is what the row waits for
    /// after it, and `asks` the call that a hook said this is about.
    pub(in crate::daemon) fn follow(
        &mut self,
        event: &AgentSessionEventKind,
        asks: Option<&AskedCall>,
        waiting: Option<&WaitingSummary>,
        now: u64,
    ) {
        match normalize_agent_session_event(event) {
            AgentSessionEventKind::Start => {}
            AgentSessionEventKind::Activity {
                phase,
                tool,
                summary,
                call,
            } => match (call.and_then(|call| call.id), phase) {
                (Some(id), ActivityPhase::Start) => self.begin(id, tool, summary, now),
                (Some(id), ActivityPhase::End) => self.end(&id),
                (None, _) => self.forget_requests(),
            },
            AgentSessionEventKind::Waiting { .. } => match asks {
                Some(asked) => self.ask(asked, waiting, now),
                None => self.forget_requests(),
            },
            AgentSessionEventKind::Prompt { .. }
            | AgentSessionEventKind::Reply { .. }
            | AgentSessionEventKind::TurnDone
            | AgentSessionEventKind::Error { .. }
            | AgentSessionEventKind::End { .. } => self.open.clear(),
        }
    }

    /// All that the agent made together is over, with what it asked about.
    pub(in crate::daemon) fn batch_over(&mut self) {
        self.open.clear();
        self.batches = true;
    }

    /// Whether a call that begins now seems to be a later one than the calls
    /// that ask, which says that nothing is asked about those any more.
    pub(in crate::daemon) fn later_ones_begin(&self, now: u64) -> bool {
        let asked_last = self.requests().map(|request| request.since_ms).max();
        !self.batches && asked_last.is_some_and(|since| now.abs_diff(since) > MADE_TOGETHER_MS)
    }

    /// The open request with this id.
    pub(in crate::daemon) fn request(&self, request_id: &str) -> Option<&WaitingSummary> {
        self.open.iter().find_map(|call| call.waits_for(request_id))
    }

    /// The open requests, the one that was asked last first.
    pub(super) fn requests(&self) -> impl Iterator<Item = &WaitingSummary> {
        self.open
            .iter()
            .rev()
            .filter_map(|call| call.request.as_ref())
    }

    /// Whether an answer to a request that was open since `since_ms` can be what
    /// is left of a double click on another one.
    pub(super) fn just_answered_another(&self, since_ms: u64, now: u64) -> bool {
        self.answered_ms
            .is_some_and(|at| since_ms <= at && now.abs_diff(at) < ANSWERS_APART_MS)
    }

    /// The user answered it here. Its call goes on.
    pub(super) fn answered(&mut self, request_id: &str, now: u64) {
        self.answered_ms = Some(now);
        for call in &mut self.open {
            if call.waits_for(request_id).is_some() {
                call.request = None;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.open.len()
    }

    fn begin(&mut self, id: String, tool: Option<String>, summary: String, now: u64) {
        if self.later_ones_begin(now) {
            self.forget_requests();
        }
        self.open.retain(|call| call.id != id);
        if self.open.len() >= MAX_OPEN_CALLS {
            let quiet = self.open.iter().position(|call| call.request.is_none());
            self.open.remove(quiet.unwrap_or(0));
        }
        self.open.push(OpenCall {
            id,
            tool,
            summary,
            request: None,
        });
    }

    fn end(&mut self, id: &str) {
        let Some(at) = self.open.iter().position(|call| call.id == id) else {
            return self.forget_requests();
        };
        let over = self.open.remove(at);
        // Of two that do the same, this can be the one that the request of the
        // other was about, also where both ask.
        for call in &mut self.open {
            if call.does(&over.tool, &over.summary) {
                call.request = None;
            }
        }
    }

    /// The request is about the last call that does what it says. One that
    /// nothing was asked about yet comes first; where all have been, this is the
    /// same request again. Without such a call only the row knows of it.
    fn ask(&mut self, asked: &AskedCall, waiting: Option<&WaitingSummary>, now: u64) {
        if let Some(id) = &asked.begins {
            self.begin(id.clone(), asked.tool.clone(), asked.summary.clone(), now);
        }
        let does = |call: &OpenCall| call.does(&asked.tool, &asked.summary);
        let at = self
            .open
            .iter()
            .rposition(|call| does(call) && call.request.is_none())
            .or_else(|| self.open.iter().rposition(does));
        if let Some(at) = at {
            let mut call = self.open.remove(at);
            call.request = waiting.cloned();
            self.open.push(call);
        }
    }

    fn forget_requests(&mut self) {
        for call in &mut self.open {
            call.request = None;
        }
    }
}
