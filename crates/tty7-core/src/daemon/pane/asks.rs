//! Whether the pane's agent still waits for the user, where its hooks tell its
//! calls apart.
//!
//! An agent that makes several calls at once can have a dialog open for one
//! while another ends. It puts its dialogs up one after the other, in the order
//! it asked, so nothing before the last request is open once that one is over,
//! and the last is the one that the pane shows. Of an agent that names no calls
//! nothing is known here, and any call that ends stands for the answer.

use crate::core::agent_hook_route::{
    HookEventName, HookPayload, HookSessionPlan, plan_hook_session,
};
use crate::core::agent_session::{AgentSessionEventKind, WaitingSummary};
use crate::daemon::agent_sessions::OpenCalls;

#[derive(Default)]
pub(super) struct AgentAsks {
    calls: OpenCalls,
    /// The request that was reported last.
    last: Option<String>,
    /// The agent itself said that the user ended the turn.
    pub(super) interrupted: bool,
}

/// What a report makes of the request that the pane shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Request {
    Open,
    /// It was, before this report.
    Over,
    Unknown,
}

impl AgentAsks {
    /// Take in a report about the pane's own agent.
    pub(super) fn follow(&mut self, report: &HookPayload, now: u64) -> Request {
        let was_open = self.is_open();
        match plan_hook_session(report) {
            // Of the wait and not of a call: the request it repeats stays.
            _ if report.event == HookEventName::Notification => {}
            // Nothing to go by but the time, and a dialog can be open all the
            // same. So it is not taken in, and ends the request with its end.
            _ if report.event == HookEventName::ToolStart && self.calls.later_ones_begin(now) => {}
            HookSessionPlan::Events { events, asks, .. } => {
                for event in &events {
                    let request = request(event, now);
                    self.calls
                        .follow(event, asks.as_ref(), request.as_ref(), now);
                    if let Some(request) = request {
                        self.last = request.request_id;
                    }
                }
            }
            HookSessionPlan::CallsOver => self.calls.batch_over(),
            HookSessionPlan::Start { .. } | HookSessionPlan::End { .. } => *self = Self::default(),
            HookSessionPlan::Ignore => {}
        }
        match self.is_open() {
            true => Request::Open,
            false if was_open => Request::Over,
            false => Request::Unknown,
        }
    }

    /// A report came that does not say which call it is about.
    pub(super) fn forget_calls(&mut self) {
        *self = Self {
            interrupted: self.interrupted,
            ..Self::default()
        };
    }

    fn is_open(&self) -> bool {
        let last = self.last.as_deref();
        last.is_some_and(|request| self.calls.request(request).is_some())
    }
}

