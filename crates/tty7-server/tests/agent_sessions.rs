//! End-to-end Phase 1c virtual agent sessions: control reports, logs, TTL,
//! recovery, feature gating, and one-hop remote forwarding.
#![cfg(unix)]

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tty7_core::client::{ControlClient, PaneClient};
use tty7_core::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionIdentity, AgentSessionLogEntry,
    AgentSessionSummary, ParentRef, ReportedBy, SessionCapabilities, SessionOutcome, SessionPhase,
    WaitingKind,
};
use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};
use tty7_core::core::machine::{
    AgentFacts, LayoutDelta, MACHINE_FILE, MachineStore, PaneSeed, Tab, Workspace,
};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{
    AgentSessionLogReply, AgentSessionReport, AgentSessionReportAck, CONTROL_VERSION,
    ControlClientMsg, ControlEvent, ControlHello, ControlHelloOk, ControlReply, ControlRequest,
    ControlServerMsg, ReplyOk, WireErrorKind, feature,
};
use tty7_core::daemon::protocol::PROTOCOL_VERSION;
use tty7_core::host::Host;
use tty7_core::host::remote::RemoteHost;
use tty7_core::host::server::{Services, serve_with};

const READY_WITHIN: Duration = Duration::from_secs(30);

struct Daemon {
    child: Child,
    data_dir: PathBuf,
    control_sock: PathBuf,
    pane_sock: PathBuf,
    binary: PathBuf,
}

