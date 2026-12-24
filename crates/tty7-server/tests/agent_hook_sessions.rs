//! Phase 2d synthetic hook integration: Pi/Claude children after foreground
//! agent detection, Claude subagent nesting, parent pane isolation, traced
//! suppression, and ambiguous-report drops.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::{ControlClient, PaneClient};
use tty7_core::core::agent_session::{
    AgentSessionEventKind, AgentSessionIdentity, AgentSessionSummary, ParentRef, ReportedBy,
    SessionOutcome, SessionPhase, WaitingKind,
};
use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};
use tty7_core::core::machine::{MACHINE_FILE, Machine, PaneSeed};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{AgentSessionReport, ControlHello, ControlRequest, ReplyOk};
use tty7_core::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion, ShellSpec, WinSize};

const WAIT: Duration = Duration::from_secs(30);

/// Longer than the daemon lets a list of Claude's be late.
const LISTED_AFTER: Duration = Duration::from_millis(600);

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
    control_sock: PathBuf,
    pane_sock: PathBuf,
}

impl Daemon {
    fn start() -> Daemon {
        Self::start_in(tempfile::TempDir::new().unwrap())
    }

    fn start_with_config(config: &str) -> Daemon {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("config.json"), config).unwrap();
        Self::start_in(dir)
    }

    fn start_in(dir: tempfile::TempDir) -> Daemon {
        let control_sock = dir.path().join("control.sock");
        let pane_sock = dir.path().join("daemon.sock");
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"));
        let mut cmd = Command::new(&binary);
        cmd.arg("--daemon")
            .arg("--config-dir")
            .arg(dir.path())
            .env_clear()
            .env("HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("TTY7_DATA_DIR", dir.path())
            .env("TTY7_CONTROL_SOCK", &control_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(path) = std::env::var("PATH") {
            cmd.env("PATH", path);
        }
        let child = cmd.spawn().expect("start tty7-server --daemon");
        let daemon = Daemon {
            child,
            dir,
            control_sock,
            pane_sock,
        };
        daemon.await_ready();
        daemon
    }

    fn await_ready(&self) {
        let deadline = Instant::now() + WAIT;
        loop {
            let control = ControlClient::connect_at(
                &self.control_sock,
                &ControlHello::host_rpc("ready", "test"),
            )
            .is_ok();
            let pane = PaneClient::at(&self.pane_sock).version().is_ok();
            if control && pane {
                return;
            }
            assert!(Instant::now() < deadline, "daemon did not become ready");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn control(&self) -> ControlClient {
        ControlClient::connect_at(
            &self.control_sock,
            &ControlHello::host_rpc("phase2d", "test"),
        )
        .expect("control handshake")
    }

    fn panes(&self) -> PaneClient {
        PaneClient::at(&self.pane_sock)
    }

    fn machine_file(&self) -> PathBuf {
        self.dir.path().join(MACHINE_FILE)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn create_workspace(client: &ControlClient, name: &str) -> tty7_core::core::machine::Workspace {
    match client
        .request(ControlRequest::WorkspaceCreate {
            name: Some(name.into()),
            workspace: None,
        })
        .expect("create workspace")
    {
        ReplyOk::WorkspaceTree(workspace) => *workspace,
        other => panic!("expected WorkspaceTree, got {other:?}"),
    }
}

fn create_tab(client: &ControlClient, workspace: WorkspaceId, pane: u64, cwd: &Path) {
    let mut seed = PaneSeed::bare(pane);
    seed.cwd = Some(cwd.to_string_lossy().into_owned());
    match client
        .request(ControlRequest::TabCreate {
            workspace,
            at: None,
            pane: seed,
            tab: None,
        })
        .expect("create tab")
    {
        ReplyOk::TabTree(_) => {}
        other => panic!("expected TabTree, got {other:?}"),
    }
}

fn machine(client: &ControlClient) -> Machine {
    match client
        .request(ControlRequest::MachineGet)
        .expect("MachineGet")
    {
        ReplyOk::MachineTree(tree) => *tree,
        other => panic!("expected MachineTree, got {other:?}"),
    }
}

fn agent_states(client: &ControlClient) -> Vec<tty7_core::daemon::control::PaneAgentState> {
    match client
        .request(ControlRequest::AgentStates)
        .expect("AgentStates")
    {
        ReplyOk::AgentStates(states) => states,
        other => panic!("expected AgentStates, got {other:?}"),
    }
}

fn wait_file(path: &Path, what: &str) {
    let deadline = Instant::now() + WAIT;
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_until(mut check: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn sessions(tree: &Machine) -> Vec<AgentSessionSummary> {
    let mut out: Vec<_> = tree
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.agent_sessions.iter().cloned())
        .collect();
    out.sort_by_key(|session| (session.created_at, session.id));
    out
}

fn by_external<'a>(
    rows: &'a [AgentSessionSummary],
    external: &str,
    sub: Option<&str>,
) -> &'a AgentSessionSummary {
    rows.iter()
        .find(|session| {
            session.external_id.as_deref() == Some(external)
                && session.external_sub_id.as_deref() == sub
        })
        .unwrap_or_else(|| panic!("missing session {external}/{sub:?} in {rows:#?}"))
}

fn main_script(
    go: &Path,
    pi_go: &Path,
    sub_go: &Path,
    pi_script: &Path,
    claude_script: &Path,
) -> String {
    format!(
        r#"#!/bin/bash
HOOK={hook}
PI_SCRIPT={pi_script}
CLAUDE_SCRIPT={claude_script}
echo READY
while [[ ! -f {go} ]]; do sleep 0.05; done
printf '{{"v":1,"agent":"claude","event":"prompt-submit","session_id":"main-session","agent_pid":%d}}' "$$" | "$HOOK" agent-hook claude prompt-submit
touch {go}.main
while [[ ! -f {pi_go} ]]; do sleep 0.05; done
/bin/bash "$PI_SCRIPT" "$HOOK"
touch {pi_go}.done
while [[ ! -f {sub_go} ]]; do sleep 0.05; done
/bin/bash "$CLAUDE_SCRIPT" "$HOOK"
touch {sub_go}.done
while :; do sleep 0.2; done
"#,
        hook = quote(Path::new(env!("CARGO_BIN_EXE_tty7-server"))),
        pi_script = quote(pi_script),
        claude_script = quote(claude_script),
        go = quote(go),
        pi_go = quote(pi_go),
        sub_go = quote(sub_go),
    )
}

fn pi_child_script() -> String {
    r#"#!/bin/bash
HOOK="$1"
child="$$"
emit() { printf '%s' "$3" | "$HOOK" agent-hook "$1" "$2"; }
emit pi prompt-submit "$(printf '{"v":1,"agent":"pi","event":"prompt-submit","session_id":"pi-child","agent_pid":%d,"prompt":"child task"}' "$child")"
emit pi tool-start "$(printf '{"v":1,"agent":"pi","event":"tool-start","session_id":"pi-child","agent_pid":%d,"tool_name":"Run","tool_summary":"child tool"}' "$child")"
emit pi tool-end "$(printf '{"v":1,"agent":"pi","event":"tool-end","session_id":"pi-child","agent_pid":%d,"tool_name":"Run","tool_summary":"child tool end"}' "$child")"
emit pi stop "$(printf '{"v":1,"agent":"pi","event":"stop","session_id":"pi-child","agent_pid":%d,"summary":"child reply"}' "$child")"
emit pi session_shutdown "$(printf '{"v":1,"agent":"pi","event":"session_shutdown","session_id":"pi-child","agent_pid":%d}' "$child")"
# Ambiguous: a non-descendant agent_pid with a new session id on an established pane.
emit pi prompt-submit '{"v":1,"agent":"pi","event":"prompt-submit","session_id":"pi-ambiguous","agent_pid":999999,"prompt":"must not create"}'
# Traced bridge suppresses before reading stdin or reporting.
printf '{"v":1,"agent":"pi","event":"prompt-submit","session_id":"pi-traced","agent_pid":123}' | TTY7_TRACED=1 "$HOOK" agent-hook pi prompt-submit
"#
    .to_string()
}

fn claude_child_script() -> String {
    r#"#!/bin/bash
HOOK="$1"
child="$$"
emit() { printf '%s' "$3" | "$HOOK" agent-hook "$1" "$2"; }
emit claude subagent-start "$(printf '{"v":1,"agent":"claude","event":"subagent-start","session_id":"main-session","agent_id":"side-1","agent_type":"Explore","is_sidechain":true,"isSidechain":true,"agent_pid":%d}' "$child")"
emit claude tool-start "$(printf '{"v":1,"agent":"claude","event":"tool-start","session_id":"main-session","agent_id":"side-1","is_sidechain":true,"tool_name":"Read","tool_summary":"read README","agent_pid":%d}' "$child")"
emit claude permission-request "$(printf '{"v":1,"agent":"claude","event":"permission-request","session_id":"main-session","agent_id":"side-1","is_sidechain":true,"tool_name":"Read","tool_summary":"allow read","agent_pid":%d}' "$child")"
emit claude stop "$(printf '{"v":1,"agent":"claude","event":"stop","session_id":"main-session","agent_id":"side-1","is_sidechain":true,"agent_pid":%d}' "$child")"
emit claude subagent-stop "$(printf '{"v":1,"agent":"claude","event":"subagent-stop","session_id":"main-session","agent_id":"side-1","is_sidechain":true,"agent_pid":%d}' "$child")"
emit claude subagent-start "$(printf '{"v":1,"agent":"claude","event":"subagent-start","session_id":"main-session","agent_id":"side-2","agent_type":"Plan","is_sidechain":true,"agent_pid":%d}' "$child")"
emit claude subagent-stop "$(printf '{"v":1,"agent":"claude","event":"subagent-stop","session_id":"main-session","agent_id":"side-2","is_sidechain":true,"agent_pid":%d}' "$child")"
# Overlong identity: rejected and acknowledged, never clipped into a row.
long_id="$(printf 'x%.0s' {1..300})"
emit claude subagent-start "$(printf '{"v":1,"agent":"claude","event":"subagent-start","session_id":"main-session","agent_id":"%s","agent_type":"Collide","is_sidechain":true,"agent_pid":%d}' "$long_id" "$child")"
"#
    .to_string()
}

#[test]
fn synthetic_pi_and_claude_hooks_route_children_without_touching_the_parent_pane() {
    let daemon = Daemon::start();
    let client = daemon.control();
    assert!(client.supports_agent_sessions());
    let ws = create_workspace(&client, "work");

    let go = daemon.dir.path().join("go");
    let pi_go = daemon.dir.path().join("pi-go");
    let sub_go = daemon.dir.path().join("sub-go");
    let pi_script = daemon.dir.path().join("pi-child.sh");
    let claude_script = daemon.dir.path().join("claude-child.sh");
    let main_script_path = daemon.dir.path().join("main.sh");
    std::fs::write(&pi_script, pi_child_script()).unwrap();
    std::fs::write(&claude_script, claude_child_script()).unwrap();
    std::fs::write(
        &main_script_path,
        main_script(&go, &pi_go, &sub_go, &pi_script, &claude_script),
    )
    .unwrap();

    let size = WinSize {
        cols: 100,
        rows: 30,
        cell_w: 8,
        cell_h: 16,
    };
    let shell = ShellSpec {
        program: "/bin/bash".into(),
        args: vec![
            "-c".into(),
            format!("exec -a claude /bin/bash {}", quote(&main_script_path)),
        ],
        args_are_tty7_defaults: false,
    };
    let mut pane_session = daemon
        .panes()
        .spawn(
            Some(daemon.dir.path().to_path_buf()),
            size,
            Some(shell),
            None,
            Some(ws.id.to_string()),
        )
        .expect("spawn fake pane agent");
    let pane_id = pane_session.pane_id();
    create_tab(&client, ws.id, pane_id, daemon.dir.path());

    // Let the fake main agent start its turn. The daemon detects `claude` as
    // the foreground process and caches its pid from the pty.
    std::fs::write(&go, "go").unwrap();
    wait_file(
        &daemon.dir.path().join("go.main"),
        "the main pane hook report",
    );
    wait_until(
        || {
            agent_states(&client).iter().any(|state| {
                state.pane_id == pane_id
                    && state.state.session_id.as_deref() == Some("main-session")
                    && state.state.status == AgentStatus::Working
            })
        },
        "the pane's own hook state",
    );
    wait_until(
        || {
            machine(&client).panes.iter().any(|pane| {
                pane.id == pane_id
                    && pane.agent.as_ref().is_some_and(|facts| {
                        facts.agent == CLIAgent::Claude
                            && facts.session_id.as_deref() == Some("main-session")
                            && facts.launch_argv.is_some()
                    })
            })
        },
        "the pane's foreground agent facts",
    );

    let pane_state_before = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane agent state");
    let pane_record_before = machine(&client)
        .panes
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .expect("pane record");
    let tabs_before = machine(&client)
        .workspaces
        .iter()
        .flat_map(|ws| ws.tabs.iter().cloned())
        .collect::<Vec<_>>();
    let pane_ids_before = machine(&client)
        .panes
        .iter()
        .map(|pane| pane.id)
        .collect::<Vec<_>>();

    // Stand in for `tty7 trace`'s main virtual row of the same Claude session;
    // a subagent with the same session_id must nest under it.
    let parent_trace = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Pane { pane: pane_id }),
                agent: "claude".into(),
                external_id: Some("main-session".into()),
                external_sub_id: None,
                instance: None,
            },
            title: Some("trace main".into()),
            cwd: Some(daemon.dir.path().to_string_lossy().into_owned()),
            project_root: None,
            group: None,
            workspace: None,
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        })
        .expect("start trace parent row");

    // Pi child process hooks.
    std::fs::write(&pi_go, "go").unwrap();
    wait_file(
        &daemon.dir.path().join("pi-go.done"),
        "the Pi child hook batch",
    );
    let tree = machine(&client);
    let rows = sessions(&tree);
    assert_eq!(
        rows.len(),
        2,
        "one Pi child and the trace parent: {rows:#?}"
    );
    let pi_child = by_external(&rows, "pi-child", None);
    assert_eq!(pi_child.parent, Some(ParentRef::Pane { pane: pane_id }));
    assert_eq!(pi_child.agent, "pi");
    assert_eq!(pi_child.title, "child task");
    assert_eq!(pi_child.reported_by, ReportedBy::Hook);
    assert_eq!(pi_child.phase, SessionPhase::Ended);
    assert_eq!(pi_child.outcome, Some(SessionOutcome::Unknown));
    assert_eq!(
        pi_child.cwd.as_deref(),
        Some(daemon.dir.path().to_string_lossy().as_ref()),
        "Pi bridge sends no cwd; child falls back to the pane cwd"
    );
    let pi_log = client.agent_session_log(pi_child.id, None).unwrap();
    let kinds: Vec<_> = pi_log.entries.iter().map(|entry| &entry.event).collect();
    assert!(matches!(kinds.first(), Some(AgentSessionEventKind::Start)));
    assert!(kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Prompt { text } if text == "child task"
    )));
    assert!(kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Activity {
            phase: tty7_core::core::agent_session::ActivityPhase::Start,
            tool: Some(tool),
            summary,
            call: None,
        } if tool == "Run" && summary == "child tool"
    )));
    assert!(kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Activity {
            phase: tty7_core::core::agent_session::ActivityPhase::End,
            ..
        }
    )));
    assert!(kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Reply { text } if text == "child reply"
    )));
    assert!(
        kinds
            .iter()
            .any(|event| matches!(event, AgentSessionEventKind::TurnDone))
    );
    assert!(matches!(
        kinds.last(),
        Some(AgentSessionEventKind::End {
            outcome: SessionOutcome::Unknown
        })
    ));
    assert!(
        rows.iter()
            .all(|session| session.external_id.as_deref() != Some("pi-ambiguous")),
        "ambiguous report created a row"
    );
    assert!(
        rows.iter()
            .all(|session| session.external_id.as_deref() != Some("pi-traced")),
        "TTY7_TRACED report created a row"
    );

    // Pre-create side-2 as a trace row to prove the hook merges by identity.
    let side2_trace = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Session {
                    id: parent_trace.id,
                }),
                agent: "claude".into(),
                external_id: Some("main-session".into()),
                external_sub_id: Some("side-2".into()),
                instance: None,
            },
            title: Some("trace side 2".into()),
            cwd: Some(daemon.dir.path().to_string_lossy().into_owned()),
            project_root: None,
            group: None,
            workspace: None,
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        })
        .expect("start side-2 trace row");

    // Claude subagent hooks.
    std::fs::write(&sub_go, "go").unwrap();
    wait_file(
        &daemon.dir.path().join("sub-go.done"),
        "the Claude subagent hook batch",
    );
    // Child hook reports take the daemon socket path, never the pane's tty
    // OSC fallback. Drain the pane's output to prove none was written.
    let mut pane_output = Vec::new();
    pane_session
        .set_recv_timeout(Some(Duration::from_millis(300)))
        .expect("bound pane reads");
    loop {
        match pane_session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                pane_output.extend(bytes)
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        !pane_output
            .windows(16)
            .any(|window| window == b"tty7://cli-agent"),
        "a child hook fell back to the tty: {:?}",
        String::from_utf8_lossy(&pane_output)
    );
    // MachineGet is the summary view `tty7 agents --json` reads, so these
    // hook-created rows are visible there as well.
    let tree = machine(&client);
    let rows = sessions(&tree);
    assert_eq!(
        rows.len(),
        4,
        "parent + Pi child + two Claude children: {rows:#?}"
    );
    let side1 = by_external(&rows, "main-session", Some("side-1"));
    assert_eq!(
        side1.parent,
        Some(ParentRef::Session {
            id: parent_trace.id
        }),
        "Claude subagent nests under the existing virtual session"
    );
    assert_eq!(side1.agent, "claude");
    assert_eq!(side1.title, "Explore");
    assert_eq!(side1.reported_by, ReportedBy::Hook);
    assert_eq!(side1.phase, SessionPhase::Ended);
    assert_eq!(side1.outcome, Some(SessionOutcome::Unknown));
    let side1_log = client.agent_session_log(side1.id, None).unwrap();
    let side1_kinds: Vec<_> = side1_log.entries.iter().map(|entry| &entry.event).collect();
    assert!(side1_kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Activity {
            phase: tty7_core::core::agent_session::ActivityPhase::Start,
            tool: Some(tool),
            summary,
            call: None,
        } if tool == "Read" && summary == "read README"
    )));
    assert!(side1_kinds.iter().any(|event| matches!(
        event,
        AgentSessionEventKind::Waiting {
            kind: WaitingKind::Permission,
            summary: Some(summary),
            ..
        } if summary == "allow read"
    )));
    assert!(
        side1_kinds
            .iter()
            .any(|event| matches!(event, AgentSessionEventKind::TurnDone))
    );
    assert!(matches!(
        side1_kinds.last(),
        Some(AgentSessionEventKind::End {
            outcome: SessionOutcome::Unknown
        })
    ));

    let side2 = by_external(&rows, "main-session", Some("side-2"));
    assert_eq!(
        side2.id, side2_trace.id,
        "hook report must merge into the trace row, not duplicate it"
    );
    assert_eq!(
        side2.title, "trace side 2",
        "a kind of agent does not replace a name"
    );
    assert_eq!(side2.phase, SessionPhase::Ended);
    assert_eq!(side2.reported_by, ReportedBy::Hook);

    // Parent pane isolation: no agent state, session id, launch argv, status,
    // tabs, or pane ids changed because of any child event.
    let pane_state_after = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane agent state after child hooks");
    assert_eq!(
        pane_state_after, pane_state_before,
        "child hook events changed the parent pane's AgentSessionState"
    );
    let tree_after = machine(&client);
    let pane_record_after = tree_after
        .panes
        .iter()
        .find(|pane| pane.id == pane_id)
        .cloned()
        .expect("pane record after child hooks");
    assert_eq!(pane_record_after.agent, pane_record_before.agent);
    assert_eq!(
        pane_record_after
            .agent
            .as_ref()
            .and_then(|facts| facts.launch_argv.as_deref()),
        pane_record_before
            .agent
            .as_ref()
            .and_then(|facts| facts.launch_argv.as_deref()),
        "child hooks changed the parent pane's launch argv"
    );
    assert_eq!(pane_record_after.cwd, pane_record_before.cwd);
    let tabs_after = tree_after
        .workspaces
        .iter()
        .flat_map(|ws| ws.tabs.iter().cloned())
        .collect::<Vec<_>>();
    assert_eq!(
        tabs_after, tabs_before,
        "child hooks created or changed tabs"
    );
    let pane_ids_after = tree_after
        .panes
        .iter()
        .map(|pane| pane.id)
        .collect::<Vec<_>>();
    assert_eq!(pane_ids_after, pane_ids_before, "child hooks created panes");

    // The original trace parent row stayed intact.
    let parent_after = tree_after
        .agent_session(parent_trace.id)
        .cloned()
        .expect("trace parent row survives");
    assert_eq!(parent_after.phase, SessionPhase::Starting);
    assert_eq!(parent_after.parent, Some(ParentRef::Pane { pane: pane_id }));

    // The daemon's machine file never stores hook payload bodies or log text.
    wait_until(
        || {
            std::fs::read_to_string(daemon.machine_file())
                .is_ok_and(|text| text.contains("side-1") && text.contains("pi-child"))
        },
        "summary persistence",
    );
    let persisted = std::fs::read_to_string(daemon.machine_file()).unwrap();
    assert!(!persisted.contains("child reply"), "reply leaked to disk");
    assert!(
        !persisted.contains("read README"),
        "tool summary leaked to disk"
    );
}

