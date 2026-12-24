//! What a pane that runs Claude, and the rows of its subagents, show while
//! something waits for the user. The hooks are those Claude Code 2.1.358 ran,
//! with other paths and ids.

use super::tests::sessions_of_pane_one;
use super::*;
use crate::core::agent_hooks::claude_hook_report;
use crate::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionIdentity, AgentSessionSummary, ParentRef,
    ReportedBy, SessionPhase, WaitingKind,
};
use crate::core::cli_agent::{
    AgentPromptKind, AgentSessionState, AgentStatus, parse_agent_event_body,
};
use crate::core::machine::MachineStore;
use crate::daemon::agent_sessions::{AgentSessionRegistry, PendingDecisionWait};
use crate::daemon::control::AgentSessionReport;
use serde_json::{Value, json};
use std::time::Instant;

const HOOKS: &str = include_str!("../../../tests/fixtures/agent_stream/claude_waiting_hooks.jsonl");

/// The hooks of one of the recorded runs.
fn recorded(case: &str) -> Vec<Value> {
    let hooks: Vec<_> = HOOKS
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["case"] == case)
        .map(|line| line["hook"].clone())
        .collect();
    assert!(!hooks.is_empty(), "{case}");
    hooks
}

fn is(hook: &Value, event: &str) -> bool {
    hook["hook_event_name"] == event
}

fn asks_for(hook: &Value, file: &str) -> bool {
    let path = hook["tool_input"]["file_path"].as_str();
    path.is_some_and(|path| path.ends_with(file))
}

fn of_subagent(hook: &Value) -> bool {
    hook.get("agent_id").is_some()
}

/// A run as an agent has it whose subagent works in the foreground: it is still
/// in the turn that waits for it.
fn in_foreground(case: &str) -> Vec<Value> {
    let mut hooks = recorded(case);
    let stop = hooks.iter().position(|hook| is(hook, "Stop")).unwrap();
    hooks.remove(stop);
    hooks
}

struct Claude {
    pane: Arc<DaemonPane>,
    shell: u32,
    sessions: Arc<AgentSessionRegistry>,
    store: Arc<MachineStore>,
    _dir: tempfile::TempDir,
}

impl Drop for Claude {
    fn drop(&mut self) {
        self.pane.kill();
    }
}

impl Claude {
    fn new() -> Self {
        let (dir, store, sessions) = sessions_of_pane_one();
        let pane = DaemonPane::spawn(
            1,
            Some(PathBuf::from("/")),
            WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 16,
            },
            Some(ShellSpec {
                program: "sh".into(),
                args: vec!["-c".into(), "exec cat".into()],
                args_are_tty7_defaults: false,
            }),
            None,
            None,
            None,
            false,
            || {},
        )
        .expect("spawn pane");
        let shell = pane.pty().and_then(|p| p.shell_pid).expect("shell pid");
        Self {
            pane,
            shell,
            sessions,
            store,
            _dir: dir,
        }
    }

    /// Claude runs its hooks for this. Gives what holds the hook, if anything
    /// does.
    fn runs(&self, hook: &Value) -> Option<PendingDecisionWait> {
        let body = claude_hook_report(hook)?;
        self.pane
            .report_agent_event_routed_with_decision(self.shell, &body, Some(&self.sessions))
            .unwrap()
    }

    /// Replay `hooks` up to and with the first that `last` names. Gives the
    /// rest.
    #[track_caller]
    fn replay<'a>(&self, hooks: &'a [Value], last: impl Fn(&Value) -> bool) -> &'a [Value] {
        let end = hooks.iter().position(last).expect("in the run") + 1;
        for hook in &hooks[..end] {
            self.runs(hook);
        }
        &hooks[end..]
    }

    fn session(&self) -> AgentSessionState {
        let st = self.pane.state.lock().unwrap();
        st.agent_session.clone().expect("a session")
    }

    fn status(&self) -> AgentStatus {
        self.session().status
    }

    /// What the pane shows that Claude wants to do.
    fn asks(&self) -> Option<String> {
        match self.session().prompt?.kind {
            AgentPromptKind::Permission { summary, .. } => Some(summary),
            AgentPromptKind::Question { questions } => Some(questions[0].text.clone()),
        }
    }

    /// The row of a subagent, or of a session.
    fn row(&self, sub_id: Option<&str>) -> AgentSessionSummary {
        let machine = self.store.machine();
        let mut rows = machine.workspaces[0].agent_sessions.iter();
        rows.find(|row| row.external_sub_id.as_deref() == sub_id)
            .expect("a row")
            .clone()
    }
}