impl Daemon {
    fn start(dir: &Path) -> Daemon {
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"));
        let control_sock = dir.join("control.sock");
        let pane_sock = dir.join("daemon.sock");
        let mut cmd = Command::new(&binary);
        cmd.arg("--daemon")
            .arg("--config-dir")
            .arg(dir)
            .env_clear()
            .env("HOME", dir)
            .env("TTY7_DATA_DIR", dir)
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
            data_dir: dir.to_path_buf(),
            control_sock,
            pane_sock,
            binary,
        };
        daemon.await_ready();
        daemon
    }

    fn await_ready(&self) {
        let deadline = Instant::now() + READY_WITHIN;
        loop {
            let control_ok = ControlClient::connect_at(
                &self.control_sock,
                &ControlHello::host_rpc("ready", "test"),
            )
            .is_ok();
            let pane_ok = PaneClient::at(&self.pane_sock).version().is_ok();
            if control_ok && pane_ok {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon did not become ready within {READY_WITHIN:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn connect(&self, token: &str) -> ControlClient {
        ControlClient::connect_at(&self.control_sock, &ControlHello::host_rpc(token, "test"))
            .expect("control handshake")
    }

    fn hand_off(&self) {
        PaneClient::at(&self.pane_sock)
            .hand_off(&self.binary)
            .expect("daemon handoff");
        self.await_ready();
    }

    fn instance(&self) -> String {
        PaneClient::at(&self.pane_sock)
            .version()
            .expect("daemon version")
            .instance
    }

    fn machine_file(&self) -> PathBuf {
        self.data_dir.join(MACHINE_FILE)
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn identity(agent: &str, external: &str) -> AgentSessionIdentity {
    AgentSessionIdentity {
        parent: None,
        agent: agent.into(),
        external_id: Some(external.into()),
        external_sub_id: None,
        instance: None,
    }
}

fn start_report(
    identity: AgentSessionIdentity,
    workspace: Option<WorkspaceId>,
) -> AgentSessionReport {
    AgentSessionReport::Start {
        id: None,
        identity,
        title: None,
        cwd: None,
        project_root: None,
        group: None,
        workspace,
        resumable: false,
        capabilities: SessionCapabilities::default(),
        reported_by: ReportedBy::Explicit,
    }
}

fn create_workspace(client: &ControlClient, name: &str) -> Workspace {
    match client
        .request(ControlRequest::WorkspaceCreate {
            name: Some(name.into()),
            workspace: None,
        })
        .expect("create workspace")
    {
        ReplyOk::WorkspaceTree(ws) => *ws,
        other => panic!("expected WorkspaceTree, got {other:?}"),
    }
}

fn create_tab(
    client: &ControlClient,
    workspace: WorkspaceId,
    pane: u64,
    cwd: &str,
    facts: Option<AgentFacts>,
) -> Tab {
    let mut seed = PaneSeed::bare(pane);
    seed.cwd = Some(cwd.into());
    seed.agent = facts;
    match client
        .request(ControlRequest::TabCreate {
            workspace,
            at: None,
            pane: seed,
            tab: None,
        })
        .expect("create tab")
    {
        ReplyOk::TabTree(tab) => *tab,
        other => panic!("expected TabTree, got {other:?}"),
    }
}

fn machine(client: &ControlClient) -> tty7_core::core::machine::Machine {
    match client
        .request(ControlRequest::MachineGet)
        .expect("MachineGet")
    {
        ReplyOk::MachineTree(tree) => *tree,
        other => panic!("expected MachineTree, got {other:?}"),
    }
}

fn workspace_tree(client: &ControlClient, workspace: WorkspaceId) -> Workspace {
    match client
        .request(ControlRequest::WorkspaceTree { workspace })
        .expect("WorkspaceTree")
    {
        ReplyOk::WorkspaceTree(ws) => *ws,
        other => panic!("expected WorkspaceTree, got {other:?}"),
    }
}

fn wait_for_events(
    client: &ControlClient,
    mut done: impl FnMut(&[ControlEvent]) -> bool,
) -> Vec<ControlEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    while !done(&seen) {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "events did not arrive; saw {seen:?}");
        if let Some(event) = client.next_event(left.min(Duration::from_millis(200))) {
            seen.push(event);
        }
    }
    seen
}

fn poll_machine_file(path: &Path, mut check: impl FnMut(&str) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && check(&text)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "machine file never reached the expected shape"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct RawClient {
    stream: UnixStream,
    next_id: u64,
    events: Vec<ControlEvent>,
    hello: ControlHelloOk,
}

impl RawClient {
    fn connect_path(path: &Path, features: Vec<String>) -> RawClient {
        let stream = UnixStream::connect(path).expect("connect raw control");
        Self::connect_stream(stream, features)
    }

    fn connect_stream(stream: UnixStream, features: Vec<String>) -> RawClient {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut hello = ControlHello::host_rpc("raw", "test");
        hello.features = features;
        let mut client = RawClient {
            stream,
            next_id: 1,
            events: Vec::new(),
            hello: ControlHelloOk {
                control_version: CONTROL_VERSION,
                protocol_version: PROTOCOL_VERSION,
                build: String::new(),
                separator: '/',
                home: String::new(),
                features: Vec::new(),
                instance: String::new(),
            },
        };
        ControlClientMsg::Hello(hello)
            .encode(&mut client.stream)
            .expect("send hello");
        loop {
            match ControlServerMsg::read(&mut client.stream).expect("read hello ok") {
                ControlServerMsg::HelloOk(ok) => {
                    client.hello = ok;
                    return client;
                }
                ControlServerMsg::Event(event) => client.events.push(event),
                other => panic!("expected HelloOk, got {other:?}"),
            }
        }
    }

    fn call(&mut self, req: ControlRequest) -> ControlReply {
        let req_id = self.next_id;
        self.next_id += 1;
        ControlClientMsg::Request { req_id, req }
            .encode(&mut self.stream)
            .expect("send raw request");
        loop {
            match ControlServerMsg::read(&mut self.stream).expect("read raw response") {
                ControlServerMsg::Response { req_id: got, reply } if got == req_id => return reply,
                ControlServerMsg::Response { req_id: got, .. } => {
                    panic!("unexpected response id {got} while waiting for {req_id}")
                }
                ControlServerMsg::ResponseBlob { .. } => panic!("unexpected blob response"),
                ControlServerMsg::Event(event) => self.events.push(event),
                ControlServerMsg::HelloOk(_) => panic!("unexpected second HelloOk"),
            }
        }
    }

    fn drain_events(&mut self, wait: Duration) -> Vec<ControlEvent> {
        self.stream.set_read_timeout(Some(wait)).unwrap();
        let mut drained = Vec::new();
        loop {
            match ControlServerMsg::read(&mut self.stream) {
                Ok(ControlServerMsg::Event(event)) => drained.push(event),
                Ok(ControlServerMsg::Response { .. })
                | Ok(ControlServerMsg::ResponseBlob { .. })
                | Ok(ControlServerMsg::HelloOk(_)) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) || e.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                Err(e) => panic!("drain events failed: {e}"),
            }
        }
        self.stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        drained
    }
}

#[test]
fn lifecycle_reports_events_log_dismiss_activity_and_parent_isolation() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("lifecycle");
    assert!(client.supports_agent_sessions());
    let ws = create_workspace(&client, "work");
    let pane_facts = AgentFacts {
        agent: CLIAgent::Claude,
        session_id: Some("pane-session".into()),
        launch_argv: Some(vec!["claude".into()]),
        status: Some(AgentStatus::Working),
    };
    let _tab = create_tab(&client, ws.id, 42, "/tmp/work", Some(pane_facts.clone()));
    let before = machine(&client);
    assert_eq!(before.workspaces.len(), 1);
    assert_eq!(before.panes.len(), 1);
    let before_ws = workspace_tree(&client, ws.id);

    let started = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: AgentSessionIdentity {
                parent: Some(ParentRef::Pane { pane: 42 }),
                ..identity(" Claude ", " ext-1 ")
            },
            title: Some("parser fix".into()),
            cwd: Some("/tmp/work".into()),
            project_root: Some("/tmp/project".into()),
            group: None,
            workspace: None,
            resumable: true,
            capabilities: SessionCapabilities {
                decision_via_hook: false,
                input_channel: true,
            },
            reported_by: ReportedBy::Trace,
        })
        .expect("start report");
    assert!(started.created && started.applied && started.revision == 1);
    let id = started.id;

    // Summaries arrive through normal machine/layout paths, and the activity
    // event carries only id + revision.
    let events = wait_for_events(&client, |seen| {
        seen.iter().any(|e| matches!(e, ControlEvent::AgentSessionActivity { id: seen_id, .. } if *seen_id == id))
            && seen.iter().any(|e| matches!(e, ControlEvent::Layout { delta: LayoutDelta::AgentSessionChanged { session }, .. } if session.id == id))
    });
    assert!(events.iter().any(|e| matches!(
        e,
        ControlEvent::AgentSessionActivity { id: seen, revision: 1 } if *seen == id
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ControlEvent::Layout {
            delta: LayoutDelta::AgentSessionChanged { session },
            ..
        } if session.id == id && session.phase == SessionPhase::Starting
    )));

    let after_start = machine(&client);
    assert_eq!(
        after_start.panes, before.panes,
        "no pane was created or changed"
    );
    let after_ws = workspace_tree(&client, ws.id);
    assert_eq!(
        after_ws.tabs, before_ws.tabs,
        "tabs and pane root are unchanged"
    );
    assert_eq!(after_ws.agent_sessions.len(), 1);
    assert_eq!(after_ws.agent_sessions[0].id, id);
    assert_eq!(after_start.workspaces[0].tabs, before.workspaces[0].tabs);
    assert_eq!(after_start.panes[0].agent, Some(pane_facts));
    let summary = machine(&client).agent_session(id).cloned().unwrap();
    assert_eq!(summary.workspace, ws.id);
    assert_eq!(summary.parent, Some(ParentRef::Pane { pane: 42 }));
    assert_eq!(summary.agent, "claude");
    assert_eq!(summary.external_id.as_deref(), Some("ext-1"));
    assert_eq!(summary.title, "parser fix");
    assert_eq!(summary.reported_by, ReportedBy::Trace);
    assert!(summary.resumable);
    assert!(summary.capabilities.input_channel);

    // Event stream updates summary and revision.
    let ack = client
        .agent_session_event(
            id,
            AgentSessionEventKind::Prompt {
                text: "write tests".into(),
            },
            Some(ReportedBy::Hook),
        )
        .unwrap();
    assert_eq!((ack.revision, ack.created, ack.applied), (2, false, true));
    let ack = client
        .agent_session_event(
            id,
            AgentSessionEventKind::Activity {
                phase: tty7_core::core::agent_session::ActivityPhase::Start,
                tool: Some("bash".into()),
                summary: "cargo test".into(),
            },
            None,
        )
        .unwrap();
    assert_eq!(ack.revision, 3);
    let ack = client
        .agent_session_event(
            id,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: Some("allow?".into()),
                request_id: Some("req-1".into()),
            },
            None,
        )
        .unwrap();
    assert_eq!(ack.revision, 4);
    let waiting_summary = machine(&client).agent_session(id).cloned().unwrap();
    assert_eq!(waiting_summary.phase, SessionPhase::Running);
    assert_eq!(waiting_summary.status, AgentStatus::Waiting);
    assert_eq!(waiting_summary.reported_by, ReportedBy::Hook);
    assert_eq!(waiting_summary.current.as_deref(), Some("cargo test"));
    assert!(waiting_summary.waiting.is_some());

    // Late reply after TurnDone appends to the ring but keeps status done.
    client
        .agent_session_event(id, AgentSessionEventKind::TurnDone, None)
        .unwrap();
    let reply = client
        .agent_session_event(
            id,
            AgentSessionEventKind::Reply {
                text: "done".into(),
            },
            None,
        )
        .unwrap();
    assert_eq!(reply.revision, 6);
    assert_eq!(
        machine(&client).agent_session(id).unwrap().status,
        AgentStatus::Done
    );

    let all = client.agent_session_log(id, None).unwrap();
    assert_eq!(all.id, id);
    assert!(!all.truncated);
    assert!(all.entries.len() >= 6);
    let limit2 = client.agent_session_log(id, Some(2)).unwrap();
    assert_eq!(limit2.entries.len(), 2);
    assert!(limit2.truncated);
    assert!(limit2.entries[0].seq < limit2.entries[1].seq);
    let err = client.agent_session_log(id, Some(0)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Active dismiss is refused with the exact message.
    let err = client.agent_session_dismiss(id).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        err.to_string(),
        "agent session is active; only ended or lost sessions can be dismissed"
    );

    // End then dismiss produces AgentSessionChanged then AgentSessionRemoved.
    let ended = client
        .agent_session_end(id, SessionOutcome::Succeeded, Some("finished".into()), None)
        .unwrap();
    assert!(ended.applied && !ended.created);
    let ended_summary = machine(&client).agent_session(id).cloned().unwrap();
    assert_eq!(ended_summary.phase, SessionPhase::Ended);
    assert_eq!(ended_summary.outcome, Some(SessionOutcome::Succeeded));
    client.agent_session_dismiss(id).unwrap();
    assert!(machine(&client).agent_session(id).is_none());
    let removal_events = wait_for_events(&client, |seen| {
        seen.iter().any(|e| {
            matches!(
                e,
                ControlEvent::Layout {
                    delta: LayoutDelta::AgentSessionRemoved { id: seen_id },
                    ..
                } if *seen_id == id
            )
        })
    });
    assert!(removal_events.iter().any(|e| matches!(
        e,
        ControlEvent::Layout { delta: LayoutDelta::AgentSessionRemoved { id: seen_id }, .. }
            if *seen_id == id
    )));

    // Unknown ids are not_found for log/dismiss/event/end.
    let unknown = AgentSessionId::new();
    for err in [
        client.agent_session_log(unknown, None).unwrap_err(),
        client.agent_session_dismiss(unknown).unwrap_err(),
        client
            .agent_session_event(unknown, AgentSessionEventKind::TurnDone, None)
            .unwrap_err(),
        client
            .agent_session_end(unknown, SessionOutcome::Unknown, None, None)
            .unwrap_err(),
    ] {
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(err.to_string(), "no such agent session");
    }

    // Deleting a workspace removes its summaries immediately.
    let doomed = client
        .agent_session_start(start_report(identity("pi", "doomed"), Some(ws.id)))
        .unwrap();
    client
        .request(ControlRequest::WorkspaceRemove { workspace: ws.id })
        .unwrap();
    assert!(machine(&client).agent_session(doomed.id).is_none());
    let err = client.agent_session_log(doomed.id, None).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
}