fn request(event: &AgentSessionEventKind, now: u64) -> Option<WaitingSummary> {
    let AgentSessionEventKind::Waiting {
        kind,
        summary,
        request_id,
    } = event
    else {
        return None;
    };
    Some(WaitingSummary {
        kind: *kind,
        summary: summary.clone(),
        request_id: request_id.clone(),
        since_ms: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_hook_route::parse_hook_payload;
    use serde_json::{Value, json};

    /// Claude in a pane, by the clock of the test.
    struct Agent {
        asks: AgentAsks,
        now: u64,
    }

    impl Agent {
        fn new() -> Self {
            Self {
                asks: AgentAsks::default(),
                now: 100_000,
            }
        }

        fn says(&mut self, report: Value) -> Request {
            let report = parse_hook_payload(report.to_string().as_bytes()).unwrap();
            self.asks.follow(&report, self.now)
        }

        fn call(&mut self, event: &str, id: &str, does: &str) -> Request {
            self.says(json!({
                "agent": "claude", "event": event, "tool_name": "Bash",
                "tool_summary": does, "call": { "id": id },
            }))
        }

        fn starts(&mut self, id: &str, does: &str) -> Request {
            self.call("tool-start", id, does)
        }

        fn ends(&mut self, id: &str, does: &str) -> Request {
            self.call("tool-complete", id, does)
        }

        fn asks(&mut self, does: &str) -> Request {
            self.says(json!({
                "agent": "claude", "event": "permission-request", "tool_name": "Bash",
                "tool_summary": does, "request_id": format!("ask-{does}"),
            }))
        }

        fn batch_ends(&mut self) -> Request {
            self.says(json!({ "agent": "claude", "event": "tool-batch-end" }))
        }
    }

    #[test]
    fn the_last_request_is_the_one_that_counts() {
        let mut agent = Agent::new();
        assert_eq!(agent.starts("a", "build"), Request::Unknown);
        assert_eq!(agent.asks("build"), Request::Open);
        assert_eq!(agent.starts("b", "test"), Request::Open);
        assert_eq!(agent.asks("test"), Request::Open);
        // Its dialog came up when the first was answered, whose call still runs.
        assert_eq!(agent.ends("b", "test"), Request::Over);
        assert_eq!(agent.ends("a", "build"), Request::Unknown);
    }

    #[test]
    fn a_failed_call_ends_the_request_it_made() {
        let mut agent = Agent::new();
        agent.starts("a", "build");
        agent.starts("b", "test");
        agent.asks("build");
        assert_eq!(agent.call("tool-end", "b", "test"), Request::Open);
        assert_eq!(agent.call("tool-end", "a", "build"), Request::Over);
    }

    /// Whichever of the two asked, and one that was not told of can be it.
    #[test]
    fn a_call_that_may_be_the_one_that_asks_ends_the_request() {
        let mut agent = Agent::new();
        agent.starts("a", "date");
        agent.starts("b", "date");
        agent.asks("date");
        assert_eq!(agent.ends("a", "date"), Request::Over);

        for unknown in [json!({ "id": "c" }), Value::Null] {
            let mut agent = Agent::new();
            agent.starts("a", "build");
            agent.asks("build");
            let end = json!({
                "agent": "claude", "event": "tool-complete", "tool_name": "Bash",
                "tool_summary": "test", "call": unknown,
            });
            assert_eq!(agent.says(end), Request::Over);
        }

        // Hooks from before the start of a call was reported.
        let mut agent = Agent::new();
        assert_eq!(agent.asks("build"), Request::Unknown);
        assert_eq!(agent.ends("b", "test"), Request::Unknown);
    }

    /// The user refused and said what to do instead. Without a report of that
    /// the next call to end is the first sign of it, and one that only begins
    /// can have been long in the writing.
    #[test]
    fn a_later_call_ends_the_request_with_its_end() {
        let mut agent = Agent::new();
        agent.starts("a", "build");
        agent.asks("build");
        agent.now += 10_000;
        assert_eq!(agent.starts("b", "test"), Request::Open);
        assert_eq!(agent.ends("b", "test"), Request::Over);
    }

    #[test]
    fn a_claude_that_says_when_all_calls_are_over_is_taken_at_its_word() {
        let mut agent = Agent::new();
        agent.starts("a", "ls");
        agent.ends("a", "ls");
        assert_eq!(agent.batch_ends(), Request::Unknown);
        agent.starts("b", "build");
        agent.asks("build");
        agent.now += 10_000;
        agent.starts("c", "test");
        assert_eq!(agent.ends("c", "test"), Request::Open);
        assert_eq!(agent.batch_ends(), Request::Over);
    }

    #[test]
    fn a_new_prompt_and_another_session_forget_what_was_asked() {
        for event in ["prompt-submit", "stop", "session-start", "session-end"] {
            let mut agent = Agent::new();
            agent.starts("a", "build");
            agent.asks("build");
            let over = agent.says(json!({ "agent": "claude", "event": event }));
            assert_eq!(over, Request::Over, "{event}");
        }
    }

    /// Pi says itself when a question is answered, and Codex names no calls of
    /// the agent in the pane.
    #[test]
    fn of_other_agents_nothing_is_known() {
        for (agent, start) in [("pi", true), ("codex", false)] {
            let mut asks = AgentAsks::default();
            let mut says = |event: &str, call: Value| {
                let report = json!({
                    "agent": agent, "event": event, "tool_name": "bash",
                    "tool_summary": "make", "call": call, "request_id": "ask",
                });
                let report = parse_hook_payload(report.to_string().as_bytes()).unwrap();
                asks.follow(&report, 1)
            };
            if start {
                says("tool-start", json!({ "id": "a" }));
            }
            assert_eq!(says("permission-request", Value::Null), Request::Unknown);
            assert_eq!(says("tool-complete", Value::Null), Request::Unknown);
        }
    }
}