/// A later report about the same call, or the first where it is another one.
fn call(event: &str, id: &str, command: &str) -> Value {
    json!({
        "hook_event_name": event, "session_id": "main",
        "tool_name": "Bash", "tool_use_id": id,
        "tool_input": { "command": command },
    })
}

#[test]
fn an_answered_request_leaves_the_pane_waiting_for_the_other_one() {
    let claude = Claude::new();
    let hooks = recorded("two-requests");
    let rest = claude.replay(&hooks, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Waiting);
    assert_eq!(claude.asks().as_deref(), Some("/repo/two.txt"));
    assert_eq!(claude.session().activity, 1, "a call ended all the same");
    let rest = claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Working);
    assert_eq!(claude.asks(), None);
    claude.replay(rest, |hook| is(hook, "Stop"));
    let session = claude.session();
    assert_eq!((session.status, session.turns), (AgentStatus::Done, 1));
    assert!(!session.inferred);
}

/// Claude repeats a request that is open for some seconds, without its id.
#[test]
fn a_repeated_request_is_still_told_from_the_calls_that_end() {
    let claude = Claude::new();
    let hooks = recorded("two-requests");
    let both = |hook: &Value| is(hook, "PermissionRequest") && asks_for(hook, "two.txt");
    let rest = claude.replay(&hooks, both);
    claude.runs(&json!({
        "hook_event_name": "Notification", "session_id": "main",
        "message": "Claude needs your permission",
        "notification_type": "permission_prompt",
    }));
    claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Waiting);
    assert_eq!(claude.asks().as_deref(), Some("/repo/two.txt"));
}

#[test]
fn a_subagents_request_is_not_one_of_the_pane() {
    let claude = Claude::new();
    let hooks = in_foreground("subagent");
    let rest = claude.replay(&hooks, |hook| is(hook, "Notification"));
    assert_eq!(claude.status(), AgentStatus::Working);
    let row = claude.row(Some("a1"));
    assert_eq!(row.status, AgentStatus::Waiting);
    assert!(
        row.waiting
            .is_some_and(|waiting| waiting.request_id.is_some())
    );
    claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Working);
    assert_eq!(claude.row(Some("a1")).status, AgentStatus::Working);
}

/// The user approves a command, and it fails.
#[test]
fn a_request_is_over_when_its_call_fails() {
    let claude = Claude::new();
    let hooks = recorded("two-requests");
    let rest = claude.replay(&hooks, |hook| is(hook, "PostToolUse"));
    let mut last = rest[0].clone();
    last["hook_event_name"] = "PostToolUseFailure".into();
    last["error"] = "Exit code 1".into();
    claude.runs(&last);
    assert_eq!(claude.status(), AgentStatus::Working);
    assert_eq!(claude.asks(), None);
}