#[test]
fn old_connection_receives_no_new_variants_and_never_limit_exceeded() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("new");
    let ws = create_workspace(&client, "work");

    let mut old = RawClient::connect_path(&daemon.control_sock, Vec::new());
    // Known baseline request works and the server did not close the old link.
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old connection Ping failed: {other:?}"),
    }

    // New request from an old connection is refused before any registry work,
    // with an error kind that connection understands, and the link survives.
    let raw_start = match old.call(ControlRequest::AgentSessionReport {
        report: start_report(identity("pi", "old"), Some(ws.id)),
    }) {
        ControlReply::Err(e) => e,
        other => panic!("expected refusal, got {other:?}"),
    };
    assert_ne!(raw_start.kind, WireErrorKind::LimitExceeded);
    assert_eq!(raw_start.kind, WireErrorKind::InvalidInput);
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old link dropped after refused request: {other:?}"),
    }

    // A new connection's applied report pushes only gated variants; the old
    // connection sees none of Activity, AgentSessionChanged, or Removed.
    let started = client
        .agent_session_start(start_report(identity("pi", "new-one"), Some(ws.id)))
        .unwrap();
    let _ = wait_for_events(&client, |seen| {
        seen.iter().any(
            |e| matches!(e, ControlEvent::AgentSessionActivity { id, .. } if *id == started.id),
        )
    });
    std::thread::sleep(Duration::from_millis(100));
    let old_events = old.drain_events(Duration::from_millis(250));
    assert!(
        !old_events.iter().any(|e| matches!(
            e,
            ControlEvent::AgentSessionActivity { .. }
                | ControlEvent::Layout {
                    delta: LayoutDelta::AgentSessionChanged { .. }
                        | LayoutDelta::AgentSessionRemoved { .. },
                    ..
                }
        )),
        "old connection received a new variant: {old_events:?}"
    );

    client
        .agent_session_end(started.id, SessionOutcome::Succeeded, None, None)
        .unwrap();
    client.agent_session_dismiss(started.id).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let old_events = old.drain_events(Duration::from_millis(250));
    assert!(
        !old_events.iter().any(|e| matches!(
            e,
            ControlEvent::AgentSessionActivity { .. }
                | ControlEvent::Layout {
                    delta: LayoutDelta::AgentSessionChanged { .. }
                        | LayoutDelta::AgentSessionRemoved { .. },
                    ..
                }
        )),
        "old connection received a new variant: {old_events:?}"
    );
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old link dropped: {other:?}"),
    }
}

