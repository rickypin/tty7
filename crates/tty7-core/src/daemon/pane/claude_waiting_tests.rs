//! What a pane that runs Claude, and the rows of its subagents, show while
//! something waits for the user. The hooks are those Claude Code 2.1.358 ran,
//! with other paths and ids.

use super::tests::sessions_of_pane_one;
use super::*;
use crate::core::agent_hooks::claude_hook_report;
use crate::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionIdentity, AgentSessionSummary, ParentRef,
    ReportedBy, WaitingKind,
};
use crate::core::cli_agent::{AgentPromptKind, AgentSessionState, AgentStatus};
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