/// What is known of the calls ends with the agent, and when a report comes
/// through the terminal, which says less.
#[test]
fn without_the_calls_any_that_ends_is_the_answer() {
    let hooks = recorded("two-requests");
    let both = |hook: &Value| is(hook, "PermissionRequest") && asks_for(hook, "two.txt");
    let off_terminal = |claude: &Claude| {
        let asks = br#"{"agent":"claude","event":"permission-request","session_id":"main"}"#;
        let asks = parse_agent_event_body(asks).unwrap();
        claude.pane.apply_reported_agent_event(asks).unwrap();
    };
    let new_agent = |claude: &Claude| {
        let mut st = claude.pane.state.lock().unwrap();
        let (agent, session) = (st.agent, st.agent_session.clone());
        apply_agent(&mut st, None);
        assert_eq!(st.agent_session, None);
        (st.agent, st.agent_session) = (agent, session);
    };
    let changes: [&dyn Fn(&Claude); 2] = [&off_terminal, &new_agent];
    for change in changes {
        let claude = Claude::new();
        let rest = claude.replay(&hooks, both);
        change(&claude);
        assert_eq!(claude.status(), AgentStatus::Waiting);
        claude.replay(rest, |hook| is(hook, "PostToolUse"));
        assert_eq!(claude.status(), AgentStatus::Working);
    }
}

/// A Claude that asks for itself says so first hand, whoever else does.
#[test]
fn the_pane_asks_for_itself_next_to_its_subagent() {
    let claude = Claude::new();
    let hooks = in_foreground("subagent");
    let rest = claude.replay(&hooks, |hook| is(hook, "PermissionRequest"));
    claude.runs(&call("PreToolUse", "toolu_own", "make install"));
    claude.runs(&call("PermissionRequest", "toolu_own", "make install"));
    claude.replay(rest, |hook| is(hook, "PostToolBatch"));
    assert_eq!(claude.status(), AgentStatus::Waiting);
    assert_eq!(claude.asks().as_deref(), Some("make install"));
    claude.runs(&call("PostToolUse", "toolu_own", "make install"));
    assert_eq!(claude.status(), AgentStatus::Working);
}

/// A Claude that does not know `PermissionRequest` says in no other way that it
/// waits.
#[test]
fn a_notification_alone_is_a_wait() {
    let claude = Claude::new();
    let hooks = in_foreground("subagent");
    for hook in hooks.iter().filter(|hook| !is(hook, "PermissionRequest")) {
        claude.runs(hook);
        if is(hook, "Notification") {
            assert_eq!(claude.status(), AgentStatus::Waiting);
            break;
        }
    }
    claude.runs(&call("PostToolUse", "toolu_own", "date"));
    assert_eq!(claude.status(), AgentStatus::Working);
}

#[test]
fn a_refused_request_ends_the_turn_without_a_notice() {
    let claude = Claude::new();
    let hooks = recorded("refused");
    claude.replay(&hooks, |hook| is(hook, "Interrupt"));
    let over = claude.session();
    assert_eq!((over.status, over.turns), (AgentStatus::Done, 1));
    assert!(over.inferred, "nobody is told what they did themselves");
    assert_eq!(over.prompt, None);

    // Claude said so itself, so this is a report that came late.
    claude.runs(&call("PostToolUse", "toolu_9", "date"));
    let late = claude.session();
    assert_eq!((late.status, late.inferred), (AgentStatus::Done, true));

    claude.runs(&json!({ "hook_event_name": "UserPromptSubmit", "session_id": "main" }));
    claude.runs(&json!({ "hook_event_name": "Stop", "session_id": "main" }));
    let next = claude.session();
    assert_eq!((next.status, next.turns), (AgentStatus::Done, 2));
    assert!(!next.inferred);
}

#[test]
fn a_refused_subagent_works_on() {
    let claude = Claude::new();
    let hooks = in_foreground("subagent-refused");
    let rest = claude.replay(&hooks, |hook| is(hook, "Notification"));
    assert_eq!(claude.row(Some("a1")).status, AgentStatus::Waiting);
    let rest = claude.replay(rest, |hook| is(hook, "PostToolBatch"));
    let row = claude.row(Some("a1"));
    assert_eq!((row.status, row.waiting), (AgentStatus::Working, None));
    assert_eq!(claude.status(), AgentStatus::Working);

    // The last hooks of a subagent can come after the one that ends it.
    claude.replay(rest, |hook| is(hook, "SubagentStop"));
    let ended = claude.row(Some("a1"));
    let batch = hooks
        .iter()
        .find(|hook| is(hook, "PostToolBatch") && of_subagent(hook));
    claude.runs(batch.unwrap());
    assert_eq!(claude.row(Some("a1")), ended);
    assert_eq!(ended.phase, SessionPhase::Ended);
}