#[test]
fn capacity_rejection_uses_limit_exceeded_wire_kind_only_on_new_feature_connection() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("setup");
    let ws = create_workspace(&client, "full");
    drop(client);

    let mut raw =
        RawClient::connect_path(&daemon.control_sock, vec![feature::AGENT_SESSIONS.into()]);
    assert!(raw.hello.has_feature(feature::AGENT_SESSIONS));
    for n in 0..64u32 {
        let reply = raw.call(ControlRequest::AgentSessionReport {
            report: start_report(identity("pi", &format!("s-{n}")), Some(ws.id)),
        });
        match reply {
            ControlReply::Ok(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                created: true,
                ..
            })) => {}
            other => panic!("session {n} was not created: {other:?}"),
        }
    }
    let err = match raw.call(ControlRequest::AgentSessionReport {
        report: start_report(identity("pi", "over"), Some(ws.id)),
    }) {
        ControlReply::Err(e) => e,
        other => panic!("expected LimitExceeded, got {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::LimitExceeded);
    assert!(err.msg.contains(&ws.id.to_string()), "{}", err.msg);
    assert!(err.msg.contains("64"), "{}", err.msg);
    assert!(err.msg.contains("workspace"), "{}", err.msg);

    // The same over-cap request from an old connection is refused by the
    // feature gate with InvalidInput, never LimitExceeded, and no push leaks.
    let mut old = RawClient::connect_path(&daemon.control_sock, Vec::new());
    let err = match old.call(ControlRequest::AgentSessionReport {
        report: start_report(identity("pi", "old-over"), Some(ws.id)),
    }) {
        ControlReply::Err(e) => e,
        other => panic!("expected gate refusal, got {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::InvalidInput);
    assert_ne!(err.kind, WireErrorKind::LimitExceeded);
    // An existing-session event is allowed at the cap.
    let existing = raw.call(ControlRequest::MachineGet);
    let machine = match existing {
        ControlReply::Ok(ReplyOk::MachineTree(tree)) => *tree,
        other => panic!("MachineGet failed: {other:?}"),
    };
    let id = machine.workspaces[0].agent_sessions[0].id;
    match raw.call(ControlRequest::AgentSessionReport {
        report: AgentSessionReport::Event {
            id,
            event: AgentSessionEventKind::Prompt {
                text: "still allowed".into(),
            },
            reported_by: None,
        },
    }) {
        ControlReply::Ok(ReplyOk::AgentSessionReport(ack)) => assert!(ack.applied),
        other => panic!("existing event at cap failed: {other:?}"),
    }
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old link dropped: {other:?}"),
    }
}

fn check_recovered(
    client: &ControlClient,
    ws: WorkspaceId,
    active: AgentSessionId,
    active_revision_before: u64,
    ended: AgentSessionId,
    ended_before: &AgentSessionSummary,
) {
    let tree = machine(client);
    let active_after = tree
        .agent_session(active)
        .cloned()
        .expect("active row kept");
    assert_eq!(active_after.phase, SessionPhase::Lost);
    assert_eq!(active_after.status, AgentStatus::Idle);
    assert!(active_after.lost_at.is_some());
    assert_eq!(active_after.revision, active_revision_before + 1);
    assert_eq!(active_after.waiting, None);
    assert_eq!(active_after.current, None);
    assert_eq!(active_after.outcome, None);
    let ended_after = tree.agent_session(ended).cloned().expect("ended row kept");
    assert_eq!(ended_after, *ended_before);

    // Rings never cross restart/exec.
    assert!(
        client
            .agent_session_log(active, None)
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(
        client
            .agent_session_log(ended, None)
            .unwrap()
            .entries
            .is_empty()
    );

    // Reattach via matching Start clears lost_at and starts a fresh ring.
    let reattached = client
        .agent_session_start(start_report(identity("pi", "s1"), Some(ws)))
        .unwrap();
    assert_eq!(reattached.id, active);
    assert!(!reattached.created && reattached.applied);
    let resumed = machine(client).agent_session(active).cloned().unwrap();
    assert_eq!(resumed.phase, SessionPhase::Starting);
    assert_eq!(resumed.lost_at, None);
    assert_eq!(resumed.ended_at, None);
    let log = client.agent_session_log(active, None).unwrap();
    assert_eq!(log.entries.len(), 1);
    assert_eq!(log.entries[0].seq, 1);
    assert!(matches!(log.entries[0].event, AgentSessionEventKind::Start));
}

#[test]
fn cold_restart_marks_active_lost_preserves_ended_and_clears_rings() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("restart");
    let ws = create_workspace(&client, "work");
    let active = client
        .agent_session_start(start_report(identity("pi", "s1"), Some(ws.id)))
        .unwrap();
    client
        .agent_session_event(
            active.id,
            AgentSessionEventKind::Prompt {
                text: "work".into(),
            },
            None,
        )
        .unwrap();
    client
        .agent_session_event(
            active.id,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Question,
                summary: Some("which?".into()),
                request_id: Some("r1".into()),
            },
            None,
        )
        .unwrap();
    let active_before = machine(&client).agent_session(active.id).cloned().unwrap();
    let ended = client
        .agent_session_start(start_report(identity("pi", "s2"), Some(ws.id)))
        .unwrap();
    client
        .agent_session_end(ended.id, SessionOutcome::Failed, Some("bad".into()), None)
        .unwrap();
    let ended_before = machine(&client).agent_session(ended.id).cloned().unwrap();
    assert_eq!(ended_before.phase, SessionPhase::Ended);
    assert!(
        client
            .agent_session_log(active.id, None)
            .unwrap()
            .entries
            .len()
            > 1
    );
    assert!(
        client
            .agent_session_log(ended.id, None)
            .unwrap()
            .entries
            .len()
            > 1
    );

    // Wait for the coalesced persistence to contain both final revisions
    // before SIGKILLing the daemon.
    let active_str = active.id.to_string();
    let ended_str = ended.id.to_string();
    let active_rev = active_before.revision;
    let ended_rev = ended_before.revision;
    poll_machine_file(&daemon.machine_file(), move |text| {
        text.contains(&active_str)
            && text.contains(&ended_str)
            && text.matches(&format!("\"revision\": {active_rev}")).count() >= 1
            && text.matches(&format!("\"revision\": {ended_rev}")).count() >= 1
    });
    drop(client);
    daemon.kill();

    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("restart-2");
    check_recovered(
        &client,
        ws.id,
        active.id,
        active_before.revision,
        ended.id,
        &ended_before,
    );
}

#[test]
fn handoff_exec_applies_same_recovery_and_reattach_works() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("handoff");
    assert_eq!(client.hello().control_version, CONTROL_VERSION);
    let ws = create_workspace(&client, "work");
    let active = client
        .agent_session_start(start_report(identity("pi", "s1"), Some(ws.id)))
        .unwrap();
    client
        .agent_session_event(
            active.id,
            AgentSessionEventKind::Activity {
                phase: tty7_core::core::agent_session::ActivityPhase::Start,
                tool: Some("bash".into()),
                summary: "build".into(),
            },
            None,
        )
        .unwrap();
    let active_before = machine(&client).agent_session(active.id).cloned().unwrap();
    let ended = client
        .agent_session_start(start_report(identity("pi", "s2"), Some(ws.id)))
        .unwrap();
    client
        .agent_session_end(ended.id, SessionOutcome::Succeeded, None, None)
        .unwrap();
    let ended_before = machine(&client).agent_session(ended.id).cloned().unwrap();
    assert!(
        client
            .agent_session_log(active.id, None)
            .unwrap()
            .entries
            .len()
            > 1
    );
    let active_str = active.id.to_string();
    let ended_str = ended.id.to_string();
    let active_rev = active_before.revision;
    let ended_rev = ended_before.revision;
    poll_machine_file(&daemon.machine_file(), move |text| {
        text.contains(&active_str)
            && text.contains(&ended_str)
            && text.matches(&format!("\"revision\": {active_rev}")).count() >= 1
            && text.matches(&format!("\"revision\": {ended_rev}")).count() >= 1
    });
    drop(client);
    let before_instance = daemon.instance();
    daemon.hand_off();
    assert_ne!(
        daemon.instance(),
        before_instance,
        "handoff must exec a new image"
    );
    let client = daemon.connect("handoff-2");
    check_recovered(
        &client,
        ws.id,
        active.id,
        active_before.revision,
        ended.id,
        &ended_before,
    );
}

