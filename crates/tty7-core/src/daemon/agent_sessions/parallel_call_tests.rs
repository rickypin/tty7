//! A subagent that makes several tool calls at once: what a report of one says
//! about a request that another one waits for.

use super::*;
use crate::core::agent_hook_route::parse_hook_payload;
use crate::core::machine::PaneSeed;
use crate::host::local::LocalHost;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

const PANE: u64 = 42;

/// Claude in a pane, with one subagent whose hooks report.
struct Subagent {
    registry: Arc<AgentSessionRegistry>,
    store: Arc<MachineStore>,
    now: Arc<AtomicU64>,
    _dir: tempfile::TempDir,
}

/// A tool call of the subagent: its id, its tool and what the hook says it does.
#[derive(Clone, Copy)]
struct Call(&'static str, &'static str, &'static str);

const A: Call = Call("toolu_a", "WebFetch", "https://a.example");
const B: Call = Call("toolu_b", "WebFetch", "https://b.example");
const C: Call = Call("toolu_c", "Bash", "make check");

impl Subagent {
    fn new() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let store = MachineStore::open(dir.path().join("machine.json"));
        let ws = store
            .workspace_create(None, Some("one".into()), None)
            .unwrap();
        store
            .tab_create(ws.id, None, PaneSeed::bare(PANE), None, None)
            .unwrap();
        let now = Arc::new(AtomicU64::new(100_000));
        let clock = Arc::clone(&now);
        Self {
            registry: AgentSessionRegistry::with_clock(Arc::clone(&store), 60, move || {
                clock.load(Ordering::SeqCst)
            }),
            store,
            now,
            _dir: dir,
        }
    }

    /// A subagent that has begun these calls together.
    fn with(calls: &[Call]) -> Self {
        let agent = Self::new();
        for call in calls {
            agent.starts(*call);
        }
        agent
    }

    fn later(&self, ms: u64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    /// A report as the hook writes it, with what `more` adds or takes away.
    fn report(&self, event: &str, call: Option<Call>, more: Value) -> HookPayload {
        let mut body = json!({
            "event": event, "agent": "claude", "session_id": "main", "agent_id": "a1",
        });
        if let Some(Call(id, tool, summary)) = call {
            body["tool_name"] = tool.into();
            body["tool_summary"] = summary.into();
            body["summary"] = summary.into();
            if event.starts_with("tool-") {
                body["call"] = json!({ "id": id });
            }
        }
        for (key, value) in more.as_object().unwrap() {
            body[key] = value.clone();
        }
        parse_hook_payload(body.to_string().as_bytes()).unwrap()
    }

    fn apply(&self, payload: &HookPayload) {
        let child = HookChildRoute {
            pane: Some(PANE),
            parent: ParentRef::Pane { pane: PANE },
            agent: "claude".into(),
            external_id: Some("main".into()),
            external_sub_id: Some("a1".into()),
            title: None,
            cwd: None,
        };
        let capabilities = SessionCapabilities {
            decision_via_hook: payload.decision_via_hook,
            input_channel: false,
        };
        self.registry
            .apply_hook_child_with_capabilities(
                &child,
                &plan_hook_session(payload),
                capabilities,
                &*LocalHost::shared(),
            )
            .unwrap();
    }

    fn says(&self, event: &str) {
        self.apply(&self.report(event, None, json!({})));
    }

    fn starts(&self, call: Call) {
        self.apply(&self.report("tool-start", Some(call), json!({})));
    }

    fn ends(&self, call: Call) {
        self.apply(&self.report("tool-complete", Some(call), json!({})));
    }

    /// The report of a request about `call`. Like Claude's, it does not name it.
    fn request(&self, request: &str, call: Call) -> HookPayload {
        let Call(_, tool, summary) = call;
        let more = json!({
            "prompt": {
                "id": format!("made-up-{request}"),
                "kind": "permission", "tool": tool, "summary": summary,
            },
            "request_id": request,
            "decision_via_hook": true,
            "operation": { "tool": tool, "text": summary, "complete": true },
        });
        self.report("permission-request", Some(call), more)
    }

    fn holds(&self, payload: &HookPayload) -> Option<PendingDecisionWait> {
        self.registry
            .begin_pending_decision_from_hook(self.row().id, payload, PANE, 1)
    }

    fn asks(&self, request: &str, call: Call) -> PendingDecisionWait {
        let payload = self.request(request, call);
        self.apply(&payload);
        self.holds(&payload).expect("the hook waits for an answer")
    }

    fn decide(
        &self,
        request: &str,
        decision: AgentSessionDecision,
    ) -> Result<AgentSessionDecisionAck, AgentSessionError> {
        self.registry.decide(self.row().id, request, decision)
    }

    fn row(&self) -> AgentSessionSummary {
        let machine = self.store.machine();
        let [row] = &machine.workspaces[0].agent_sessions[..] else {
            panic!("one row: {:#?}", machine.workspaces[0].agent_sessions);
        };
        row.clone()
    }

    /// The request the row shows, which the page has the operation of.
    #[track_caller]
    fn shows(&self, request: &str) {
        let row = self.row();
        assert_eq!(row.status, AgentStatus::Waiting);
        let shown = row.waiting.and_then(|waiting| waiting.request_id);
        assert_eq!(shown.as_deref(), Some(request));
    }

    #[track_caller]
    fn can_be_answered(&self, request: &str) {
        self.shows(request);
        let log = self.registry.log(self.row().id, None).unwrap();
        let operation = log.operation.map(|operation| operation.request_id);
        assert_eq!(operation.as_deref(), Some(request));
    }

    #[track_caller]
    fn works(&self) {
        let row = self.row();
        assert_eq!((row.status, row.waiting), (AgentStatus::Working, None));
    }
}

/// What the hook was told, without waiting for it: `None` while it still waits.
fn told(wait: &PendingDecisionWait) -> Option<Option<AgentSessionDecision>> {
    let state = wait.slot.state.lock().unwrap();
    state.done.then_some(state.decision)
}

const ALLOW: AgentSessionDecision = AgentSessionDecision::Allow;
const DENY: AgentSessionDecision = AgentSessionDecision::Deny;

#[test]
fn a_call_made_together_with_the_one_that_asks_leaves_the_request_alone() {
    let agent = Subagent::with(&[A, B]);
    let wait = agent.asks("ask-a", A);
    let asked = agent.row();
    // One that the agent was still writing when the first one asked.
    agent.later(1_000);
    agent.starts(C);
    agent.can_be_answered("ask-a");
    agent.later(30_000);
    agent.ends(B);
    agent.ends(C);
    agent.can_be_answered("ask-a");
    assert_eq!(told(&wait), None);

    let row = agent.row();
    assert_eq!(row.waiting, asked.waiting, "still the same wait");
    assert!(row.revision > asked.revision, "the page has more to show");
    let entries = agent.registry.log(row.id, None).unwrap().entries;
    let ended = entries.iter().filter(|entry| {
        matches!(
            entry.event,
            AgentSessionEventKind::Activity {
                phase: crate::core::agent_session::ActivityPhase::End,
                ..
            }
        )
    });
    assert_eq!(ended.count(), 2);

    agent.decide("ask-a", ALLOW).unwrap();
    assert_eq!(told(&wait), Some(Some(ALLOW)));
    agent.works();
}

/// Allowed or failed: the call that asked is over, so somebody has answered.
#[test]
fn the_end_of_the_call_that_asked_ends_the_request() {
    let agent = Subagent::with(&[A, B]);
    let wait = agent.asks("ask-a", A);
    // What a tool gets can be changed where the user is asked.
    agent.ends(Call(A.0, A.1, "https://a.example/other"));
    agent.works();
    assert_eq!(told(&wait), Some(None));
    assert!(agent.decide("ask-a", ALLOW).is_err());
    agent.ends(B);
    agent.works();
}

/// No hook tells of a refusal in the agent itself. The next call does: an agent
/// makes it once it has the results of all it made together.
#[test]
fn a_request_refused_in_the_agent_does_not_outlive_the_next_call() {
    let agent = Subagent::with(&[A, B]);
    let wait = agent.asks("ask-a", A);
    agent.ends(B);
    agent.shows("ask-a");
    agent.later(20_000);
    agent.starts(C);
    agent.works();
    assert_eq!(told(&wait), Some(None));
    agent.ends(C);
    agent.works();
}

/// The same when it is so quick that its next call could have been made
/// together with the one that was refused: then the one after that tells.
#[test]
fn a_request_refused_at_once_goes_with_the_call_after_the_next() {
    let agent = Subagent::with(&[A]);
    let wait = agent.asks("ask-a", A);
    agent.later(2_500);
    agent.starts(B);
    agent.later(2_500);
    agent.ends(B);
    agent.shows("ask-a");
    agent.starts(C);
    agent.works();
    assert_eq!(told(&wait), Some(None));
}

#[test]
fn the_end_of_a_turn_a_prompt_and_the_end_of_the_subagent_end_every_request() {
    for (event, status) in [
        ("stop", AgentStatus::Done),
        ("prompt-submit", AgentStatus::Working),
        ("subagent-stop", AgentStatus::Done),
    ] {
        let agent = Subagent::with(&[A, B]);
        let waits = [agent.asks("ask-a", A), agent.asks("ask-b", B)];
        agent.says(event);
        let row = agent.row();
        assert_eq!((row.status, row.waiting), (status, None), "{event}");
        assert_eq!(waits.each_ref().map(told), [Some(None); 2], "{event}");
        // What they leave behind does not hold up a later request.
        agent.starts(C);
        agent.asks("ask-c", C);
        agent.ends(C);
        agent.works();
    }
}

/// A hook from before calls had ids, a request about a call that nobody
/// reported, and the end of one that nobody saw begin: nothing says that they
/// are about different calls, so a report of a call counts as the answer.
#[test]
fn without_word_of_which_call_it_is_any_call_ends_the_request() {
    let unnumbered = |agent: &Subagent, event| {
        agent.apply(&agent.report(event, Some(B), json!({ "call": null })));
    };

    let agent = Subagent::new();
    unnumbered(&agent, "tool-start");
    let wait = agent.asks("ask-a", A);
    unnumbered(&agent, "tool-complete");
    agent.works();
    assert_eq!(told(&wait), Some(None));

    let agent = Subagent::with(&[A]);
    let wait = agent.asks("ask-a", A);
    unnumbered(&agent, "tool-complete");
    agent.works();
    assert_eq!(told(&wait), Some(None));

    let agent = Subagent::with(&[B]);
    let wait = agent.asks("ask-a", A);
    agent.ends(B);
    agent.works();
    assert_eq!(told(&wait), Some(None));

    let agent = Subagent::with(&[A]);
    let wait = agent.asks("ask-a", A);
    agent.ends(B);
    agent.works();
    assert_eq!(told(&wait), Some(None));

    // Two that do the same: the one that is over can be the one that asked.
    let twin = Call("toolu_twin", A.1, A.2);
    for over in [A, twin] {
        let agent = Subagent::with(&[A, twin]);
        let wait = agent.asks("ask-a", A);
        agent.ends(over);
        agent.works();
        assert_eq!(told(&wait), Some(None));
    }
}

#[test]
fn of_two_requests_each_gets_its_own_answer_and_the_first_comes_back() {
    let agent = Subagent::with(&[A, B]);
    let first = agent.asks("ask-a", A);
    let since = agent.row().waiting.unwrap().since_ms;
    agent.later(500);
    let second = agent.asks("ask-b", B);
    agent.can_be_answered("ask-b");
    assert_eq!((told(&first), told(&second)), (None, None));

    let before = agent.row().revision;
    let ack = agent.decide("ask-b", ALLOW).unwrap();
    assert_eq!((told(&first), told(&second)), (None, Some(Some(ALLOW))));
    agent.can_be_answered("ask-a");
    let row = agent.row();
    assert_eq!(row.waiting.unwrap().since_ms, since);
    assert!(row.revision > before);
    assert_eq!(ack.revision, row.revision);

    // The end of the one that was allowed says nothing about the other.
    agent.later(5_000);
    agent.ends(B);
    agent.can_be_answered("ask-a");
    agent.decide("ask-a", DENY).unwrap();
    assert_eq!(told(&first), Some(Some(DENY)));
    agent.works();
}

/// The first one can have been on the screen when the second came, and the
/// answer to it carries its id.
#[test]
fn an_answer_to_the_earlier_request_is_for_that_one_alone() {
    let agent = Subagent::with(&[A, B]);
    let first = agent.asks("ask-a", A);
    let second = agent.asks("ask-b", B);
    agent.decide("ask-a", ALLOW).unwrap();
    assert_eq!((told(&first), told(&second)), (Some(Some(ALLOW)), None));
    agent.can_be_answered("ask-b");
    assert!(agent.decide("ask-a", ALLOW).is_err(), "answered once");
    assert!(agent.holds(&agent.request("ask-a", A)).is_none());
    assert_eq!(told(&second), None);
    agent.ends(A);
    agent.can_be_answered("ask-b");
    // Answered where the agent runs: there is no other to come back.
    agent.ends(B);
    agent.works();
    assert_eq!(told(&second), Some(None));

    // The later one is on the page before its hook waits for an answer.
    let agent = Subagent::with(&[A, B]);
    agent.asks("ask-a", A);
    let later = agent.request("ask-b", B);
    agent.apply(&later);
    agent.decide("ask-a", ALLOW).unwrap();
    agent.shows("ask-b");
    agent.later(10);
    agent.holds(&later).expect("the later request is held");
    agent.can_be_answered("ask-b");
    // It was there to be clicked on when the first was answered.
    agent.later(200);
    assert!(matches!(
        agent.decide("ask-b", ALLOW),
        Err(AgentSessionError::InvalidInput(_))
    ));
    agent.later(1_000);
    agent.decide("ask-b", ALLOW).unwrap();
}

/// The other request comes up where the one was that is answered, and what is
/// left of a double click is no answer to it.
#[test]
fn a_second_click_is_not_an_answer_to_the_other_request() {
    for (clicked, other) in [("ask-b", "ask-a"), ("ask-a", "ask-b")] {
        let agent = Subagent::with(&[A, B]);
        let [first, second] = [agent.asks("ask-a", A), agent.asks("ask-b", B)];
        agent.later(10_000);
        agent.decide(clicked, ALLOW).unwrap();
        agent.later(400);
        for answer in [ALLOW, DENY] {
            assert!(matches!(
                agent.decide(other, answer),
                Err(AgentSessionError::InvalidInput(_))
            ));
        }
        let open = [&first, &second].map(|wait| told(wait).is_none());
        assert_eq!(open, [clicked == "ask-b", clicked == "ask-a"]);
        agent.can_be_answered(other);
        agent.later(600);
        agent.decide(other, ALLOW).unwrap();
        agent.works();
        // One that was not there to be clicked on is not held up.
        agent.later(100);
        agent.starts(C);
        let third = agent.asks("ask-c", C);
        agent.decide("ask-c", ALLOW).unwrap();
        assert_eq!(told(&third), Some(Some(ALLOW)));
    }
}

#[test]
fn an_earlier_request_still_needs_its_whole_operation_for_an_allow() {
    let agent = Subagent::with(&[A, B]);
    let mut part = agent.request("ask-a", A);
    part.operation.as_mut().unwrap().complete = false;
    agent.apply(&part);
    let first = agent.holds(&part).unwrap();
    let second = agent.asks("ask-b", B);
    assert!(matches!(
        agent.decide("ask-a", ALLOW),
        Err(AgentSessionError::InvalidInput(_))
    ));
    assert_eq!((told(&first), told(&second)), (None, None));
    agent.can_be_answered("ask-b");
}

/// The page shows one request of several, and what is asked last is what the
/// user has not seen yet.
#[test]
fn requests_come_back_in_the_opposite_order() {
    let agent = Subagent::with(&[A, B, C]);
    let waits = [("ask-b", B), ("ask-a", A), ("ask-c", C)].map(|(id, call)| agent.asks(id, call));
    for request in ["ask-c", "ask-a", "ask-b"] {
        agent.can_be_answered(request);
        agent.later(5_000);
        agent.decide(request, ALLOW).unwrap();
    }
    agent.works();
    assert_eq!(waits.each_ref().map(told), [Some(Some(ALLOW)); 3]);
}

/// Of two calls that do the same it is not known which one asks, only that both
/// do.
#[test]
fn requests_that_read_the_same_are_two() {
    let agent = Subagent::with(&[A, Call("toolu_twin", A.1, A.2)]);
    let [first, second] = [agent.asks("ask-1", A), agent.asks("ask-2", A)];
    agent.decide("ask-2", DENY).unwrap();
    assert_eq!((told(&first), told(&second)), (None, Some(Some(DENY))));
    agent.can_be_answered("ask-1");

    // One of the two calls is over, and it could have been either that asked
    // what is left.
    for over in [A, Call("toolu_twin", A.1, A.2)] {
        let agent = Subagent::with(&[A, Call("toolu_twin", A.1, A.2)]);
        let waits = [agent.asks("ask-1", A), agent.asks("ask-2", A)];
        agent.ends(over);
        agent.works();
        assert_eq!(waits.each_ref().map(told), [Some(None); 2]);
    }
}

/// More hooks than the daemon lets wait. The page shows the last request, so
/// that one has to be among those it can answer.
#[test]
fn the_first_of_too_many_requests_is_left_to_the_agent() {
    let agent = Subagent::new();
    let ids = ["ask-0", "ask-1", "ask-2", "ask-3", "ask-4"];
    let files = ["0.rs", "1.rs", "2.rs", "3.rs", "4.rs"];
    for file in files {
        agent.starts(Call(file, "Edit", file));
    }
    let mut waits = Vec::new();
    for (id, file) in ids.into_iter().zip(files) {
        waits.push(agent.asks(id, Call(file, "Edit", file)));
        agent.later(10);
    }
    assert_eq!(told(&waits[0]), Some(None));
    for n in (1..5).rev() {
        assert_eq!(told(&waits[n]), None, "{n}");
        agent.can_be_answered(ids[n]);
        agent.later(2_000);
        agent.decide(ids[n], ALLOW).unwrap();
    }
    agent.works();
}

/// A request about a call whose start did not get here is another one all the
/// same. A notification is not about a call, and ends what the row waited for.
#[test]
fn a_request_about_an_unknown_call_leaves_the_earlier_one_and_a_notification_does_not() {
    let agent = Subagent::with(&[A, C]);
    let first = agent.asks("ask-a", A);
    let second = agent.asks("ask-b", B);
    assert_eq!((told(&first), told(&second)), (None, None));
    agent.ends(C);
    assert_eq!((told(&first), told(&second)), (None, Some(None)));
    agent.can_be_answered("ask-a");

    agent.says("notification");
    assert_eq!(told(&first), Some(None));
    agent.starts(B);
    agent.works();
}

/// Each request is a report first and is held after that, by its own thread.
#[test]
fn two_requests_at_the_same_moment_are_both_held() {
    let agent = Subagent::with(&[A, B]);
    let [a, b] = [agent.request("ask-a", A), agent.request("ask-b", B)];
    agent.apply(&a);
    agent.apply(&b);
    let first = agent.holds(&a).expect("the first is held");
    let second = agent.holds(&b).expect("the second is held");
    agent.can_be_answered("ask-b");
    agent.decide("ask-b", DENY).unwrap();
    agent.can_be_answered("ask-a");
    agent.later(5_000);
    agent.decide("ask-a", ALLOW).unwrap();
    assert_eq!(
        (told(&first), told(&second)),
        (Some(Some(ALLOW)), Some(Some(DENY)))
    );

    // One that comes too late for that is left to the agent.
    let agent = Subagent::with(&[A, B]);
    let [a, b] = [agent.request("ask-a", A), agent.request("ask-b", B)];
    agent.apply(&a);
    agent.apply(&b);
    agent.holds(&b).expect("the second is held");
    agent.decide("ask-b", ALLOW).unwrap();
    assert!(agent.holds(&a).is_none());
    agent.works();
}

#[test]
fn an_earlier_request_goes_with_its_call_and_with_the_next_calls() {
    // Answered in the agent.
    let agent = Subagent::with(&[A, B]);
    let first = agent.asks("ask-a", A);
    let second = agent.asks("ask-b", B);
    agent.ends(A);
    assert_eq!((told(&first), told(&second)), (Some(None), None));
    agent.decide("ask-b", ALLOW).unwrap();
    agent.works();

    // The later one, and the first still waits.
    let agent = Subagent::with(&[A, B]);
    let first = agent.asks("ask-a", A);
    let second = agent.asks("ask-b", B);
    agent.later(20_000);
    agent.ends(B);
    assert_eq!((told(&first), told(&second)), (None, Some(None)));
    agent.can_be_answered("ask-a");

    // Both refused there.
    let agent = Subagent::with(&[A, B]);
    let first = agent.asks("ask-a", A);
    let second = agent.asks("ask-b", B);
    agent.later(20_000);
    agent.starts(C);
    agent.works();
    assert_eq!((told(&first), told(&second)), (Some(None), Some(None)));
}

/// A request that nobody holds any more is asked by the agent alone. The row
/// says so for as long as it is the one it shows, and does not go back to it.
#[test]
fn a_request_whose_time_is_up_is_shown_and_not_brought_back() {
    let agent = Subagent::with(&[A, B, C]);
    let first = agent.asks("ask-a", A);
    agent.later(61_000);
    agent.registry.sweep_expired();
    agent
        .registry
        .expire_pending_decisions_at(agent.now.load(Ordering::SeqCst));
    assert_eq!(told(&first), Some(None));
    agent.ends(C);
    agent.shows("ask-a");
    let second = agent.asks("ask-b", B);
    agent.decide("ask-b", ALLOW).unwrap();
    assert_eq!(told(&second), Some(Some(ALLOW)));
    agent.works();

    // Also when nobody has looked at the clock since.
    let agent = Subagent::with(&[A, B]);
    agent.asks("ask-a", A);
    agent.later(2_000);
    agent.asks("ask-b", B);
    agent.later(59_000);
    agent.ends(B);
    agent.works();
}

/// Claude can report a question twice: as the call that asks it, whose id the
/// first report has, and as a request for permission.
#[test]
fn a_question_asked_twice_is_one_request() {
    let question = Call("toolu_q", "AskUserQuestion", "");
    let ask = |agent: &Subagent, event: &str, id: &str, request: &str| {
        let more = json!({
            "tool_summary": null, "summary": null,
            "prompt": {
                "id": id, "kind": "question",
                "questions": [{ "text": "Which one?", "options": [] }],
            },
            "request_id": request,
            "decision_via_hook": true,
            "operation": { "tool": "AskUserQuestion", "text": "{}", "complete": true },
        });
        let payload = agent.report(event, Some(question), more);
        agent.apply(&payload);
        agent.holds(&payload)
    };
    let agent = Subagent::with(&[B]);
    let first = ask(&agent, "question-asked", "toolu_q", "ask-1").unwrap();
    agent.starts(C);
    agent.ends(B);
    agent.can_be_answered("ask-1");
    let second = ask(&agent, "permission-request", "made-up", "ask-2").unwrap();
    assert_eq!(told(&first), Some(None), "it is the same question");
    agent.shows("ask-2");
    agent.ends(C);
    agent.shows("ask-2");
    // Claude has the question up by now, and there is no answer to approve it
    // with.
    assert!(matches!(
        agent.decide("ask-2", ALLOW),
        Err(AgentSessionError::InvalidInput(_))
    ));
    agent.decide("ask-2", DENY).unwrap();
    assert_eq!(told(&second), Some(Some(DENY)));
    agent.works();
}

/// The agent says when all that it made together is over. Until then it makes no
/// other calls, however long the model takes to write one.
#[test]
fn a_call_that_was_long_in_the_writing_leaves_the_request_alone() {
    let agent = Subagent::with(&[C]);
    agent.ends(C);
    agent.says("tool-batch-end");
    agent.starts(A);
    let wait = agent.asks("ask-a", A);
    agent.later(20_000);
    agent.starts(B);
    agent.ends(B);
    assert_eq!(told(&wait), None);
    agent.can_be_answered("ask-a");
    let log = agent.registry.log(agent.row().id, None).unwrap().entries;
    agent.says("tool-batch-end");
    agent.works();
    assert_eq!(told(&wait), Some(None));
    let after = agent.registry.log(agent.row().id, None).unwrap().entries;
    assert_eq!(after, log, "nothing happened that is to be read");
}

/// Only a wait is over with the calls: no row comes back or into being.
#[test]
fn the_end_of_all_calls_changes_nothing_else() {
    let agent = Subagent::new();
    agent.says("tool-batch-end");
    assert!(
        agent.store.machine().workspaces[0]
            .agent_sessions
            .is_empty()
    );
    agent.starts(A);
    for before in ["tool-start", "stop", "subagent-stop"] {
        agent.says(before);
        let row = agent.row();
        agent.later(1_000);
        agent.says("tool-batch-end");
        assert_eq!(agent.row(), row, "{before}");
    }
}

/// Calls that were refused or interrupted have no end that anyone reports.
#[test]
fn calls_without_an_end_do_not_pile_up() {
    let known = |agent: &Subagent| {
        let inner = agent.registry.inner.lock().unwrap();
        inner.calls.values().map(OpenCalls::len).sum::<usize>()
    };
    let agent = Subagent::with(&[A]);
    agent.asks("ask-a", A);
    for n in 0..200 {
        let id = format!("toolu_{n}");
        let call = json!({ "call": { "id": id } });
        agent.apply(&agent.report("tool-start", Some(B), call));
    }
    agent.can_be_answered("ask-a");
    assert_eq!(known(&agent), 64);
    agent.says("stop");
    assert_eq!(known(&agent), 0);

    let agent = Subagent::with(&[A, B]);
    agent.says("subagent-stop");
    assert!(agent.registry.inner.lock().unwrap().calls.is_empty());

    let agent = Subagent::with(&[A, B]);
    agent.registry.forget_workspace(agent.row().workspace);
    assert!(agent.registry.inner.lock().unwrap().calls.is_empty());
}