/// The row that someone made for the session of the pane.
fn row_of_the_pane(claude: &Claude) -> AgentSessionId {
    add_row(claude, "claude", None)
}

fn add_row(claude: &Claude, agent: &str, sub_id: Option<&str>) -> AgentSessionId {
    let identity = AgentSessionIdentity {
        parent: Some(ParentRef::Pane { pane: 1 }),
        agent: agent.into(),
        external_id: Some("main".into()),
        external_sub_id: sub_id.map(str::to_string),
        instance: None,
    };
    let start = AgentSessionReport::Start {
        id: None,
        identity,
        title: None,
        cwd: None,
        project_root: None,
        group: None,
        workspace: None,
        resumable: false,
        capabilities: Default::default(),
        reported_by: ReportedBy::Explicit,
    };
    let host = crate::host::local::LocalHost::shared();
    claude.sessions.report(start, &*host).unwrap().id
}

/// It gets the requests from the hooks of the pane, and hears from them as well
/// when one is over.
#[test]
fn a_row_of_the_same_session_follows_the_requests_of_the_pane() {
    let claude = Claude::new();
    row_of_the_pane(&claude);
    let shown = || {
        let waiting = claude.row(None).waiting;
        waiting.and_then(|waiting| waiting.summary)
    };
    let hooks = recorded("two-requests");
    let rest = claude.replay(&hooks, |hook| {
        is(hook, "PermissionRequest") && asks_for(hook, "two.txt")
    });
    claude.runs(&json!({
        "hook_event_name": "Notification", "session_id": "main",
        "message": "A server needs your input", "notification_type": "elicitation_dialog",
    }));
    assert_eq!(claude.sessions.pending_decision_count(), 2);
    let rest = claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.sessions.pending_decision_count(), 1);
    assert_eq!(shown().as_deref(), Some("/repo/two.txt"));
    claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.sessions.pending_decision_count(), 0);
    let row = claude.row(None);
    assert_eq!((row.status, row.waiting), (AgentStatus::Working, None));

    // Refused, by the user or with all that was asked, or the session is over.
    let hooks = recorded("refused");
    let ends = ["PostToolBatch", "SessionEnd"]
        .map(|event| json!({ "hook_event_name": event, "session_id": "main" }));
    let refused = hooks.iter().find(|hook| is(hook, "Interrupt")).unwrap();
    for end in ends.iter().chain([refused]) {
        let claude = Claude::new();
        row_of_the_pane(&claude);
        claude.replay(&hooks, |hook| is(hook, "PermissionRequest"));
        assert_eq!(claude.sessions.pending_decision_count(), 1);
        claude.runs(end);
        assert_eq!(claude.sessions.pending_decision_count(), 0, "{end}");
        assert_eq!(claude.row(None).waiting, None, "{end}");
    }
}

/// Whoever made the row says that it waits.
fn row_waits(claude: &Claude, id: AgentSessionId) {
    let event = AgentSessionReport::Event {
        id,
        event: AgentSessionEventKind::Waiting {
            kind: WaitingKind::Permission,
            summary: Some("deploy?".into()),
            request_id: Some("theirs".into()),
        },
        reported_by: Some(ReportedBy::Explicit),
    };
    let host = crate::host::local::LocalHost::shared();
    claude.sessions.report(event, &*host).unwrap();
}