#[test]
fn short_ttl_config_sweeps_expired_ended_on_read_but_keeps_lost_active() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        r#"{"virtual_agent_session_ttl_secs":60}"#,
    )
    .unwrap();
    let now = tty7_core::daemon::agent_sessions::system_now_ms();
    let old = now.saturating_sub(61_000);
    let store = MachineStore::open(dir.path().join(MACHINE_FILE));
    let ws = store
        .workspace_create(None, Some("seeded".into()), None)
        .unwrap();
    let base = AgentSessionSummary {
        id: AgentSessionId::new(),
        workspace: ws.id,
        parent: None,
        agent: "pi".into(),
        title: "seeded".into(),
        cwd: None,
        project_root: None,
        group: None,
        phase: SessionPhase::Ended,
        status: AgentStatus::Done,
        outcome: Some(SessionOutcome::Succeeded),
        current: None,
        waiting: None,
        created_at: old,
        started_at: Some(old),
        last_activity_at: old,
        ended_at: Some(old),
        lost_at: None,
        external_id: Some("expired-ended".into()),
        external_sub_id: None,
        instance: None,
        resumable: false,
        capabilities: SessionCapabilities::default(),
        reported_by: ReportedBy::Explicit,
        revision: 1,
    };
    let ended_id = base.id;
    store.agent_session_upsert(ws.id, base, None).unwrap();
    let active = AgentSessionSummary {
        id: AgentSessionId::new(),
        workspace: ws.id,
        parent: None,
        agent: "pi".into(),
        title: "seeded active".into(),
        cwd: None,
        project_root: None,
        group: None,
        phase: SessionPhase::Running,
        status: AgentStatus::Working,
        outcome: None,
        current: Some("work".into()),
        waiting: None,
        created_at: old,
        started_at: Some(old),
        last_activity_at: old,
        ended_at: None,
        lost_at: None,
        external_id: Some("old-active".into()),
        external_sub_id: None,
        instance: None,
        resumable: false,
        capabilities: SessionCapabilities::default(),
        reported_by: ReportedBy::Explicit,
        revision: 5,
    };
    let active_id = active.id;
    store.agent_session_upsert(ws.id, active, None).unwrap();
    store.flush();
    drop(store);

    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("ttl");
    let tree = machine(&client);
    assert!(
        tree.agent_session(ended_id).is_none(),
        "ttl config must be live at startup, not just the default 3600s"
    );
    let kept = tree
        .agent_session(active_id)
        .cloned()
        .expect("active row kept");
    assert_eq!(kept.phase, SessionPhase::Lost);
    assert_eq!(kept.status, AgentStatus::Idle);
    assert_eq!(kept.revision, 6);
    assert_eq!(kept.current, None);
    assert!(kept.lost_at.is_some());
    assert_eq!(
        client.agent_session_log(ended_id, None).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn remote_forwarder_forwards_log_one_hop_without_cache_and_respects_feature() {
    let id = AgentSessionId::new();
    let hello_ok = |features: Vec<String>| ControlHelloOk {
        control_version: CONTROL_VERSION,
        protocol_version: PROTOCOL_VERSION,
        build: "fake-peer".into(),
        separator: '/',
        home: "/home/fake".into(),
        features,
        instance: "fake-instance".into(),
    };

    // New remote peer advertises the feature: the host/server boundary
    // advertises it and forwards each log request once, with no cache.
    let (peer_client, peer_server) = UnixStream::pair().unwrap();
    let (seen_tx, seen_rx) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let mut r = peer_server.try_clone().unwrap();
        let mut w = peer_server;
        match ControlClientMsg::read(&mut r).unwrap() {
            ControlClientMsg::Hello(hello) => assert!(
                hello.features.iter().any(|f| f == feature::AGENT_SESSIONS),
                "host_rpc hello declares the feature: {:?}",
                hello.features
            ),
            other => panic!("expected Hello, got {other:?}"),
        }
        ControlServerMsg::HelloOk(hello_ok(vec![
            feature::CONTROL.into(),
            feature::HOST_RPC.into(),
            feature::AGENT_SESSIONS.into(),
        ]))
        .encode(&mut w)
        .unwrap();
        let mut n = 0u64;
        loop {
            match ControlClientMsg::read(&mut r) {
                Ok(ControlClientMsg::Request { req_id, req }) => {
                    let reply = match &req {
                        ControlRequest::AgentSessionLog { id: seen, limit } => {
                            assert_eq!(*seen, id);
                            n += 1;
                            ControlReply::Ok(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                                id,
                                revision: n,
                                entries: vec![AgentSessionLogEntry {
                                    seq: n,
                                    at_ms: n * 10,
                                    event: AgentSessionEventKind::Start,
                                }],
                                truncated: *limit == Some(1),
                            }))
                        }
                        ControlRequest::Ping => ControlReply::Ok(ReplyOk::Pong),
                        other => panic!("fake peer got unexpected {other:?}"),
                    };
                    let _ = seen_tx.send(req);
                    ControlServerMsg::Response { req_id, reply }
                        .encode(&mut w)
                        .unwrap();
                }
                _ => return,
            }
        }
    });
    let remote = RemoteHost::over_unix(
        peer_client,
        "peer-new",
        &ControlHello::host_rpc("host", "server"),
    )
    .unwrap();
    assert!(remote.supports_agent_sessions());
    let (server_end, client_end) = UnixStream::pair().unwrap();
    let serving = std::thread::spawn(move || {
        serve_with(server_end, remote.into_shared(), Services::none()).unwrap();
    });
    let client =
        ControlClient::over_stream(client_end, &ControlHello::host_rpc("client", "test")).unwrap();
    assert!(client.hello().has_feature(feature::AGENT_SESSIONS));
    let first = client.agent_session_log(id, None).unwrap();
    assert_eq!(first.entries[0].seq, 1);
    let second = client.agent_session_log(id, Some(1)).unwrap();
    assert_eq!(second.entries[0].seq, 2);
    assert!(second.truncated);
    client.close();
    serving.join().unwrap();
    assert!(matches!(
        seen_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ControlRequest::AgentSessionLog { limit: None, id: seen } if seen == id
    ));
    assert!(matches!(
        seen_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ControlRequest::AgentSessionLog { limit: Some(1), id: seen } if seen == id
    ));
    // Dropping the RemoteHost closes the peer socket, ending the peer loop.
    peer.join().unwrap();

    // Old remote peer lacks the feature: server does not advertise it and
    // refuses even a forced new request without forwarding it to the peer.
    let (peer_client, peer_server) = UnixStream::pair().unwrap();
    let (seen_tx, seen_rx) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let mut r = peer_server.try_clone().unwrap();
        let mut w = peer_server;
        match ControlClientMsg::read(&mut r).unwrap() {
            ControlClientMsg::Hello(_) => {}
            other => panic!("expected Hello, got {other:?}"),
        }
        ControlServerMsg::HelloOk(hello_ok(vec![
            feature::CONTROL.into(),
            feature::HOST_RPC.into(),
        ]))
        .encode(&mut w)
        .unwrap();
        loop {
            match ControlClientMsg::read(&mut r) {
                Ok(ControlClientMsg::Request { req_id, req }) => {
                    let reply = match &req {
                        ControlRequest::Ping => ControlReply::Ok(ReplyOk::Pong),
                        other => panic!("old peer was forwarded {other:?}"),
                    };
                    let _ = seen_tx.send(req);
                    ControlServerMsg::Response { req_id, reply }
                        .encode(&mut w)
                        .unwrap();
                }
                _ => return,
            }
        }
    });
    let remote = RemoteHost::over_unix(
        peer_client,
        "peer-old",
        &ControlHello::host_rpc("host", "server"),
    )
    .unwrap();
    assert!(!remote.supports_agent_sessions());
    let (server_end, client_end) = UnixStream::pair().unwrap();
    let serving = std::thread::spawn(move || {
        serve_with(server_end, remote.into_shared(), Services::none()).unwrap();
    });
    let mut raw = RawClient::connect_stream(client_end, vec![feature::AGENT_SESSIONS.into()]);
    assert!(!raw.hello.has_feature(feature::AGENT_SESSIONS));
    let err = match raw.call(ControlRequest::AgentSessionLog { id, limit: None }) {
        ControlReply::Err(e) => e,
        other => panic!("forced log request should fail, got {other:?}"),
    };
    assert_ne!(err.kind, WireErrorKind::LimitExceeded);
    match raw.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("forced-request connection died: {other:?}"),
    }
    drop(raw);
    serving.join().unwrap();
    assert!(seen_rx.recv_timeout(Duration::from_millis(250)).is_err());
    peer.join().unwrap();
}