/// A Claude in a pane of its own that reports through the real hook binary.
struct PaneClaude {
    dir: PathBuf,
    pane: u64,
    batches: usize,
}

impl PaneClaude {
    fn start(daemon: &Daemon, client: &ControlClient, workspace: WorkspaceId) -> Self {
        // Its own files: a shell goes on reading the script it runs.
        let dir = tempfile::TempDir::new_in(daemon.dir.path()).unwrap().keep();
        let script = dir.join("main.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
HOOK={hook}
DIR={dir}
printf '{{"session_id":"main-session","agent_pid":%d}}' "$$" | "$HOOK" agent-hook claude prompt-submit
touch "$DIR/ready"
n=0
while :; do
    if [[ -f "$DIR/$n.go" ]]; then
        . "$DIR/$n.sh"
        touch "$DIR/$n.done"
        n=$((n + 1))
    fi
    sleep 0.05
done
"#,
                hook = quote(Path::new(env!("CARGO_BIN_EXE_tty7-server"))),
                dir = quote(&dir),
            ),
        )
        .unwrap();
        let pane = daemon
            .panes()
            .spawn(
                Some(dir.clone()),
                WinSize {
                    cols: 100,
                    rows: 30,
                    cell_w: 8,
                    cell_h: 16,
                },
                Some(ShellSpec {
                    program: "/bin/bash".into(),
                    args: vec![
                        "-c".into(),
                        format!("exec -a claude /bin/bash {}", quote(&script)),
                    ],
                    args_are_tty7_defaults: false,
                }),
                None,
                Some(workspace.to_string()),
            )
            .expect("spawn fake pane agent")
            .pane_id();
        create_tab(client, workspace, pane, &dir);
        wait_file(&dir.join("ready"), "the main agent's first report");
        Self {
            dir,
            pane,
            batches: 0,
        }
    }

    /// Make these reports, one after the other. Returns once all are made.
    fn report(&mut self, reports: &[(&str, String)]) {
        let n = self.batches;
        self.batches += 1;
        let mut lines = String::new();
        for (k, (event, payload)) in reports.iter().enumerate() {
            let input = self.dir.join(format!("{n}-{k}.json"));
            std::fs::write(&input, payload).unwrap();
            lines.push_str(&format!(
                "\"$HOOK\" agent-hook claude {event} < {}\n",
                quote(&input)
            ));
        }
        self.run(n, &lines);
    }

    /// Ask for permission, and go on while that hook waits for the answer. What
    /// it says is in the file once it is over.
    fn ask(&mut self, payload: &str) -> PathBuf {
        let n = self.batches;
        self.batches += 1;
        let input = self.dir.join(format!("{n}.json"));
        std::fs::write(&input, payload).unwrap();
        let answer = self.dir.join(format!("{n}.answer"));
        let part = self.dir.join(format!("{n}.part"));
        let lines = format!(
            "{{ \"$HOOK\" agent-hook claude permission-request < {input} > {part}
            mv {part} {answer}; }} &\n",
            input = quote(&input),
            part = quote(&part),
            answer = quote(&answer),
        );
        self.run(n, &lines);
        answer
    }

    fn run(&self, n: usize, lines: &str) {
        std::fs::write(self.dir.join(format!("{n}.sh")), lines).unwrap();
        std::fs::write(self.dir.join(format!("{n}.go")), "go").unwrap();
        wait_file(&self.dir.join(format!("{n}.done")), "the reports");
    }
}