/// Another hook changed what the call does, so nobody knows which one asks. One
/// that begins may have been made together with it.
#[test]
fn the_start_of_a_call_leaves_the_request_on_such_a_row() {
    let claude = Claude::new();
    row_of_the_pane(&claude);
    claude.runs(&json!({ "hook_event_name": "UserPromptSubmit", "session_id": "main" }));
    claude.runs(&call("PreToolUse", "toolu_1", "make"));
    let held = claude.runs(&call("PermissionRequest", "toolu_1", "nice make"));
    assert!(held.is_some());
    claude.runs(&call("PreToolUse", "toolu_2", "date"));
    assert_eq!(claude.sessions.pending_decision_count(), 1);
    assert_eq!(claude.row(None).status, AgentStatus::Waiting);
    claude.runs(&call("PostToolUse", "toolu_2", "date"));
    assert_eq!(claude.sessions.pending_decision_count(), 0);
    assert_eq!(claude.row(None).status, AgentStatus::Working);
}

/// What whoever made the row says it waits for is not the hooks' to end.
#[test]
fn a_wait_that_no_hook_reported_stays_on_the_row() {
    let claude = Claude::new();
    row_waits(&claude, row_of_the_pane(&claude));
    let row = claude.row(None);
    claude.runs(&json!({ "hook_event_name": "UserPromptSubmit", "session_id": "main" }));
    claude.runs(&call("PreToolUse", "toolu_1", "date"));
    claude.runs(&call("PostToolUse", "toolu_1", "date"));
    claude.runs(&json!({ "hook_event_name": "PostToolBatch", "session_id": "main" }));
    assert_eq!(claude.row(None), row);
}

/// A Claude that the agent of the pane runs has all of its reports on its row.
#[test]
fn a_claude_under_another_agent_waits_and_stops_on_its_row() {
    let runs = |claude: &Claude, hooks: &[Value], last: &dyn Fn(&Value) -> bool| {
        claude.runs(&json!({
            "hook_event_name": "UserPromptSubmit", "session_id": "outer", "agent_pid": 999_999,
        }));
        let mut hooks = hooks.to_vec();
        for hook in &mut hooks {
            hook["agent_pid"] = claude.shell.into();
        }
        claude.replay(&hooks, last).to_vec()
    };
    let claude = Claude::new();
    let rest = runs(&claude, &recorded("two-requests"), &|hook| {
        is(hook, "PermissionRequest") && asks_for(hook, "two.txt")
    });
    // It holds both of its requests, also when it says that one is open.
    claude.runs(&json!({
        "hook_event_name": "Notification", "session_id": "main", "agent_pid": claude.shell,
        "message": "Claude needs your permission", "notification_type": "permission_prompt",
    }));
    assert_eq!(claude.sessions.pending_decision_count(), 2);
    let rest = claude.replay(&rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.row(None).status, AgentStatus::Waiting);
    claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.row(None).status, AgentStatus::Working);

    let claude = Claude::new();
    runs(&claude, &recorded("refused"), &|hook| is(hook, "Interrupt"));
    assert_eq!(claude.row(None).status, AgentStatus::Done);
    assert_eq!(claude.status(), AgentStatus::Working, "the one in the pane");
}

/// The reports of a turn that is over, or that runs with nothing asked.
#[test]
fn the_end_of_all_calls_ends_a_wait_and_nothing_else() {
    let claude = Claude::new();
    let hook = |event: &str| json!({ "hook_event_name": event, "session_id": "main" });
    let generation = || claude.pane.state.lock().unwrap().agent_clock.generation;
    for event in ["SessionStart", "UserPromptSubmit", "Stop"] {
        claude.runs(&hook(event));
        let before = (claude.session(), generation());
        claude.runs(&hook("PostToolBatch"));
        claude.runs(&call("PostToolUseFailure", "toolu_1", "date"));
        assert_eq!((claude.session(), generation()), before, "{event}");
    }
    // Nor is there anything to interrupt.
    let done = claude.session();
    claude.runs(&hook("Interrupt"));
    assert_eq!(claude.session(), done);

    // A guess that the turn is over is for the agent's next report to correct.
    claude.runs(&hook("UserPromptSubmit"));
    let mut st = claude.pane.state.lock().unwrap();
    st.agent_session.as_mut().unwrap().assume_interrupted();
    drop(st);
    claude.runs(&hook("PostToolBatch"));
    let guessed = claude.session();
    assert_eq!(
        (guessed.status, guessed.inferred),
        (AgentStatus::Done, true)
    );
    claude.runs(&call("PostToolUse", "toolu_1", "date"));
    assert_eq!(claude.status(), AgentStatus::Working);
}

/// The request has no other end: a hook from before `Interrupt`, or a Claude
/// that lets the user say what to do instead.
#[test]
fn a_wait_of_the_pane_is_over_with_all_calls() {
    let claude = Claude::new();
    let hooks = recorded("refused");
    claude.replay(&hooks, |hook| is(hook, "PermissionRequest"));
    let long_ago = Instant::now().checked_sub(AGENT_STALE_AFTER * 2).unwrap();
    claude.pane.state.lock().unwrap().agent_clock.last_event = Some(long_ago);
    claude.runs(&json!({ "hook_event_name": "PostToolBatch", "session_id": "main" }));
    assert_eq!(claude.status(), AgentStatus::Working);
    assert_eq!(claude.asks(), None);
    claude.pane.expire_stale_agent(Some(&claude.sessions));
    assert_eq!(
        claude.status(),
        AgentStatus::Working,
        "it was heard of just now"
    );

    // A daemon that took over from the one that heard of the request.
    let claude = Claude::new();
    claude.replay(&hooks, |hook| is(hook, "PermissionRequest"));
    claude.pane.state.lock().unwrap().asks = AgentAsks::default();
    claude.runs(&json!({ "hook_event_name": "PostToolBatch", "session_id": "main" }));
    assert_eq!(claude.status(), AgentStatus::Working);
}

/// It is quiet for as long as nobody answers.
#[test]
fn a_turn_is_not_given_up_while_its_subagent_asks() {
    let claude = Claude::new();
    let hooks = in_foreground("subagent");
    let grows_old = || {
        let long_ago = Instant::now().checked_sub(AGENT_STALE_AFTER * 2).unwrap();
        claude.pane.state.lock().unwrap().agent_clock.last_event = Some(long_ago);
        claude.pane.expire_stale_agent(Some(&claude.sessions));
        claude.status()
    };
    let rest = claude.replay(&hooks, |hook| is(hook, "Notification"));
    assert_eq!(grows_old(), AgentStatus::Working);
    let rest = claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(grows_old(), AgentStatus::Idle);

    // Nor is it up to a subagent of anyone else's.
    row_waits(&claude, add_row(&claude, "codex", Some("c1")));
    claude.replay(rest, |hook| is(hook, "UserPromptSubmit"));
    assert_eq!(grows_old(), AgentStatus::Idle);
}

#[test]
fn a_question_is_one_wait_until_it_is_answered() {
    let claude = Claude::new();
    let hooks = recorded("question");
    let rest = claude.replay(&hooks, |hook| is(hook, "PreToolUse"));
    let asked = claude.session();
    let rest = claude.replay(rest, |hook| is(hook, "Notification"));
    assert_eq!(claude.session(), asked);
    let question = claude.asks();
    assert_eq!(question.as_deref(), Some("Do you prefer tea or coffee?"));
    claude.runs(&call("PreToolUse", "toolu_9", "date"));
    claude.runs(&call("PostToolUse", "toolu_9", "date"));
    assert_eq!(claude.session().prompt, asked.prompt);
    claude.replay(rest, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Working);
}

/// The hooks that Claude started with stay until it is started anew, and there
/// are older ones than those.
#[test]
fn hooks_that_name_no_calls_end_a_wait_with_any_call() {
    let claude = Claude::new();
    let hooks = recorded("two-requests");
    let old = |hook: &&Value| !is(hook, "PreToolUse") && !is(hook, "PostToolBatch");
    let hooks: Vec<_> = hooks.iter().filter(old).cloned().collect();
    claude.replay(&hooks, |hook| is(hook, "PostToolUse"));
    assert_eq!(claude.status(), AgentStatus::Working);
}