/// Claude's own payloads, as its documentation gives them, through the real
/// hook binary: what a subagent was asked, what its calls did, what it
/// answered, and which subagent launched which.
#[test]
fn claude_subagents_come_with_their_task_their_failures_and_their_answer() {
    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");

    let launch = |caller: &str, id: &str, name: &str, task: &str| {
        (
            "tool-complete",
            format!(
                r#"{{"session_id":"main-session",{caller}"hook_event_name":"PostToolUse",
                "tool_name":"Agent","tool_use_id":"toolu_{id}",
                "tool_input":{{"description":"{name}","prompt":"{task}"}},
                "tool_response":{{"isAsync":true,"status":"async_launched","agentId":"{id}",
                "description":"{name}","prompt":"{task}"}}}}"#
            ),
        )
    };
    let child = |event: &'static str, id: &str, more: &str| {
        (
            event,
            format!(
                r#"{{"session_id":"main-session","agent_id":"{id}",
                "agent_type":"general-purpose"{more}}}"#
            ),
        )
    };
    let tool = |event: &'static str, call: &str, more: &str| {
        let more = format!(
            r#","tool_name":"Bash","tool_use_id":"{call}",
            "tool_input":{{"command":"make","description":"Build it"}}{more}"#
        );
        child(event, "a1", &more)
    };
    // More than the hook used to read of its input.
    let big = format!(
        r#","tool_response":{{"stdout":"{}"}},"duration_ms":4200"#,
        "output ".repeat(40_000)
    );
    let reports = [
        child("subagent-start", "a1", ""),
        launch("", "a1", "Check the parser", r"Read parser.rs.\nReport."),
        tool("tool-start", "t1", ""),
        tool("tool-complete", "t1", &big),
        tool("tool-start", "t2", ""),
        tool(
            "tool-failed",
            "t2",
            r#","error":"Exit code 2","duration_ms":10"#,
        ),
        // The other way round: the launch is reported before the start.
        launch(
            r#""agent_id":"a1","#,
            "a2",
            "Look closer",
            "Only the lexer.",
        ),
        child("subagent-start", "a2", ""),
        child(
            "subagent-stop",
            "a1",
            r##","last_assistant_message":"# Answer\n\nLine 7 is wrong.""##,
        ),
    ];
    let mut claude = PaneClaude::start(&daemon, &client, ws.id);
    claude.report(&reports);
    let pane_id = claude.pane;

    let rows = sessions(&machine(&client));
    assert_eq!(rows.len(), 2, "{rows:#?}");
    let first = by_external(&rows, "main-session", Some("a1"));
    assert_eq!(first.title, "Check the parser");
    assert_eq!(first.parent, Some(ParentRef::Pane { pane: pane_id }));
    assert_eq!(first.phase, SessionPhase::Ended);
    let second = by_external(&rows, "main-session", Some("a2"));
    assert_eq!(second.title, "Look closer");
    assert_eq!(second.parent, Some(ParentRef::Session { id: first.id }));

    let log = client.agent_session_log(first.id, None).unwrap();
    assert_eq!(log.task.as_deref(), Some("Read parser.rs.\nReport."));
    let calls: Vec<_> = log
        .entries
        .iter()
        .filter_map(|entry| match &entry.event {
            AgentSessionEventKind::Activity {
                call: Some(call), ..
            } => Some((
                call.id.as_deref().unwrap_or_default(),
                call.failed,
                call.duration_ms,
                call.error.as_deref(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![
            ("t1", None, None, None),
            ("t1", Some(false), Some(4200), None),
            ("t2", None, None, None),
            ("t2", Some(true), Some(10), Some("Exit code 2")),
            ("toolu_a2", Some(false), None, None),
        ]
    );
    assert!(matches!(
        &log.entries[log.entries.len() - 2..],
        [reply, end]
            if matches!(&reply.event, AgentSessionEventKind::Reply { text }
                if text == "# Answer\n\nLine 7 is wrong.")
                && matches!(end.event, AgentSessionEventKind::End { .. })
    ));

    // The pane heard of none of it, and the tree on disk has the names only.
    let state = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane agent state");
    assert_eq!(state.state.status, AgentStatus::Working);
    wait_until(
        || {
            std::fs::read_to_string(daemon.machine_file())
                .is_ok_and(|text| text.contains("Look closer") && text.contains("Check the parser"))
        },
        "summary persistence",
    );
    let persisted = std::fs::read_to_string(daemon.machine_file()).unwrap();
    for text in [
        "Read parser.rs",
        "Only the lexer",
        "Line 7 is wrong",
        "Exit code",
    ] {
        assert!(!persisted.contains(text), "{text} is on disk");
    }
}

/// Calls that a subagent makes at once, two of which ask, with the payloads of
/// Claude's documentation: a request names no call. The end of the third leaves
/// the request alone, and each hook passes on the answer to its own.
#[test]
fn requests_of_parallel_calls_are_kept_apart() {
    use tty7_core::core::agent_session::AgentSessionDecision;

    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let decider = ControlClient::connect_at(
        &daemon.control_sock,
        &ControlHello::host_rpc("decider", "test").with_agent_session_decisions(),
    )
    .expect("decision-enabled handshake");
    let decide = |id, request_id: &str, decision| {
        decider.request(ControlRequest::AgentSessionDecision {
            id,
            request_id: request_id.into(),
            decision,
        })
    };

    let payload = |more: &str| {
        format!(
            r#"{{"session_id":"main-session","agent_id":"a1","agent_type":"general-purpose"{more}}}"#
        )
    };
    let fetch = |url: &str| {
        format!(
            r#","tool_name":"WebFetch","tool_input":{{"url":"https://{url}","prompt":"Sum it up"}}"#
        )
    };
    let bash = r#","tool_name":"Bash","tool_input":{"command":"make","description":"Build it"}"#;
    let call = |id: &str, more: &str| payload(&format!(r#"{more},"tool_use_id":"{id}""#));

    let mut claude = PaneClaude::start(&daemon, &client, ws.id);
    claude.report(&[
        ("subagent-start", payload("")),
        ("tool-start", call("toolu_a", &fetch("a.example"))),
        ("tool-start", call("toolu_b", &fetch("b.example"))),
        ("tool-start", call("toolu_c", bash)),
    ]);
    let row = || {
        let rows = sessions(&machine(&client));
        by_external(&rows, "main-session", Some("a1")).clone()
    };
    let id = row().id;
    // The request that can be answered, once it is about this address.
    let asked = |url: &str| {
        let mut request = None;
        wait_until(
            || {
                let log = client.agent_session_log(id, None).unwrap();
                request = log
                    .operation
                    .filter(|asked| asked.operation.text.contains(url))
                    .map(|asked| asked.request_id);
                request.is_some()
            },
            url,
        );
        request.unwrap()
    };
    let shown = || row().waiting.and_then(|waiting| waiting.request_id);

    let first_answer = claude.ask(&payload(&fetch("a.example")));
    let first = asked("a.example");
    claude.report(&[("tool-complete", call("toolu_c", bash))]);
    assert_eq!(row().status, AgentStatus::Waiting);
    assert_eq!(shown().as_deref(), Some(&*first));

    let second_answer = claude.ask(&payload(&fetch("b.example")));
    let second = asked("b.example");
    decide(id, &second, AgentSessionDecision::Deny).expect("the later request is open");
    wait_file(&second_answer, "the hook of the later request");
    let told = std::fs::read_to_string(&second_answer).unwrap();
    assert!(told.contains(r#""behavior":"deny""#), "{told}");

    assert_eq!(asked("a.example"), first);
    assert_eq!(shown().as_deref(), Some(&*first));
    assert!(!first_answer.exists(), "nobody has answered the first");
    // Not at once: it could be a second click on the other.
    wait_until(
        || decide(id, &first, AgentSessionDecision::Allow).is_ok(),
        "the first request to take its answer",
    );
    wait_file(&first_answer, "the hook of the first request");
    let told = std::fs::read_to_string(&first_answer).unwrap();
    assert!(told.contains(r#""behavior":"allow""#), "{told}");
    let row = row();
    assert_eq!((row.status, row.waiting), (AgentStatus::Working, None));
}

/// What Claude Code 2.1.358 reports when it makes two calls at once and both
/// ask: the status is that of the dialogs. One of a subagent's counts from when
/// Claude repeats it, some seconds later, and until it has its answer.
#[test]
fn a_pane_waits_for_as_long_as_a_dialog_is_open() {
    use tty7_core::core::agent_session::AgentSessionDecision;

    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let mut claude = PaneClaude::start(&daemon, &client, ws.id);
    let pane = claude.pane;
    let state = || {
        let states = agent_states(&client);
        let of_pane = states.into_iter().find(|state| state.pane_id == pane);
        of_pane.expect("the pane has an agent").state
    };
    let own = |more: &str| format!(r#"{{"session_id":"main-session"{more}}}"#);
    let reads = |file: &str| {
        format!(r#","tool_name":"Read","tool_input":{{"file_path":"/repo/{file}.txt"}}"#)
    };
    let call = |file: &str| own(&format!(r#"{},"tool_use_id":"toolu_{file}""#, reads(file)));

    claude.report(&[
        ("tool-start", call("one")),
        ("permission-request", own(&reads("one"))),
        ("tool-start", call("two")),
        ("permission-request", own(&reads("two"))),
    ]);
    let asked = state();
    assert_eq!(asked.status, AgentStatus::Waiting);
    claude.report(&[("tool-complete", call("one"))]);
    let still = state();
    assert_eq!(still.status, AgentStatus::Waiting, "the other is open");
    assert_eq!(still.prompt, asked.prompt);
    claude.report(&[("tool-complete", call("two"))]);
    assert_eq!(state().status, AgentStatus::Working);

    // Refused in the dialog.
    claude.report(&[
        ("tool-batch-end", own("")),
        ("tool-start", call("three")),
        ("permission-request", own(&reads("three"))),
    ]);
    assert_eq!(state().status, AgentStatus::Waiting);
    claude.report(&[("interrupted", own(r#","source":"user""#))]);
    let over = state();
    assert_eq!((over.status, over.inferred), (AgentStatus::Done, true));

    // A subagent in the foreground asks, and is answered in Claude itself.
    let sub = r#","agent_id":"a1","agent_type":"general-purpose""#;
    let runs = r#","tool_name":"Bash","tool_input":{"command":"make","description":"Build it"}"#;
    let sub_call = own(&format!(r#"{sub}{runs},"tool_use_id":"toolu_sub""#));
    claude.report(&[
        ("prompt-submit", own("")),
        ("subagent-start", own(sub)),
        ("tool-start", sub_call.clone()),
    ]);
    let working = state();
    let answer = claude.ask(&own(&format!("{sub}{runs}")));
    let row = || by_external(&sessions(&machine(&client)), "main-session", Some("a1")).clone();
    let asks = || {
        wait_until(
            || row().status == AgentStatus::Waiting,
            "the subagent's request",
        )
    };
    asks();
    assert_eq!(state(), working);
    let repeats =
        r#","message":"Claude needs your permission","notification_type":"permission_prompt""#;
    let in_tree = || {
        let panes = machine(&client).panes;
        let of_pane = panes.into_iter().find(|record| record.id == pane);
        of_pane.and_then(|record| record.agent?.status)
    };
    claude.report(&[("notification", own(repeats))]);
    assert_eq!(state().status, AgentStatus::Waiting);
    assert_eq!(in_tree(), Some(AgentStatus::Waiting));
    assert_eq!(row().status, AgentStatus::Waiting);
    claude.report(&[("tool-complete", sub_call)]);
    assert_eq!(row().status, AgentStatus::Working);
    assert_eq!(state(), working);
    assert_eq!(in_tree(), Some(AgentStatus::Working));
    wait_file(&answer, "the hook whose request is over");
    assert_eq!(std::fs::read_to_string(&answer).unwrap(), "");

    // It asks again, when the turn is over, and is answered on its page.
    claude.report(&[(
        "stop",
        own(r#","background_tasks":[{"id":"a1","type":"subagent","status":"running"}]"#),
    )]);
    let done = state();
    assert_eq!((done.status, done.turns), (AgentStatus::Done, 2));
    claude.ask(&own(&format!("{sub}{runs}")));
    asks();
    claude.report(&[("notification", own(repeats))]);
    assert_eq!(state().status, AgentStatus::Waiting);
    let decider = ControlClient::connect_at(
        &daemon.control_sock,
        &ControlHello::host_rpc("decider", "test").with_agent_session_decisions(),
    )
    .expect("decision-enabled handshake");
    let row = row();
    let decision = ControlRequest::AgentSessionDecision {
        id: row.id,
        request_id: row.waiting.unwrap().request_id.unwrap(),
        decision: AgentSessionDecision::Deny,
    };
    let decide = || decider.request(decision.clone()).is_ok();
    wait_until(decide, "the request to take its answer");
    assert_eq!(state(), done);
}

/// What Claude Code 2.1.355 reports about its own `web-fetch` subagents: their
/// calls, and neither that they start nor that they are over.
#[test]
fn claude_subagents_that_never_report_their_end_do_not_stay_at_work() {
    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let call = |id: &str| {
        ["tool-start", "tool-complete"].map(|event| {
            (
                event,
                format!(
                    r#"{{"session_id":"main-session","agent_id":"{id}","agent_type":"web-fetch",
                    "tool_name":"WebFetch","tool_use_id":"call-{id}",
                    "tool_input":{{"url":"https://example.com","prompt":"The title?"}}}}"#
                ),
            )
        })
    };
    let returned = |id: &str, status: &str| {
        (
            "tool-complete",
            format!(
                r#"{{"session_id":"main-session","tool_name":"Agent","tool_use_id":"toolu_{id}",
                "tool_input":{{"description":"Read {id}","prompt":"Fetch it.",
                "subagent_type":"web-fetch"}},
                "tool_response":{{"status":"{status}","agentId":"{id}"}}}}"#
            ),
        )
    };
    let turn_ends = |running: &str| {
        (
            "stop",
            format!(
                r#"{{"session_id":"main-session","stop_hook_active":false,"background_tasks":[
                {{"id":"b1","type":"shell","status":"running","command":"make"}}{running}]}}"#
            ),
        )
    };
    let listed = |id: &str| format!(r#",{{"id":"{id}","type":"subagent","status":"running"}}"#);

    use SessionPhase::{Ended, Running};
    let phases = |ids: &[&str]| -> Vec<_> {
        let rows = sessions(&machine(&client));
        assert_eq!(rows.len(), ids.len(), "{rows:#?}");
        ids.iter()
            .map(|id| by_external(&rows, "main-session", Some(id)).phase)
            .collect()
    };
    let mut claude = PaneClaude::start(&daemon, &client, ws.id);

    // In the foreground: over when the tool returns.
    claude.report(&call("fg"));
    assert_eq!(phases(&["fg"]), [Running]);
    claude.report(&[returned("fg", "completed")]);
    assert_eq!(phases(&["fg"]), [Ended]);
    let rows = sessions(&machine(&client));
    assert_eq!(rows[0].title, "Read fg");

    // In the background: over when the end of a turn lists it no more. One
    // that somebody waits for is never listed.
    for id in ["bg1", "bg2"] {
        claude.report(&[returned(id, "async_launched")]);
        claude.report(&call(id));
    }
    claude.report(&call("inner"));
    let all = ["fg", "bg1", "bg2", "inner"];
    assert_eq!(phases(&all), [Ended, Running, Running, Running]);
    std::thread::sleep(LISTED_AFTER);
    claude.report(&[turn_ends(&listed("bg2"))]);
    assert_eq!(phases(&all), [Ended, Ended, Running, Running]);

    // The same session in another pane, where nothing is left running.
    let mut other = PaneClaude::start(&daemon, &client, ws.id);
    other.report(&call("own"));
    let all = ["fg", "bg1", "bg2", "inner", "own"];
    assert_eq!(phases(&all), [Ended, Ended, Running, Running, Running]);
    std::thread::sleep(LISTED_AFTER);
    other.report(&[turn_ends("")]);
    assert_eq!(phases(&all), [Ended, Ended, Running, Running, Ended]);
    let session_ends = r#"{"session_id":"main-session","reason":"other"}"#;
    other.report(&[("session-end", session_ends.to_string())]);
    assert_eq!(phases(&all), [Ended, Ended, Running, Running, Ended]);

    // The one that waited gets its answer.
    let (event, answer) = returned("inner", "completed");
    let answer = answer.replacen('{', r#"{"agent_id":"bg2","agent_type":"web-fetch","#, 1);
    claude.report(&[(event, answer)]);
    assert_eq!(phases(&all), [Ended, Ended, Running, Ended, Ended]);
    let rows = sessions(&machine(&client));
    let row = |id| by_external(&rows, "main-session", Some(id));
    assert_eq!(
        row("inner").parent,
        Some(ParentRef::Session { id: row("bg2").id })
    );

    // Only a shell is left.
    std::thread::sleep(LISTED_AFTER);
    claude.report(&[turn_ends("")]);
    assert_eq!(phases(&all), [Ended; 5]);
}

/// Another agent ran a session of Claude's without a window, and that session
/// has a row, in the pane of the agent. Resumed in a pane of its own, its
/// subagents get their rows under that one. Whose they are is what their
/// reports say, not what they hang under.
#[test]
fn the_subagents_of_a_resumed_session_end_with_the_pane_that_reports_them() {
    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let mut elsewhere = PaneClaude::start(&daemon, &client, ws.id);
    let main = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Pane {
                    pane: elsewhere.pane,
                }),
                agent: "claude".into(),
                external_id: Some("main-session".into()),
                external_sub_id: None,
                instance: None,
            },
            workspace: Some(ws.id),
            title: Some("Without a window".into()),
            cwd: None,
            project_root: None,
            group: None,
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        })
        .expect("the row of the main session");
    let mut claude = PaneClaude::start(&daemon, &client, ws.id);
    let row = || {
        let rows = sessions(&machine(&client));
        by_external(&rows, "main-session", Some("a1")).clone()
    };
    let turn_ends = [(
        "stop",
        r#"{"session_id":"main-session","background_tasks":[]}"#.to_string(),
    )];

    claude.report(&[(
        "tool-start",
        r#"{"session_id":"main-session","agent_id":"a1","agent_type":"web-fetch",
        "tool_name":"WebFetch","tool_use_id":"call-1",
        "tool_input":{"url":"https://example.com","prompt":"The title?"}}"#
            .to_string(),
    )]);
    assert_eq!(row().parent, Some(ParentRef::Session { id: main.id }));
    std::thread::sleep(LISTED_AFTER);
    elsewhere.report(&turn_ends);
    assert_eq!(row().phase, SessionPhase::Running);
    claude.report(&turn_ends);
    assert_eq!(row().phase, SessionPhase::Ended);
}

/// The order in which Claude Code 2.1.355 reports around a `/clear`: a subagent
/// in the background goes on, and is one of the new session from then on.
/// Nothing is ever said about it under the old id again.
#[test]
fn a_claude_subagent_that_outlives_a_clear_is_at_work_once() {
    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let call = |event: &'static str, session: &str, n: u32| {
        (
            event,
            format!(
                r#"{{"session_id":"{session}","agent_id":"a1","agent_type":"general-purpose",
                "tool_name":"Bash","tool_use_id":"call-{n}",
                "tool_input":{{"command":"sleep {n}"}}}}"#
            ),
        )
    };
    let phase = |session: &str| {
        let rows = sessions(&machine(&client));
        by_external(&rows, session, Some("a1")).phase
    };
    let mut claude = PaneClaude::start(&daemon, &client, ws.id);

    claude.report(&[
        (
            "tool-complete",
            r#"{"session_id":"main-session","tool_name":"Agent","tool_use_id":"toolu_a1",
            "tool_input":{"description":"Wait","prompt":"Sleep.",
            "subagent_type":"general-purpose","run_in_background":true},
            "tool_response":{"status":"async_launched","agentId":"a1"}}"#
                .to_string(),
        ),
        call("tool-start", "main-session", 1),
        (
            "stop",
            r#"{"session_id":"main-session","background_tasks":[
            {"id":"a1","type":"subagent","status":"running"}]}"#
                .to_string(),
        ),
    ]);
    assert_eq!(phase("main-session"), SessionPhase::Running);

    claude.report(&[
        (
            "session-end",
            r#"{"session_id":"main-session","reason":"clear"}"#.to_string(),
        ),
        (
            "session-start",
            r#"{"session_id":"next-session","source":"clear"}"#.to_string(),
        ),
        call("tool-complete", "next-session", 1),
    ]);
    assert_eq!(phase("main-session"), SessionPhase::Ended);
    // The end of a call makes no row.
    assert_eq!(sessions(&machine(&client)).len(), 1);

    claude.report(&[call("tool-start", "next-session", 2)]);
    assert_eq!(phase("main-session"), SessionPhase::Ended);
    assert_eq!(phase("next-session"), SessionPhase::Running);

    let done = r#"{"session_id":"next-session","agent_id":"a1","agent_type":"general-purpose"}"#;
    claude.report(&[("subagent-stop", done.to_string())]);
    assert_eq!(phase("next-session"), SessionPhase::Ended);
    assert_eq!(sessions(&machine(&client)).len(), 2);
}

/// Codex runs the hooks of all its sessions in one server, here started from
/// another pane than the one whose session it reports about. The hooks are
/// those a real Codex ran, with other ids and paths.
#[test]
fn a_codex_subagent_is_found_by_its_session_through_a_server_in_another_pane() {
    const HOOKS: &str =
        include_str!("../../tty7-core/tests/fixtures/agent_stream/codex_subagent_hooks.jsonl");
    const ROLLOUT: &str =
        include_str!("../../tty7-core/tests/fixtures/agent_stream/codex_subagent_rollout.jsonl");
    const MAIN: &str = "01a00000-0000-7000-8000-00000000aaaa";
    const CHILD: &str = "01a00000-0000-7000-8000-00000000cccc";

    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let dir = daemon.dir.path().to_path_buf();
    std::fs::write(dir.join("child.jsonl"), ROLLOUT).unwrap();

    let run = |n: usize, event: &str, payload: &str| {
        let input = dir.join(format!("report-{n}.json"));
        std::fs::write(&input, payload).unwrap();
        format!("\"$HOOK\" agent-hook codex {event} < {}\n", quote(&input))
    };
    let mut lines = String::new();
    for (n, line) in HOOKS.lines().enumerate() {
        // `{"event":"…","payload":{…}}`
        let (event, payload) = line
            .strip_prefix(r#"{"event":""#)
            .and_then(|line| line.strip_suffix('}'))
            .and_then(|line| line.split_once(r#"","payload":"#))
            .expect("a line of the fixture");
        let payload = payload.replace("@DIR@", dir.to_str().unwrap());
        lines.push_str(&run(n, event, &payload));
    }
    // A second one, that Codex keeps no record of and that has to ask.
    let second = |more: &str| {
        format!(r#"{{"session_id":"{MAIN}","agent_id":"thread-2","agent_type":"default"{more}}}"#)
    };
    let asks = second(
        r#","tool_name":"Bash","tool_input":{"command":"make install","description":"Let it?"}"#,
    );
    let asking = [
        run(101, "subagent-start", &second("")),
        run(102, "permission-request", &asks),
        // Not of a session any pane is known to run.
        run(
            103,
            "subagent-start",
            &second("").replace(MAIN, "another-session"),
        ),
        // From hooks that do not report the start of a subagent.
        run(104, "tool-start", &asks.replace("thread-2", "thread-3")),
        // A name too long to be kept, in the session of the server's own pane.
        run(
            105,
            "permission-request",
            &asks
                .replace(MAIN, "server-session")
                .replace("thread-2", &"x".repeat(300)),
        ),
    ]
    .concat();
    let stops = run(
        106,
        "subagent-stop",
        &second(r#","last_assistant_message":"Installed.""#),
    );
    let new_session = run(
        107,
        "session-start",
        &format!(
            r#"{{"session_id":"after-new","source":"clear","cwd":"{}"}}"#,
            dir.display()
        ),
    );

    let codex = |name: &str, session: &str, rest: &str| {
        let script = dir.join(format!("{name}.sh"));
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/bash
HOOK={hook}
# What a pane runs is looked at when it prints something.
while [[ ! -f {start} ]]; do echo READY; sleep 0.05; done
printf '{{"session_id":"{session}","source":"startup"}}' | "$HOOK" agent-hook codex session-start
{rest}while :; do sleep 0.2; done
"#,
                hook = quote(Path::new(env!("CARGO_BIN_EXE_tty7-server"))),
                start = quote(&dir.join("start")),
            ),
        )
        .unwrap();
        let pane = daemon
            .panes()
            .spawn(
                Some(dir.clone()),
                WinSize {
                    cols: 100,
                    rows: 30,
                    cell_w: 8,
                    cell_h: 16,
                },
                Some(ShellSpec {
                    program: "/bin/bash".into(),
                    args: vec![
                        "-c".into(),
                        format!("exec -a codex /bin/bash {}", quote(&script)),
                    ],
                    args_are_tty7_defaults: false,
                }),
                None,
                Some(ws.id.to_string()),
            )
            .expect("spawn fake pane agent");
        create_tab(&client, ws.id, pane.pane_id(), &dir);
        pane
    };
    let (go, done, ask, asked) = (
        dir.join("go"),
        dir.join("done"),
        dir.join("ask"),
        dir.join("asked"),
    );
    let (new, stop, stopped) = (dir.join("new"), dir.join("stop"), dir.join("stopped"));
    let owner = codex(
        "owner",
        MAIN,
        &format!(
            "while [[ ! -f {new} ]]; do sleep 0.05; done\n{new_session}",
            new = quote(&new),
        ),
    );
    let server = codex(
        "server",
        "server-session",
        &format!(
            "while [[ ! -f {go} ]]; do sleep 0.05; done\n{lines}touch {done}\n\
             while [[ ! -f {ask} ]]; do sleep 0.05; done\nSECONDS=0\n{asking}\
             echo $SECONDS > {asked}.tmp; mv {asked}.tmp {asked}\n\
             while [[ ! -f {stop} ]]; do sleep 0.05; done\n{stops}touch {stopped}\n",
            stop = quote(&stop),
            stopped = quote(&stopped),
            go = quote(&go),
            done = quote(&done),
            ask = quote(&ask),
            asked = quote(&asked),
        ),
    );
    let state = |pane: u64| {
        agent_states(&client)
            .into_iter()
            .find(|state| state.pane_id == pane)
    };
    // Which pane a session is in is told by which panes run Codex.
    wait_until(
        || {
            let panes = machine(&client).panes;
            [owner.pane_id(), server.pane_id()].iter().all(|id| {
                panes.iter().any(|pane| {
                    pane.id == *id
                        && pane.agent.as_ref().map(|facts| facts.agent) == Some(CLIAgent::Codex)
                })
            })
        },
        "both panes seen to run Codex",
    );
    std::fs::write(dir.join("start"), "start").unwrap();
    let session = |pane: u64| state(pane).and_then(|state| state.state.session_id);
    wait_until(
        || {
            session(owner.pane_id()).as_deref() == Some(MAIN)
                && session(server.pane_id()).as_deref() == Some("server-session")
        },
        "both sessions",
    );

    std::fs::write(&go, "go").unwrap();
    wait_file(&done, "the subagent's reports");
    let rows = sessions(&machine(&client));
    assert_eq!(rows.len(), 1, "{rows:#?}");
    let row = by_external(&rows, MAIN, Some(CHILD));
    assert_eq!(row.agent, "codex");
    assert_eq!(row.title, "first_step");
    assert_eq!(
        row.parent,
        Some(ParentRef::Pane {
            pane: owner.pane_id()
        })
    );
    assert_eq!(row.phase, SessionPhase::Ended);
    // It was done, was given more to do, and is done again.
    let log = client.agent_session_log(row.id, None).unwrap();
    assert_eq!(log.task, None);
    let events: Vec<_> = log
        .entries
        .iter()
        .filter_map(|entry| match &entry.event {
            AgentSessionEventKind::Activity { summary, call, .. } => {
                let call = call.as_ref().expect("Codex numbers its calls");
                assert_eq!(call.failed, None, "Codex does not say");
                Some(summary.clone())
            }
            AgentSessionEventKind::Reply { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        ["cat b.txt", "cat b.txt", "`b.txt` returned `second file`."]
    );
    assert_eq!(
        state(owner.pane_id()).unwrap().state.status,
        AgentStatus::Done,
        "the pane has what its own agent reported"
    );

    // Codex asks in its own window, so the hook does not wait for an answer.
    std::fs::write(&ask, "ask").unwrap();
    wait_file(&asked, "the subagent's question");
    let waited: u64 = std::fs::read_to_string(&asked)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(waited < 20, "the hook was held for {waited} s");
    let rows = sessions(&machine(&client));
    assert_eq!(rows.len(), 2, "{rows:#?}");
    let second = by_external(&rows, MAIN, Some("thread-2"));
    let waiting = second.waiting.as_ref().expect("it waits for the user");
    assert_eq!(waiting.kind, WaitingKind::Permission);
    assert!(!second.capabilities.decision_via_hook);
    assert_eq!(
        state(owner.pane_id()).unwrap().state.status,
        AgentStatus::Done
    );
    let untouched = state(server.pane_id()).unwrap().state;
    assert_eq!(untouched.session_id.as_deref(), Some("server-session"));
    assert_eq!(untouched.status, AgentStatus::Idle);

    // `/new` in its pane does not take the subagent's row away from it.
    std::fs::write(&new, "new").unwrap();
    wait_until(
        || session(owner.pane_id()).as_deref() == Some("after-new"),
        "the pane's next session",
    );
    std::fs::write(&stop, "stop").unwrap();
    wait_file(&stopped, "the subagent's end");
    let rows = sessions(&machine(&client));
    assert_eq!(rows.len(), 2, "{rows:#?}");
    let second = by_external(&rows, MAIN, Some("thread-2"));
    assert_eq!(second.phase, SessionPhase::Ended);

    // Nor does closing every pane: Codex's server goes on without them.
    let report = |pane: u64, event: &str| {
        let body = format!(
            r#"{{"v":1,"agent":"codex","event":"{event}","session_id":"after-new","agent_id":"thread-4"}}"#
        );
        daemon.panes().report_agent_event(pane, 1, &body).unwrap();
        sessions(&machine(&client))
            .into_iter()
            .find(|row| row.external_sub_id.as_deref() == Some("thread-4"))
            .map(|row| row.phase)
    };
    let closed = owner.pane_id();
    assert_eq!(
        report(closed, "subagent-start"),
        Some(SessionPhase::Starting)
    );
    for pane in [closed, server.pane_id()] {
        daemon.panes().kill(pane).unwrap();
    }
    wait_until(
        || daemon.panes().list().unwrap().is_empty(),
        "the panes to be gone",
    );
    assert_eq!(report(closed, "subagent-stop"), Some(SessionPhase::Ended));

    wait_until(
        || {
            std::fs::read_to_string(daemon.machine_file())
                .is_ok_and(|text| text.contains("first_step"))
        },
        "summary persistence",
    );
    let persisted = std::fs::read_to_string(daemon.machine_file()).unwrap();
    for text in ["ciphertext", "second file", "cat a.txt", "INSTRUCTIONS"] {
        assert!(!persisted.contains(text), "{text} is on disk");
    }
}

#[test]
fn synthetic_claude_decision_hook_allows_denies_and_requires_negotiated_feature() {
    use tty7_core::core::agent_session::{AgentSessionIdentity, WaitingKind};
    use tty7_core::daemon::protocol::WinSize;

    let daemon = Daemon::start();
    let client = daemon.control();
    assert!(!client.supports_agent_session_decisions());
    let ws = create_workspace(&client, "decisions");

    let setup = daemon.dir.path().join("setup");
    let go1 = daemon.dir.path().join("go1");
    let go2 = daemon.dir.path().join("go2");
    let done1 = daemon.dir.path().join("done1");
    let done2 = daemon.dir.path().join("done2");
    let out1 = daemon.dir.path().join("out1.json");
    let out2 = daemon.dir.path().join("out2.json");
    let script = daemon.dir.path().join("decision-main.sh");
    let hook = quote(Path::new(env!("CARGO_BIN_EXE_tty7-server")));
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/bash
HOOK={hook}
printf '{{"v":1,"agent":"claude","event":"prompt-submit","session_id":"main-session","agent_pid":%d}}' "$$" | "$HOOK" agent-hook claude prompt-submit
touch {setup}
while [[ ! -f {go1} ]]; do sleep 0.05; done
printf '%s' '{{"session_id":"main-session","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{{"command":"cargo test"}}}}' \
  | "$HOOK" agent-hook claude permission-request > {out1}
touch {done1}
while [[ ! -f {go2} ]]; do sleep 0.05; done
printf '%s' '{{"session_id":"main-session","hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{{"command":"rm -rf /tmp/x"}}}}' \
  | "$HOOK" agent-hook claude permission-request > {out2}
touch {done2}
while :; do sleep 0.2; done
"#,
            hook = hook,
            setup = quote(&setup),
            go1 = quote(&go1),
            go2 = quote(&go2),
            out1 = quote(&out1),
            out2 = quote(&out2),
            done1 = quote(&done1),
            done2 = quote(&done2),
        ),
    )
    .unwrap();

    let size = WinSize {
        cols: 100,
        rows: 30,
        cell_w: 8,
        cell_h: 16,
    };
    let shell = ShellSpec {
        program: "/bin/bash".into(),
        args: vec![
            "-c".into(),
            format!("exec -a claude /bin/bash {}", quote(&script)),
        ],
        args_are_tty7_defaults: false,
    };
    let _pane_session = daemon
        .panes()
        .spawn(
            Some(daemon.dir.path().to_path_buf()),
            size,
            Some(shell),
            None,
            Some(ws.id.to_string()),
        )
        .expect("spawn fake Claude pane");
    let pane_id = _pane_session.pane_id();
    create_tab(&client, ws.id, pane_id, daemon.dir.path());

    wait_file(&setup, "the Claude prompt-submit hook");
    wait_until(
        || {
            agent_states(&client).iter().any(|state| {
                state.pane_id == pane_id
                    && state.state.session_id.as_deref() == Some("main-session")
            })
        },
        "the pane's Claude session id",
    );

    // A main-pane virtual row (as trace creates) is the target of the
    // permission decision hook.
    let row = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Pane { pane: pane_id }),
                agent: "claude".into(),
                external_id: Some("main-session".into()),
                external_sub_id: None,
                instance: None,
            },
            title: Some("decision main".into()),
            cwd: Some(daemon.dir.path().to_string_lossy().into_owned()),
            project_root: None,
            group: None,
            workspace: Some(ws.id),
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        })
        .expect("start main virtual row");

    std::fs::write(&go1, "go").unwrap();
    let mut request1 = String::new();
    wait_until(
        || {
            if let Some(summary) = machine(&client).agent_session(row.id).cloned()
                && summary.status == AgentStatus::Waiting
                && summary.capabilities.decision_via_hook
                && let Some(waiting) = summary.waiting.as_ref()
                && waiting.kind == WaitingKind::Permission
                && let Some(request_id) = waiting.request_id.as_ref()
                && !request_id.is_empty()
            {
                request1 = request_id.clone();
                return true;
            }
            false
        },
        "the pending permission request on the virtual row",
    );
    // The report is there before the request can be answered.
    let answerable = |request_id: &str| {
        let log = client.agent_session_log(row.id, None);
        log.expect("read the log")
            .operation
            .is_some_and(|asked| asked.request_id == request_id)
    };
    wait_until(|| answerable(&request1), "the first request to answer");

    // Default host_rpc connection has agent-sessions but not the additive
    // decision feature: the server refuses without closing the link and the
    // hook stays suspended waiting.
    let err = client
        .request(ControlRequest::AgentSessionDecision {
            id: row.id,
            request_id: request1.clone(),
            decision: tty7_core::core::agent_session::AgentSessionDecision::Allow,
        })
        .expect_err("unnegotiated decision must be refused");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("not negotiated"),
        "unexpected refusal: {err}"
    );
    match client.request(ControlRequest::Ping).unwrap() {
        ReplyOk::Pong => {}
        other => panic!("default link dropped after refusal: {other:?}"),
    }
    assert!(!done1.exists(), "unauthorized decision released the hook");
    assert!(
        machine(&client)
            .agent_session(row.id)
            .unwrap()
            .waiting
            .is_some()
    );

    let pane_before = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane state before allow");

    let decider = ControlClient::connect_at(
        &daemon.control_sock,
        &ControlHello::host_rpc("decider", "test").with_agent_session_decisions(),
    )
    .expect("decision-enabled handshake");
    assert!(decider.supports_agent_session_decisions());
    let reply = decider
        .request(ControlRequest::AgentSessionDecision {
            id: row.id,
            request_id: request1.clone(),
            decision: tty7_core::core::agent_session::AgentSessionDecision::Allow,
        })
        .expect("allow decision");
    let ack = match reply {
        ReplyOk::AgentSessionDecision(ack) => ack,
        other => panic!("expected AgentSessionDecision ack, got {other:?}"),
    };
    assert_eq!(ack.id, row.id);
    assert_eq!(ack.request_id, request1);
    let summary = machine(&client).agent_session(row.id).cloned().unwrap();
    assert!(summary.waiting.is_none());
    assert_eq!(summary.status, AgentStatus::Working);
    wait_file(&done1, "the allowed hook returning");
    let allowed = std::fs::read_to_string(&out1).unwrap();
    assert!(
        allowed.contains("\"hookEventName\":\"PermissionRequest\""),
        "{allowed}"
    );
    assert!(allowed.contains("\"behavior\":\"allow\""), "{allowed}");
    assert!(!allowed.contains("\"message\""), "{allowed}");
    let pane_after = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane state after allow");
    assert_eq!(
        pane_after, pane_before,
        "returning a decision changed pane agent state or injected input"
    );
    // Replaying the resolved request id is rejected, not applied twice.
    let err = decider
        .request(ControlRequest::AgentSessionDecision {
            id: row.id,
            request_id: request1.clone(),
            decision: tty7_core::core::agent_session::AgentSessionDecision::Deny,
        })
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

    // Second hook blocks for deny; the hook gets the deny shape with reason.
    std::fs::write(&go2, "go").unwrap();
    let mut request2 = String::new();
    wait_until(
        || {
            if let Some(summary) = machine(&client).agent_session(row.id).cloned()
                && summary.status == AgentStatus::Waiting
                && let Some(waiting) = summary.waiting.as_ref()
                && let Some(request_id) = waiting.request_id.as_ref()
                && request_id != &request1
            {
                request2 = request_id.clone();
                return true;
            }
            false
        },
        "the second pending permission request",
    );
    wait_until(|| answerable(&request2), "the second request to answer");
    let pane_before_deny = agent_states(&client)
        .into_iter()
        .find(|state| state.pane_id == pane_id)
        .expect("pane state before deny");
    match decider
        .request(ControlRequest::AgentSessionDecision {
            id: row.id,
            request_id: request2.clone(),
            decision: tty7_core::core::agent_session::AgentSessionDecision::Deny,
        })
        .expect("deny decision")
    {
        ReplyOk::AgentSessionDecision(ack) => assert_eq!(ack.request_id, request2),
        other => panic!("expected ack, got {other:?}"),
    }
    wait_file(&done2, "the denied hook returning");
    let denied = std::fs::read_to_string(&out2).unwrap();
    assert!(denied.contains("\"behavior\":\"deny\""), "{denied}");
    assert!(
        denied.contains("\"message\":\"Denied by tty7 user.\""),
        "{denied}"
    );
    assert_eq!(
        agent_states(&client)
            .into_iter()
            .find(|state| state.pane_id == pane_id)
            .unwrap(),
        pane_before_deny,
        "deny decision changed pane state or injected input"
    );
}

/// Allow approves the whole tool call, so whoever is asked is shown the whole
/// of it, and is not offered Allow when that is not possible. What the call
/// holds goes to whoever asks for the page, and nowhere else.
#[test]
fn an_approval_shows_the_whole_operation_and_is_refused_without_it() {
    use tty7_core::core::agent_session::AgentSessionDecision;
    use tty7_core::daemon::control::RequestedOperation;

    let daemon = Daemon::start_with_config(r#"{"agent_session_history": true}"#);
    let client = daemon.control();
    let ws = create_workspace(&client, "approvals");
    let decider = ControlClient::connect_at(
        &daemon.control_sock,
        &ControlHello::host_rpc("decider", "test").with_agent_session_decisions(),
    )
    .expect("decision-enabled handshake");

    let command = format!(
        "cd build &&\n\tmake {}\nrm -r old-output",
        "CHECK=on ".repeat(80).trim_end()
    );
    let content = "first line\n\tsecond line\nlast line of the file\n";
    // A string of these characters reads the same in Rust and in JSON.
    let write = |path: &str, content: &str| {
        format!(r#""Write","tool_input":{{"file_path":{path:?},"content":{content:?}}}"#)
    };
    let calls = [
        format!(r#""Bash","tool_input":{{"command":{command:?}}}"#),
        write("/work/notes.txt", content),
        write("/work/big.txt", &"x".repeat(64 * 1024)),
    ];

    let dir = daemon.dir.path();
    let setup = dir.join("setup");
    let mut script = format!(
        r#"#!/bin/bash
HOOK={hook}
printf '{{"session_id":"main-session","agent_pid":%d}}' "$$" | "$HOOK" agent-hook claude prompt-submit
touch {setup}
"#,
        hook = quote(Path::new(env!("CARGO_BIN_EXE_tty7-server"))),
        setup = quote(&setup),
    );
    let step = |name: &str, n: usize| dir.join(format!("{name}{n}"));
    for (n, call) in calls.iter().enumerate() {
        let payload = format!(r#"{{"session_id":"main-session","tool_name":{call}}}"#);
        std::fs::write(step("payload", n), payload).unwrap();
        script.push_str(&format!(
            r#"while [[ ! -f {go} ]]; do sleep 0.05; done
"$HOOK" agent-hook claude permission-request < {payload} > {out}
touch {done}
"#,
            go = quote(&step("go", n)),
            payload = quote(&step("payload", n)),
            out = quote(&step("out", n)),
            done = quote(&step("done", n)),
        ));
    }
    script.push_str("while :; do sleep 0.2; done\n");
    let script_path = dir.join("approvals.sh");
    std::fs::write(&script_path, script).unwrap();

    let pane = daemon
        .panes()
        .spawn(
            Some(dir.to_path_buf()),
            WinSize {
                cols: 100,
                rows: 30,
                cell_w: 8,
                cell_h: 16,
            },
            Some(ShellSpec {
                program: "/bin/bash".into(),
                args: vec![
                    "-c".into(),
                    format!("exec -a claude /bin/bash {}", quote(&script_path)),
                ],
                args_are_tty7_defaults: false,
            }),
            None,
            Some(ws.id.to_string()),
        )
        .expect("spawn fake Claude pane");
    let pane_id = pane.pane_id();
    create_tab(&client, ws.id, pane_id, dir);
    wait_file(&setup, "the Claude prompt-submit hook");
    wait_until(
        || {
            agent_states(&client).iter().any(|state| {
                state.pane_id == pane_id
                    && state.state.session_id.as_deref() == Some("main-session")
            })
        },
        "the pane's Claude session id",
    );
    let row = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Pane { pane: pane_id }),
                agent: "claude".into(),
                external_id: Some("main-session".into()),
                external_sub_id: None,
                instance: None,
            },
            title: Some("approvals".into()),
            cwd: Some(dir.to_string_lossy().into_owned()),
            project_root: None,
            group: None,
            workspace: Some(ws.id),
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        })
        .expect("start main virtual row");

    let mut asked = String::new();
    let mut ask = |n: usize| -> (String, RequestedOperation) {
        std::fs::write(step("go", n), "go").unwrap();
        let mut waiting = None;
        wait_until(
            || {
                waiting = machine(&client)
                    .agent_session(row.id)
                    .filter(|summary| summary.capabilities.decision_via_hook)
                    .and_then(|summary| summary.waiting.clone())
                    .filter(|waiting| waiting.request_id.as_ref() != Some(&asked));
                waiting.is_some()
            },
            "the permission request on the row",
        );
        let waiting = waiting.unwrap();
        asked = waiting.request_id.unwrap();
        // The report arrives first, and what it asks to decide right after.
        let mut operation = None;
        wait_until(
            || {
                let log = client
                    .agent_session_log(row.id, None)
                    .expect("read the log");
                operation = log.operation;
                operation.is_some()
            },
            "what is asked",
        );
        let operation = operation.unwrap();
        assert_eq!(operation.request_id, asked);
        (waiting.summary.unwrap(), operation)
    };
    let answer = |request_id: &str, decision| {
        decider.request(ControlRequest::AgentSessionDecision {
            id: row.id,
            request_id: request_id.to_string(),
            decision,
        })
    };

    let (summary, asked) = ask(0);
    assert!(summary.ends_with('…'), "cut without a word: {summary}");
    assert_eq!(asked.operation.tool, "Bash");
    assert_eq!(asked.operation.text, format!("command:\n{command}"));
    assert!(asked.operation.complete);
    answer(&asked.request_id, AgentSessionDecision::Allow).expect("allow the whole command");
    wait_file(&step("done", 0), "the allowed hook returning");
    let out = std::fs::read_to_string(step("out", 0)).unwrap();
    assert!(out.contains("\"behavior\":\"allow\""), "{out}");
    let log = client.agent_session_log(row.id, None).unwrap();
    assert_eq!(log.operation, None, "an answered request is still open");

    let (summary, asked) = ask(1);
    assert_eq!(summary, "/work/notes.txt");
    assert_eq!(asked.operation.tool, "Write");
    assert_eq!(
        asked.operation.text,
        format!("file_path: \"/work/notes.txt\"\ncontent:\n{content}")
    );
    assert!(asked.operation.complete);
    // Neither the tree every client gets, nor the disk, holds what is written.
    let held = |text: &str| text.contains("notes.txt");
    let tells = |text: &str| text.contains("last line of the file");
    let tree = format!("{:?}", machine(&client));
    assert!(held(&tree) && !tells(&tree), "{tree}");
    let mut on_disk = String::new();
    wait_until(
        || {
            on_disk = std::fs::read_to_string(daemon.machine_file()).unwrap_or_default();
            held(&on_disk)
        },
        "the tree on disk",
    );
    assert!(!tells(&on_disk), "{on_disk}");
    let history = dir.join("agent-session-history");
    wait_until(
        || {
            on_disk = std::fs::read_dir(&history)
                .into_iter()
                .flatten()
                .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap_or_default())
                .collect();
            held(&on_disk)
        },
        "the history the config turned on",
    );
    assert!(!tells(&on_disk), "{on_disk}");
    answer(&asked.request_id, AgentSessionDecision::Allow).expect("allow the whole file");
    wait_file(&step("done", 1), "the second allowed hook returning");

    let (_, asked) = ask(2);
    assert_eq!(asked.operation.tool, "Write");
    assert!(!asked.operation.complete);
    let refused = answer(&asked.request_id, AgentSessionDecision::Allow)
        .expect_err("allowed what nobody could read");
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        !step("done", 2).exists(),
        "a refused answer let the hook go"
    );
    answer(&asked.request_id, AgentSessionDecision::Deny).expect("deny it all the same");
    wait_file(&step("done", 2), "the denied hook returning");
    let out = std::fs::read_to_string(step("out", 2)).unwrap();
    assert!(out.contains("\"behavior\":\"deny\""), "{out}");
}

/// A daemon from before the operation knows only the summary, and lets a
/// window allow the call by it. The hook knows better.
#[test]
fn a_hook_passes_on_no_allow_for_what_it_could_not_show() {
    use tty7_core::core::agent_session::AgentSessionDecision;

    let dir = tempfile::TempDir::new().unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
    let (answer, answers) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let reply = match ClientMsg::read(&mut stream).unwrap() {
                ClientMsg::Version => DaemonMsg::Version(DaemonVersion::current()),
                ClientMsg::AgentEvent { .. } => DaemonMsg::AgentDecision {
                    decision: Some(answers.recv().unwrap()),
                },
                other => panic!("the hook sent {other:?}"),
            };
            reply.encode(&mut stream).unwrap();
        }
    });
    let hook = |command: &str, decision| {
        answer.send(decision).unwrap();
        let payload = dir.path().join("payload.json");
        let call = format!(r#""tool_name":"Bash","tool_input":{{"command":{command:?}}}"#);
        std::fs::write(&payload, format!(r#"{{"session_id":"main",{call}}}"#)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_tty7-server"))
            .args(["agent-hook", "claude", "permission-request"])
            .env_clear()
            .env("HOME", dir.path())
            .env("TTY7", "1")
            .env("TTY7_PANE", "7")
            .env("TTY7_CONFIG_DIR", dir.path())
            .stdin(std::fs::File::open(&payload).unwrap())
            .stderr(Stdio::null())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };

    let long = "ls ".repeat(10_000);
    let out = hook("ls", AgentSessionDecision::Allow);
    assert!(out.contains("\"behavior\":\"allow\""), "{out}");
    assert_eq!(hook(&long, AgentSessionDecision::Allow), "");
    let out = hook(&long, AgentSessionDecision::Deny);
    assert!(out.contains("\"behavior\":\"deny\""), "{out}");
}

/// A pane is spawned first and put in the tree after, and what runs in it can
/// be recognized in between. It is recognized once: the tree has to be told
/// again when it takes the pane in.
#[test]
fn an_agent_recognized_before_its_pane_is_registered_reaches_the_tree() {
    let daemon = Daemon::start();
    let client = daemon.control();
    let ws = create_workspace(&client, "work");
    let mut pane = daemon
        .panes()
        .spawn(
            Some(daemon.dir.path().to_path_buf()),
            WinSize {
                cols: 100,
                rows: 30,
                cell_w: 8,
                cell_h: 16,
            },
            Some(ShellSpec {
                program: "/bin/bash".into(),
                args: vec![
                    "-c".into(),
                    "exec -a codex /bin/bash -c 'while :; do echo READY; sleep 0.05; done'".into(),
                ],
                args_are_tty7_defaults: false,
            }),
            None,
            Some(ws.id.to_string()),
        )
        .expect("spawn fake pane agent");

    // Output read after the agent was announced: by then the report of it to
    // the tree, made at the end of the read that found it, is over.
    pane.set_recv_timeout(Some(WAIT)).unwrap();
    let mut recognized = false;
    loop {
        match pane.recv().expect("the pane's stream") {
            DaemonMsg::Agent(Some(CLIAgent::Codex)) => recognized = true,
            DaemonMsg::Output(_) if recognized => break,
            _ => {}
        }
    }
    let before = machine(&client);
    assert!(
        before.panes.iter().all(|pane| pane.agent.is_none()),
        "the tree has no record of the pane to have kept the agent in: {before:#?}"
    );

    create_tab(&client, ws.id, pane.pane_id(), daemon.dir.path());
    let tree = machine(&client);
    assert_eq!(
        tree.panes[0].agent.as_ref().map(|facts| facts.agent),
        Some(CLIAgent::Codex)
    );
}

/// Agents behind something that stays in front of them: a script that starts
/// one without `exec`, as `npx` does as well. The process in front of the pane
/// is then not the one that the agent reports as its own.
mod wrapped_agent {
    use super::*;

    /// Stands in for an agent. Called as `agent NAME`, it does what the test
    /// writes into the files of that name, one after the other, until one says
    /// `over=1`. From `draws=1` on it writes to the terminal all the time, as
    /// an agent at work does.
    const AGENT: &str = r#"#!/bin/bash
report() {
    if [[ -n $PI ]]; then
        printf '{"session_id":"%s","agent_pid":%d}' "$2" "$$" | "$HOOK" agent-hook pi "$1"
    else
        printf '{"session_id":"%s","hook_event_name":"%s"}' "$2" "$1" |
            CLAUDE_PID=$$ "$HOOK" agent-hook claude "$1"
    fi
}
n=0
while [[ -z $over ]]; do
    if [[ -f "$DIR/$1.$n.go" ]]; then
        . "$DIR/$1.$n"
        : > "$DIR/$1.$n.done"
        n=$((n + 1))
    fi
    [[ -n $draws ]] && echo .
    sleep 0.05
done
"#;

    struct Wrapped {
        daemon: Daemon,
        client: ControlClient,
        dir: PathBuf,
        pane: u64,
        steps: std::collections::HashMap<String, usize>,
    }

    impl Wrapped {
        /// A pane whose shell is `shell`, given the command line of the script
        /// `cc`. The config file says that `cc` is Claude.
        fn start(script: &str, shell: impl FnOnce(&Path) -> Vec<String>) -> Self {
            let daemon = Daemon::start_with_config(r#"{"agent_commands": {"cc": "claude"}}"#);
            let client = daemon.control();
            let ws = create_workspace(&client, "work");
            let dir = daemon.dir.path().to_path_buf();
            let agent = dir.join("agent.sh");
            std::fs::write(&agent, AGENT).unwrap();
            let cc = dir.join("cc");
            std::fs::write(
                &cc,
                format!(
                    "#!/bin/bash\nexport DIR={} HOOK={}\nagent() {{ /bin/bash {} \"$@\"; }}\n{script}\n",
                    quote(&dir),
                    quote(Path::new(env!("CARGO_BIN_EXE_tty7-server"))),
                    quote(&agent),
                ),
            )
            .unwrap();
            let pane = daemon
                .panes()
                .spawn(
                    Some(dir.clone()),
                    WinSize {
                        cols: 100,
                        rows: 30,
                        cell_w: 8,
                        cell_h: 16,
                    },
                    Some(ShellSpec {
                        program: "/bin/bash".into(),
                        args: shell(&cc),
                        args_are_tty7_defaults: false,
                    }),
                    None,
                    Some(ws.id.to_string()),
                )
                .expect("spawn the pane")
                .pane_id();
            create_tab(&client, ws.id, pane, &dir);
            Self {
                daemon,
                client,
                dir,
                pane,
                steps: Default::default(),
            }
        }

        /// Has the agent `name` do `lines`, without waiting for it.
        fn begin(&mut self, name: &str, lines: &str) -> PathBuf {
            let n = self.steps.entry(name.into()).or_default();
            let step = self.dir.join(format!("{name}.{n}"));
            *n += 1;
            std::fs::write(&step, lines).unwrap();
            std::fs::write(step.with_file_name(format!("{name}.{}.go", *n - 1)), "").unwrap();
            step.with_file_name(format!("{name}.{}.done", *n - 1))
        }

        /// As [`Self::begin`], and returns once it is done. A report is by then
        /// where it belongs: the hook waits for the server to have taken it.
        fn run(&mut self, name: &str, lines: &str) {
            let done = self.begin(name, lines);
            wait_file(&done, &format!("{name}: {lines}"));
        }

        /// Until the server has looked at what is in front of the pane, and
        /// found the script there.
        fn wait_until_noticed(&self) {
            wait_until(
                || {
                    machine(&self.client).panes.iter().any(|pane| {
                        pane.id == self.pane
                            && pane.agent.as_ref().is_some_and(|facts| {
                                facts.agent == CLIAgent::Claude
                                    && facts.launch_argv.as_ref().is_some_and(|argv| {
                                        argv.iter().any(|arg| arg.ends_with("/cc"))
                                    })
                            })
                    })
                },
                "the script in front of the pane",
            );
        }

        /// The session the pane is in, and its status.
        fn pane(&self) -> Option<(String, AgentStatus)> {
            agent_states(&self.client)
                .into_iter()
                .find(|state| state.pane_id == self.pane)
                .and_then(|state| Some((state.state.session_id?, state.state.status)))
        }

        /// What the pane has beside its own agent: the session, whose it is,
        /// and whether it is over.
        fn children(&self) -> Vec<(String, String, bool)> {
            let mut rows: Vec<_> = sessions(&machine(&self.client))
                .into_iter()
                .map(|row| {
                    assert_eq!(row.parent, Some(ParentRef::Pane { pane: self.pane }));
                    let over = row.phase == SessionPhase::Ended;
                    (row.external_id.unwrap_or_default(), row.agent, over)
                })
                .collect();
            rows.sort();
            rows
        }
    }

    fn at_work(session: &str) -> Option<(String, AgentStatus)> {
        Some((session.into(), AgentStatus::Working))
    }

    /// What `/clear` reports, and the next prompt after it.
    const CLEAR: &str =
        "report session-end first\nreport session-start second\nreport prompt-submit second";

    #[test]
    fn an_agent_started_by_a_script_that_is_already_noticed_is_the_panes_own() {
        let script = r#"[[ $2 = pi ]] && export PI=1
[[ -z $2 ]] || exec -a "$2" /bin/bash "$DIR/agent.sh" "$1"
agent $1
exit $?"#;
        let mut pane = Wrapped::start(script, |_| {
            vec!["--norc".into(), "--noprofile".into(), "-i".into()]
        });
        // Typed at a prompt, so each gets a process group of its own.
        let cc = format!("/bin/bash {}", quote(&pane.dir.join("cc")));
        let line = format!(
            "{cc} main; {cc} again; {cc} direct claude > /dev/null; {cc} other pi; {cc} last\n"
        );
        pane.daemon
            .panes()
            .send_input(pane.pane, line.as_bytes())
            .unwrap();
        pane.run("main", "draws=1");
        pane.wait_until_noticed();

        pane.run("main", "report session-start first");
        assert_eq!(pane.pane(), Some(("first".into(), AgentStatus::Idle)));
        pane.run("main", "report prompt-submit first");
        assert_eq!(pane.pane(), at_work("first"));
        pane.run("main", CLEAR);
        assert_eq!(pane.pane(), at_work("second"));

        // Reports before it writes anything, so the script that was noticed is
        // still the one before.
        pane.run("main", "over=1");
        pane.run(
            "again",
            "report session-start third\nreport prompt-submit third",
        );
        assert_eq!(pane.pane(), at_work("third"));
        // Is itself in front, and never writes to the terminal.
        pane.run("again", "over=1");
        pane.run(
            "direct",
            "report session-start fourth\nreport prompt-submit fourth",
        );
        assert_eq!(pane.pane(), at_work("fourth"));

        // Likewise when the one before was another kind of agent.
        pane.run("direct", "over=1");
        pane.run("other", "draws=1\nreport session-start fifth");
        wait_until(
            || pane.pane() == Some(("fifth".into(), AgentStatus::Idle)),
            "the other agent in front of the pane",
        );
        // Quiet first, so that nobody is still looking at it when it is gone.
        pane.run("other", "draws=");
        pane.run("other", "over=1");
        pane.run(
            "last",
            "report session-start sixth\nreport prompt-submit sixth",
        );
        assert_eq!(pane.pane(), at_work("sixth"));
        assert_eq!(pane.children(), []);
    }

    #[test]
    fn an_agent_that_reports_before_its_script_is_noticed_keeps_the_pane_after_a_clear() {
        // Nothing is written to the terminal until the agent has reported, and
        // the server looks at what is in front only when something is.
        let script = |cc: &Path| vec![cc.to_string_lossy().into_owned()];
        // The shim of a version manager runs under the name of the agent.
        let shim = |cc: &Path| {
            let line = format!("exec -a claude /bin/bash {}", quote(cc));
            vec!["-c".into(), line]
        };
        let shells: [&dyn Fn(&Path) -> Vec<String>; 2] = [&script, &shim];
        for shell in shells {
            let mut pane = Wrapped::start("agent main\nexit $?", shell);
            pane.run(
                "main",
                "report session-start first\nreport prompt-submit first",
            );
            assert_eq!(pane.pane(), at_work("first"));
            pane.run("main", "draws=1");
            pane.wait_until_noticed();
            assert_eq!(pane.pane(), at_work("first"));

            pane.run("main", CLEAR);
            assert_eq!(pane.pane(), at_work("second"));
            assert_eq!(pane.children(), []);
        }
    }

    /// Everything here is started by the script, or by an agent it started, and
    /// most of it is in the process group in front.
    #[test]
    fn only_the_agent_that_has_the_terminal_takes_the_pane() {
        let mut pane = Wrapped::start(
            r#"echo up
answer=$(agent captured)
agent unattended < /dev/null
PI=1 agent other
set -m
agent aside &
set +m
wait
agent main
agent next
exit $?"#,
            |cc| vec![cc.to_string_lossy().into_owned()],
        );
        pane.wait_until_noticed();

        let run = |name: &str| {
            format!(
                "report session-start {name}\nreport prompt-submit {name}\nreport session-end {name}\nover=1"
            )
        };
        for name in ["captured", "unattended", "other", "aside"] {
            pane.run(name, &run(name));
            assert_eq!(pane.pane(), None, "{name} is not the pane's own");
        }
        let claude = |name: &str| (name.to_string(), "claude".to_string(), true);
        let mut children = vec![
            claude("aside"),
            claude("captured"),
            ("other".into(), "pi".into(), true),
            claude("unattended"),
        ];
        assert_eq!(pane.children(), children);

        pane.run(
            "main",
            "report session-start main\nreport prompt-submit main",
        );
        assert_eq!(pane.pane(), at_work("main"));

        // One that the pane's own starts stays a child, also when it is given
        // the terminal.
        let nested = pane.begin(
            "main",
            r#"/bin/bash "$DIR/agent.sh" piped < /dev/null | cat
/bin/bash "$DIR/agent.sh" nested"#,
        );
        for name in ["piped", "nested"] {
            pane.run(name, &run(name));
            assert_eq!(pane.pane(), at_work("main"), "{name} is a child");
        }
        wait_file(&nested, "the agents that the main one started");
        children.extend([claude("piped"), claude("nested")]);
        children.sort();
        assert_eq!(pane.children(), children);

        // The next one that the script starts comes in its place.
        pane.run("main", "report session-end main\nover=1");
        pane.run(
            "next",
            "report session-start next\nreport prompt-submit next",
        );
        assert_eq!(pane.pane(), at_work("next"));
        assert_eq!(pane.children(), children);
    }
}
