//! End-to-end Phase 1c virtual agent sessions: control reports, logs, TTL,
//! recovery, feature gating, and one-hop remote forwarding.
#![cfg(unix)]

use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use tty7_core::client::{ControlClient, PaneClient};
use tty7_core::core::agent_input::{
    AGENT_SESSION_INPUT_PROTOCOL_VERSION, AgentSessionInputState, ack_path, load_queue, queue_path,
    record_ack,
};
use tty7_core::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionIdentity, AgentSessionLogEntry,
    AgentSessionSummary, MAX_AGENT_SESSION_LOG_BYTES, ParentRef, ReportedBy, SessionCapabilities,
    SessionOutcome, SessionPhase, WaitingKind, agent_session_log_bytes,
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

fn seeded_summary(
    workspace: WorkspaceId,
    phase: SessionPhase,
    status: AgentStatus,
    at: u64,
) -> AgentSessionSummary {
    let id = AgentSessionId::new();
    AgentSessionSummary {
        id,
        workspace,
        parent: None,
        agent: "pi".into(),
        title: format!("seeded {}", id),
        cwd: None,
        project_root: None,
        group: None,
        phase,
        status,
        outcome: matches!(phase, SessionPhase::Ended).then_some(SessionOutcome::Succeeded),
        current: None,
        waiting: None,
        created_at: at,
        started_at: Some(at),
        last_activity_at: at,
        ended_at: matches!(phase, SessionPhase::Ended).then_some(at),
        lost_at: matches!(phase, SessionPhase::Lost).then_some(at),
        external_id: Some(format!("seed-{id}")),
        external_sub_id: None,
        instance: None,
        resumable: false,
        capabilities: SessionCapabilities::default(),
        reported_by: ReportedBy::Explicit,
        revision: 1,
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
                call: None,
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
    let raw_decision = match old.call(ControlRequest::AgentSessionDecision {
        id: AgentSessionId::new(),
        request_id: "req-old".into(),
        decision: tty7_core::core::agent_session::AgentSessionDecision::Allow,
    }) {
        ControlReply::Err(e) => e,
        other => panic!("expected decision refusal, got {other:?}"),
    };
    assert_eq!(raw_decision.kind, WireErrorKind::InvalidInput);
    assert_ne!(raw_decision.kind, WireErrorKind::LimitExceeded);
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
    // A MachineGet snapshot on the old connection still includes the new
    // summary field; an old decoder ignores the unknown Workspace field and
    // the connection stays up.
    let snapshot = match old.call(ControlRequest::MachineGet) {
        ControlReply::Ok(ReplyOk::MachineTree(tree)) => *tree,
        other => panic!("old connection MachineGet failed: {other:?}"),
    };
    assert_eq!(
        snapshot
            .workspaces
            .iter()
            .flat_map(|ws| ws.agent_sessions.iter())
            .filter(|session| session.id == started.id)
            .count(),
        1,
        "snapshot carries the virtual summary"
    );
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old link dropped after MachineGet: {other:?}"),
    }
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
                call: None,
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
fn daemon_cap_rejects_a_new_session_at_256_over_the_wire_and_frees_on_dismiss() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let setup = daemon.connect("cap-256");
    let mut workspaces = Vec::new();
    for n in 0..5 {
        workspaces.push(create_workspace(&setup, &format!("cap-{n}")).id);
    }
    drop(setup);

    let mut raw =
        RawClient::connect_path(&daemon.control_sock, vec![feature::AGENT_SESSIONS.into()]);
    assert!(raw.hello.has_feature(feature::AGENT_SESSIONS));
    let mut first_id = None;
    for (w, ws) in workspaces[..4].iter().enumerate() {
        for n in 0..64u32 {
            let reply = raw.call(ControlRequest::AgentSessionReport {
                report: start_report(identity("pi", &format!("w{w}-s{n}")), Some(*ws)),
            });
            match reply {
                ControlReply::Ok(ReplyOk::AgentSessionReport(ack)) => {
                    assert!(ack.created, "session w{w}-s{n} should be new");
                    if w == 0 && n == 0 {
                        first_id = Some(ack.id);
                    }
                }
                other => panic!("session w{w}-s{n} was not created: {other:?}"),
            }
        }
    }
    let first_id = first_id.expect("first seeded session id");

    let err = match raw.call(ControlRequest::AgentSessionReport {
        report: start_report(identity("pi", "over-daemon-cap"), Some(workspaces[4])),
    }) {
        ControlReply::Err(e) => e,
        other => panic!("expected daemon LimitExceeded, got {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::LimitExceeded);
    assert!(err.msg.contains("daemon"), "{}", err.msg);
    assert!(err.msg.contains("256"), "{}", err.msg);

    // Existing-session reports remain allowed at the daemon cap.
    match raw.call(ControlRequest::AgentSessionReport {
        report: AgentSessionReport::Event {
            id: first_id,
            event: AgentSessionEventKind::Prompt {
                text: "still allowed at cap".into(),
            },
            reported_by: None,
        },
    }) {
        ControlReply::Ok(ReplyOk::AgentSessionReport(ack)) => assert!(ack.applied),
        other => panic!("existing event at daemon cap failed: {other:?}"),
    }
    let count = match raw.call(ControlRequest::MachineGet) {
        ControlReply::Ok(ReplyOk::MachineTree(tree)) => tree.agent_session_count(),
        other => panic!("MachineGet at cap failed: {other:?}"),
    };
    assert_eq!(count, 256, "no active session was evicted at the cap");

    // Ending and dismissing one frees exactly one slot for the fifth workspace.
    match raw.call(ControlRequest::AgentSessionReport {
        report: AgentSessionReport::End {
            id: first_id,
            outcome: SessionOutcome::Succeeded,
            message: None,
            reported_by: None,
        },
    }) {
        ControlReply::Ok(ReplyOk::AgentSessionReport(ack)) => assert!(ack.applied),
        other => panic!("ending a capped session failed: {other:?}"),
    }
    match raw.call(ControlRequest::AgentSessionDismiss { id: first_id }) {
        ControlReply::Ok(ReplyOk::Unit) => {}
        other => panic!("dismissing ended capped session failed: {other:?}"),
    }
    match raw.call(ControlRequest::AgentSessionReport {
        report: start_report(identity("pi", "replacement"), Some(workspaces[4])),
    }) {
        ControlReply::Ok(ReplyOk::AgentSessionReport(ack)) => assert!(ack.created),
        other => panic!("replacement after dismiss failed: {other:?}"),
    }
}

fn connect_client(path: &Path, token: String) -> ControlClient {
    ControlClient::connect_at(path, &ControlHello::host_rpc(token, "test"))
        .expect("control handshake")
}

#[test]
fn concurrent_reports_merge_instances_and_end_dismiss_race_keep_the_tree_consistent() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let setup = daemon.connect("concurrent");
    let ws = create_workspace(&setup, "concurrent");
    let sock = daemon.control_sock.clone();

    // Eight connections race the same identity: one row, one creator.
    let barrier = Arc::new(Barrier::new(8));
    let mut threads = Vec::new();
    for n in 0..8 {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("same-{n}"));
            barrier.wait();
            client.agent_session_start(start_report(identity("pi", "same-identity"), Some(ws.id)))
        }));
    }
    let acks: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("start thread").expect("start report"))
        .collect();
    assert_eq!(
        acks.iter().filter(|ack| ack.created).count(),
        1,
        "one concurrent start creates the row: {acks:?}"
    );
    let shared = acks[0].id;
    assert!(acks.iter().all(|ack| ack.id == shared));
    assert_eq!(
        workspace_tree(&setup, ws.id).agent_sessions.len(),
        1,
        "same identity is one retained row"
    );

    // Distinct instances never merge, even when started concurrently.
    let barrier = Arc::new(Barrier::new(2));
    let mut threads = Vec::new();
    for instance in ["a", "b"] {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("inst-{instance}"));
            let identity = AgentSessionIdentity {
                instance: Some(instance.into()),
                ..identity("pi", "same-external")
            };
            barrier.wait();
            client.agent_session_start(start_report(identity, Some(ws.id)))
        }));
    }
    let instances: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("instance thread").expect("start report"))
        .collect();
    assert!(instances.iter().all(|ack| ack.created));
    assert_ne!(instances[0].id, instances[1].id);
    assert_eq!(
        workspace_tree(&setup, ws.id).agent_sessions.len(),
        3,
        "different instances stay separate"
    );

    // Concurrent events on one row serialize without losing any update.
    let barrier = Arc::new(Barrier::new(8));
    let mut threads = Vec::new();
    for n in 0..8 {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("event-{n}"));
            barrier.wait();
            client.agent_session_event(
                shared,
                AgentSessionEventKind::Prompt {
                    text: format!("prompt {n}"),
                },
                None,
            )
        }));
    }
    let acks: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("event thread").expect("event report"))
        .collect();
    assert!(acks.iter().all(|ack| ack.applied));
    let summary = machine(&setup).agent_session(shared).cloned().unwrap();
    assert_eq!(summary.revision, 9, "start plus eight prompts");
    let log = setup.agent_session_log(shared, None).unwrap();
    assert_eq!(log.entries.len(), 9);
    assert_eq!(log.entries[0].seq, 1);
    assert_eq!(log.entries[8].seq, 9);

    // End, dismiss, and late events may race in any order; every outcome is a
    // valid defined result and the row never ends up active or duplicated.
    #[derive(Clone, Copy)]
    enum Op {
        Event(u32),
        End,
        Dismiss,
    }
    let ops = [
        Op::Event(0),
        Op::Event(1),
        Op::Event(2),
        Op::Event(3),
        Op::End,
        Op::End,
        Op::Dismiss,
        Op::Dismiss,
    ];
    let barrier = Arc::new(Barrier::new(ops.len()));
    let mut threads = Vec::new();
    for (index, op) in ops.into_iter().enumerate() {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("race-{index}"));
            barrier.wait();
            let result: io::Result<Option<AgentSessionReportAck>> = match op {
                Op::Event(n) => client
                    .agent_session_event(
                        shared,
                        AgentSessionEventKind::Prompt {
                            text: format!("late {n}"),
                        },
                        None,
                    )
                    .map(Some),
                Op::End => client
                    .agent_session_end(shared, SessionOutcome::Succeeded, None, None)
                    .map(Some),
                Op::Dismiss => client.agent_session_dismiss(shared).map(|()| None),
            };
            (op, result)
        }));
    }
    for thread in threads {
        let (op, result) = thread.join().expect("race thread");
        match (op, result) {
            (Op::Event(_), Ok(Some(ack))) => {
                assert!(ack.revision >= 9);
            }
            (Op::End, Ok(Some(ack))) => {
                assert!(ack.revision >= 10);
            }
            (Op::Dismiss, Ok(None)) => {}
            (Op::Dismiss, Err(e)) if e.kind() == io::ErrorKind::InvalidInput => {
                assert_eq!(
                    e.to_string(),
                    "agent session is active; only ended or lost sessions can be dismissed"
                );
            }
            (_, Err(e)) if e.kind() == io::ErrorKind::NotFound => {
                assert_eq!(e.to_string(), "no such agent session");
            }
            (op, result) => panic!(
                "unexpected race outcome for {}: {result:?}",
                match op {
                    Op::Event(_) => "event",
                    Op::End => "end",
                    Op::Dismiss => "dismiss",
                }
            ),
        }
    }
    match machine(&setup).agent_session(shared).cloned() {
        None => {}
        Some(summary) => {
            assert_eq!(summary.phase, SessionPhase::Ended, "{summary:?}");
            assert_eq!(summary.status, AgentStatus::Done, "{summary:?}");
            assert_eq!(summary.outcome, Some(SessionOutcome::Succeeded));
            setup.agent_session_dismiss(shared).unwrap();
        }
    }
    assert!(machine(&setup).agent_session(shared).is_none());
    assert!(machine(&setup).agent_session(instances[0].id).is_some());
    assert!(machine(&setup).agent_session(instances[1].id).is_some());
}

#[test]
fn concurrent_ttl_dismiss_report_and_workspace_delete_races_stay_consistent() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("config.json"),
        r#"{"virtual_agent_session_ttl_secs":60}"#,
    )
    .unwrap();
    let now = tty7_core::daemon::agent_sessions::system_now_ms();
    let old = now.saturating_sub(61_000);
    let expired_ws;
    let delete_ws;
    let expired_ended;
    let expired_lost;
    let recovered_lost;
    let delete_seed;
    {
        let store = Arc::new(MachineStore::open(dir.path().join(MACHINE_FILE)));
        expired_ws = store
            .workspace_create(None, Some("expired".into()), None)
            .unwrap()
            .id;
        delete_ws = store
            .workspace_create(None, Some("deleted".into()), None)
            .unwrap()
            .id;
        expired_ended = seeded_summary(expired_ws, SessionPhase::Ended, AgentStatus::Done, old);
        expired_lost = seeded_summary(expired_ws, SessionPhase::Lost, AgentStatus::Idle, old);
        recovered_lost =
            seeded_summary(expired_ws, SessionPhase::Running, AgentStatus::Working, old);
        delete_seed = seeded_summary(delete_ws, SessionPhase::Running, AgentStatus::Working, old);
        for summary in [
            expired_ended.clone(),
            expired_lost.clone(),
            recovered_lost.clone(),
        ] {
            store
                .agent_session_upsert(expired_ws, summary, None)
                .unwrap();
        }
        store
            .agent_session_upsert(delete_ws, delete_seed.clone(), None)
            .unwrap();
        store.flush();
    }
    let daemon = Daemon::start(dir.path());
    let sock = daemon.control_sock.clone();
    let barrier = Arc::new(Barrier::new(6));
    let mut threads = Vec::new();
    for op in 0..6 {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("ttl-race-{op}"));
            barrier.wait();
            match op {
                0 => client
                    .agent_session_dismiss(expired_ended.id)
                    .map(|()| None),
                1 => client
                    .agent_session_log(expired_lost.id, None)
                    .map(|_| None),
                2 => client
                    .agent_session_event(
                        expired_ended.id,
                        AgentSessionEventKind::Prompt {
                            text: "too late".into(),
                        },
                        None,
                    )
                    .map(Some),
                3 => client
                    .agent_session_start(start_report(
                        identity("pi", "after-ttl-sweep"),
                        Some(expired_ws),
                    ))
                    .map(Some),
                4 => client
                    .agent_session_dismiss(recovered_lost.id)
                    .map(|()| None),
                _ => client
                    .agent_session_event(recovered_lost.id, AgentSessionEventKind::TurnDone, None)
                    .map(Some),
            }
        }));
    }
    let mut after_ttl = None;
    for thread in threads {
        let result = thread.join().expect("ttl race thread");
        match result {
            Ok(Some(ack)) if ack.created => after_ttl = Some(ack.id),
            Ok(_) => {}
            Err(e) => {
                assert!(
                    matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::InvalidInput
                            | io::ErrorKind::Other
                    ),
                    "unexpected ttl race error: {e}"
                );
            }
        }
    }
    let after_ttl = after_ttl.expect("the concurrent new report created a session");
    let setup = daemon.connect("ttl-race-check");
    let tree = machine(&setup);
    assert!(tree.agent_session(expired_ended.id).is_none());
    assert!(tree.agent_session(expired_lost.id).is_none());
    assert!(tree.agent_session(recovered_lost.id).is_none());
    assert!(tree.agent_session(after_ttl).is_some());
    assert_eq!(
        setup
            .agent_session_log(expired_lost.id, None)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    let err = setup.agent_session_dismiss(after_ttl).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        err.to_string(),
        "agent session is active; only ended or lost sessions can be dismissed"
    );

    // Concurrent Start/Event/Dismiss/Log around WorkspaceRemove must not
    // deadlock or leave a summary behind for the deleted workspace.
    let barrier = Arc::new(Barrier::new(7));
    let mut threads = Vec::new();
    for op in 0..7 {
        let sock = sock.clone();
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let client = connect_client(&sock, format!("delete-race-{op}"));
            barrier.wait();
            match op {
                0..=3 => client
                    .agent_session_start(start_report(
                        identity("pi", &format!("delete-race-{op}")),
                        Some(delete_ws),
                    ))
                    .map(Some)
                    .map(|ack| ack.map(|a| Some(a.id))),
                4 => client
                    .agent_session_dismiss(delete_seed.id)
                    .map(|()| Some(None)),
                5 => client
                    .agent_session_log(delete_seed.id, None)
                    .map(|_| Some(None)),
                _ => client
                    .request(ControlRequest::WorkspaceRemove {
                        workspace: delete_ws,
                    })
                    .map(|_| Some(None)),
            }
        }));
    }
    let mut started_in_deleted = Vec::new();
    for thread in threads {
        let result = thread.join().expect("delete race thread");
        match result {
            Ok(Some(Some(id))) => started_in_deleted.push(id),
            Ok(_) => {}
            Err(e) => {
                assert!(
                    matches!(
                        e.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::InvalidInput
                            | io::ErrorKind::Other
                    ),
                    "unexpected workspace-delete race error: {e}"
                );
            }
        }
    }
    let tree = machine(&setup);
    assert!(
        tree.workspaces.iter().all(|w| w.id != delete_ws),
        "workspace delete won: {tree:?}"
    );
    assert!(
        tree.workspaces
            .iter()
            .flat_map(|w| w.agent_sessions.iter())
            .all(|session| session.workspace != delete_ws),
        "no summary outlived its deleted workspace: {tree:?}"
    );
    for id in started_in_deleted {
        assert!(tree.agent_session(id).is_none());
        assert_eq!(
            setup.agent_session_log(id, None).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
    match setup.request(ControlRequest::Ping) {
        Ok(ReplyOk::Pong) => {}
        other => panic!("daemon stopped answering after races: {other:?}"),
    }
}

#[test]
fn wire_clips_text_and_rejects_overlong_identity_and_paths() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("clip");
    let ws = create_workspace(&client, "clip");

    let long_external = identity("pi", &"e".repeat(257));
    let err = client
        .agent_session_start(start_report(long_external, Some(ws.id)))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("external_id exceeds 256 bytes"),
        "{err}"
    );

    let long_instance = AgentSessionIdentity {
        instance: Some("i".repeat(129)),
        ..identity("pi", "inst-long")
    };
    let err = client
        .agent_session_start(start_report(long_instance, Some(ws.id)))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("instance exceeds 128 bytes"),
        "{err}"
    );

    let too_long_path = "p".repeat(4097);
    let err = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: identity("pi", "path-long"),
            title: None,
            cwd: Some(too_long_path.clone()),
            project_root: None,
            group: None,
            workspace: Some(ws.id),
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
        })
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(err.to_string().contains("path exceeds 4096 bytes"), "{err}");

    let started = client
        .agent_session_start(AgentSessionReport::Start {
            id: None,
            identity: identity("pi", "clip"),
            title: Some("é".repeat(200)),
            cwd: Some("/tmp/neutral".into()),
            project_root: None,
            group: None,
            workspace: Some(ws.id),
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
        })
        .unwrap();
    let id = started.id;
    let summary = machine(&client).agent_session(id).cloned().unwrap();
    assert_eq!(summary.title.chars().count(), 120);

    client
        .agent_session_event(
            id,
            AgentSessionEventKind::Prompt {
                text: format!("\x1b[31m{}\x1b[0m", "a".repeat(5000)),
            },
            None,
        )
        .unwrap();
    client
        .agent_session_event(
            id,
            AgentSessionEventKind::Activity {
                phase: tty7_core::core::agent_session::ActivityPhase::Start,
                tool: Some("😀".repeat(150)),
                summary: "x".repeat(1000),
                call: None,
            },
            None,
        )
        .unwrap();
    client
        .agent_session_event(
            id,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Question,
                summary: Some("w".repeat(1000)),
                request_id: Some("r".repeat(300)),
            },
            None,
        )
        .unwrap();
    let waiting = machine(&client).agent_session(id).cloned().unwrap();
    let waiting_summary = waiting.waiting.as_ref().expect("waiting summary");
    assert_eq!(waiting_summary.summary.as_deref().map(str::len), Some(512));
    assert_eq!(
        waiting_summary
            .request_id
            .as_deref()
            .map(|s| s.chars().count()),
        Some(128)
    );

    client
        .agent_session_event(
            id,
            AgentSessionEventKind::Reply {
                text: "😀".repeat(3000),
            },
            None,
        )
        .unwrap();
    client
        .agent_session_event(
            id,
            AgentSessionEventKind::Error {
                message: "e".repeat(1000),
            },
            None,
        )
        .unwrap();
    let current = machine(&client).agent_session(id).cloned().unwrap();
    let current_text = current.current.expect("error current");
    assert!(current_text.starts_with("error:"), "{current_text}");
    assert!(current_text.len() <= 512);

    client
        .agent_session_end(id, SessionOutcome::Failed, Some("m".repeat(1000)), None)
        .unwrap();
    let ended = machine(&client).agent_session(id).cloned().unwrap();
    assert_eq!(ended.phase, SessionPhase::Ended);
    assert_eq!(ended.status, AgentStatus::Done);
    assert_eq!(ended.outcome, Some(SessionOutcome::Failed));

    let log = client.agent_session_log(id, None).unwrap();
    let prompt = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            AgentSessionEventKind::Prompt { text } => Some(text),
            _ => None,
        })
        .expect("prompt entry");
    assert_eq!(prompt.len(), 4096);
    assert!(!prompt.contains('\x1b'));
    let activity = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            AgentSessionEventKind::Activity { tool, summary, .. } => {
                Some((tool.as_deref(), summary))
            }
            _ => None,
        })
        .expect("activity entry");
    assert_eq!(activity.0.map(|tool| tool.chars().count()), Some(100));
    assert_eq!(activity.1.len(), 512);
    let waiting_log = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            AgentSessionEventKind::Waiting {
                summary,
                request_id,
                ..
            } => Some((summary.as_deref(), request_id.as_deref())),
            _ => None,
        })
        .expect("waiting entry");
    assert_eq!(waiting_log.0.map(str::len), Some(512));
    assert_eq!(waiting_log.1.map(|id| id.chars().count()), Some(128));
    let reply = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            AgentSessionEventKind::Reply { text } => Some(text),
            _ => None,
        })
        .expect("reply entry");
    assert!(reply.len() <= 8192);
    assert!(reply.is_char_boundary(reply.len()));
    let errors: Vec<&str> = log
        .entries
        .iter()
        .filter_map(|entry| match &entry.event {
            AgentSessionEventKind::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2);
    assert!(errors.iter().all(|message| message.len() == 512));
    assert!(matches!(
        log.entries.last().map(|entry| &entry.event),
        Some(AgentSessionEventKind::End {
            outcome: SessionOutcome::Failed
        })
    ));
}

#[test]
fn wire_ring_evicts_at_entry_and_byte_limits_without_dropping_the_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let daemon = Daemon::start(dir.path());
    let client = daemon.connect("ring");
    let ws = create_workspace(&client, "ring");

    let count_id = client
        .agent_session_start(start_report(identity("pi", "ring-count"), Some(ws.id)))
        .unwrap()
        .id;
    for n in 0..204u32 {
        let ack = client
            .agent_session_event(
                count_id,
                AgentSessionEventKind::Activity {
                    phase: tty7_core::core::agent_session::ActivityPhase::Start,
                    tool: Some("bash".into()),
                    summary: format!("step {n}"),
                    call: None,
                },
                None,
            )
            .unwrap();
        assert!(ack.applied);
    }
    let all = client.agent_session_log(count_id, None).unwrap();
    assert_eq!(all.entries.len(), 200, "ring count cap");
    assert_eq!(all.entries[0].seq, 6, "oldest five entries were evicted");
    assert_eq!(all.entries.last().unwrap().seq, 205);
    assert!(!all.truncated);
    let tail = client.agent_session_log(count_id, Some(5)).unwrap();
    assert_eq!(tail.entries.len(), 5);
    assert_eq!(tail.entries[0].seq, 201);
    assert_eq!(tail.entries.last().unwrap().seq, 205);
    assert!(tail.truncated);
    let clamped = client.agent_session_log(count_id, Some(999)).unwrap();
    assert_eq!(clamped.entries.len(), 200);
    assert!(!clamped.truncated);
    let err = client.agent_session_log(count_id, Some(0)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(machine(&client).agent_session(count_id).is_some());
    assert!(
        client
            .agent_session_end(count_id, SessionOutcome::Succeeded, None, None)
            .unwrap()
            .applied
    );

    let bytes_id = client
        .agent_session_start(start_report(identity("pi", "ring-bytes"), Some(ws.id)))
        .unwrap()
        .id;
    for n in 0..35u32 {
        let ack = client
            .agent_session_event(
                bytes_id,
                AgentSessionEventKind::Reply {
                    text: format!("{n:04}{}", "x".repeat(8192)),
                },
                None,
            )
            .unwrap();
        assert!(ack.applied);
    }
    let log = client.agent_session_log(bytes_id, None).unwrap();
    assert!(
        log.entries.len() < 35,
        "byte cap should evict before the entry cap is reached: {}",
        log.entries.len()
    );
    assert!(log.entries.first().unwrap().seq > 1);
    assert_eq!(log.entries.last().unwrap().seq, 36);
    assert!(
        agent_session_log_bytes(&log.entries) <= MAX_AGENT_SESSION_LOG_BYTES,
        "ring bytes {} exceed cap",
        agent_session_log_bytes(&log.entries)
    );
    assert!(machine(&client).agent_session(bytes_id).is_some());
    assert!(
        client
            .agent_session_end(bytes_id, SessionOutcome::Succeeded, None, None)
            .unwrap()
            .applied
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
                                task: None,
                                operation: None,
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

#[test]
fn remote_forwarder_preserves_limit_exceeded_and_reports_dead_peer_without_cache() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tty7_core::daemon::control::WireError;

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

    let (peer_client, peer_server) = UnixStream::pair().unwrap();
    let peer_killer = peer_server.try_clone().unwrap();
    let log_requests = Arc::new(AtomicUsize::new(0));
    let peer_log_requests = Arc::clone(&log_requests);
    let peer = std::thread::spawn(move || {
        let mut r = peer_server.try_clone().unwrap();
        let mut w = peer_server;
        match ControlClientMsg::read(&mut r).unwrap() {
            ControlClientMsg::Hello(hello) => {
                assert!(hello.features.iter().any(|f| f == feature::AGENT_SESSIONS))
            }
            other => panic!("expected Hello, got {other:?}"),
        }
        ControlServerMsg::HelloOk(hello_ok(vec![
            feature::CONTROL.into(),
            feature::HOST_RPC.into(),
            feature::AGENT_SESSIONS.into(),
        ]))
        .encode(&mut w)
        .unwrap();
        let mut revision = 0u64;
        loop {
            match ControlClientMsg::read(&mut r) {
                Ok(ControlClientMsg::Request { req_id, req }) => {
                    let reply = match &req {
                        ControlRequest::AgentSessionLog { id: seen, limit } => {
                            peer_log_requests.fetch_add(1, Ordering::SeqCst);
                            assert_eq!(*seen, id);
                            if *limit == Some(1) {
                                ControlReply::Err(WireError::new(
                                    WireErrorKind::LimitExceeded,
                                    "peer ring is full",
                                ))
                            } else {
                                revision += 1;
                                ControlReply::Ok(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                                    task: None,
                                    operation: None,
                                    id,
                                    revision,
                                    entries: vec![AgentSessionLogEntry {
                                        seq: revision,
                                        at_ms: revision * 10,
                                        event: AgentSessionEventKind::Start,
                                    }],
                                    truncated: false,
                                }))
                            }
                        }
                        ControlRequest::Ping => ControlReply::Ok(ReplyOk::Pong),
                        other => panic!("fake peer got unexpected {other:?}"),
                    };
                    if (ControlServerMsg::Response { req_id, reply })
                        .encode(&mut w)
                        .is_err()
                    {
                        return;
                    }
                }
                _ => return,
            }
        }
    });
    let remote = RemoteHost::over_unix(
        peer_client,
        "peer-limit",
        &ControlHello::host_rpc("host", "server"),
    )
    .unwrap();
    let remote_monitor = Arc::clone(&remote);
    assert!(remote.supports_agent_sessions());

    // One forwarding server per downstream connection, sharing the same
    // authenticated peer link (the server keeps no per-request log cache).
    let (server_new, client_new) = UnixStream::pair().unwrap();
    let remote_new = Arc::clone(&remote) as tty7_core::host::SharedHost;
    let serving_new =
        std::thread::spawn(move || serve_with(server_new, remote_new, Services::none()).unwrap());
    let (server_old, client_old) = UnixStream::pair().unwrap();
    let remote_old = Arc::clone(&remote) as tty7_core::host::SharedHost;
    let serving_old =
        std::thread::spawn(move || serve_with(server_old, remote_old, Services::none()).unwrap());

    let mut new = RawClient::connect_stream(client_new, vec![feature::AGENT_SESSIONS.into()]);
    assert!(new.hello.has_feature(feature::AGENT_SESSIONS));
    // A peer's LimitExceeded reaches a negotiated connection as itself.
    let err = match new.call(ControlRequest::AgentSessionLog { id, limit: Some(1) }) {
        ControlReply::Err(e) => e,
        other => panic!("expected forwarded LimitExceeded, got {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::LimitExceeded);
    assert_eq!(err.msg, "peer ring is full");
    match new.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("link died after LimitExceeded: {other:?}"),
    }
    // Every fetch reaches the peer; the second sees a fresh ring reply.
    let first = match new.call(ControlRequest::AgentSessionLog { id, limit: None }) {
        ControlReply::Ok(ReplyOk::AgentSessionLog(log)) => log,
        other => panic!("first log failed: {other:?}"),
    };
    assert_eq!(first.revision, 1);
    let second = match new.call(ControlRequest::AgentSessionLog { id, limit: None }) {
        ControlReply::Ok(ReplyOk::AgentSessionLog(log)) => log,
        other => panic!("second log failed: {other:?}"),
    };
    assert_eq!(second.revision, 2);
    assert_eq!(log_requests.load(Ordering::SeqCst), 3);

    // An old/unfeatured downstream connection is refused locally with an old
    // error kind and never causes a request to the peer.
    let mut old = RawClient::connect_stream(client_old, Vec::new());
    let err = match old.call(ControlRequest::AgentSessionLog { id, limit: None }) {
        ControlReply::Err(e) => e,
        other => panic!("forced old log request should fail, got {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::InvalidInput);
    assert_ne!(err.kind, WireErrorKind::LimitExceeded);
    match old.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("old downstream link died: {other:?}"),
    }
    assert_eq!(log_requests.load(Ordering::SeqCst), 3);

    // Peer disappears: the next fetch fails clearly instead of returning a
    // cached log, and the downstream control link stays usable.
    peer_killer.shutdown(std::net::Shutdown::Both).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while remote_monitor.is_connected() {
        assert!(
            Instant::now() < deadline,
            "the forwarder never noticed the peer link was gone"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let err = match new.call(ControlRequest::AgentSessionLog { id, limit: None }) {
        ControlReply::Err(e) => e,
        other => panic!("dead peer answered from a cache: {other:?}"),
    };
    assert_eq!(err.kind, WireErrorKind::ConnectionReset);
    assert!(
        err.msg.contains("control connection is down"),
        "{}",
        err.msg
    );
    match new.call(ControlRequest::Ping) {
        ControlReply::Ok(ReplyOk::Pong) => {}
        other => panic!("downstream link died with its peer: {other:?}"),
    }
    assert_eq!(log_requests.load(Ordering::SeqCst), 3);

    drop(new);
    drop(old);
    serving_new.join().unwrap();
    serving_old.join().unwrap();
    peer.join().unwrap();
    drop(remote_monitor);
}

#[test]
fn input_channel_is_private_raw_feature_gated_and_cleaned_up() {
    let dir = tempfile::TempDir::new().unwrap();
    {
        let daemon = Daemon::start(dir.path());
        let client = daemon.connect("input-e2e");
        assert!(client.supports_agent_session_input());
        let ws = create_workspace(&client, "input-e2e");
        let start = match client
            .request(ControlRequest::AgentSessionReport {
                report: start_report(identity("pi", "input-e2e"), Some(ws.id)),
            })
            .unwrap()
        {
            ReplyOk::AgentSessionReport(ack) => ack,
            other => panic!("expected session ack, got {other:?}"),
        };
        let id = start.id;
        let qdir = dir.path().join("agent-session-input");
        // Without the host capability report, input is refused and no queue
        // directory exists yet.
        let err = client.agent_session_input(id, "no capability").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("does not report an input channel"));
        assert!(!qdir.exists());

        let cap = client
            .agent_session_input_capability(id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .expect("capability ack");
        assert!(cap.enabled);
        assert_eq!(PathBuf::from(&cap.queue_dir), qdir);
        assert_eq!(cap.limits.max_items, 8);
        assert_eq!(cap.limits.max_item_bytes, 16 * 1024);
        assert_eq!(cap.limits.ttl_ms, 300_000);

        let text = "/model raw\n  multibyte é 秘密";
        let queued = client.agent_session_input(id, text).expect("queue input");
        let qpath = queue_path(&qdir, id);
        assert!(qpath.exists());
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&qdir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&qpath).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let queue = load_queue(&qdir, id).unwrap().unwrap();
        assert_eq!(queue.items[0].text, text);
        assert_eq!(
            client
                .agent_session_input_status(id, queued.message_id.clone())
                .unwrap()
                .state,
            AgentSessionInputState::Queued
        );
        // Summary/machine/log/output never contain the raw text.
        let summary = machine(&client)
            .workspaces
            .iter()
            .flat_map(|ws| ws.agent_sessions.iter())
            .find(|s| s.id == id)
            .cloned()
            .expect("summary in machine");
        assert!(summary.capabilities.input_channel);
        assert!(!format!("{summary:?}").contains(text));
        assert!(
            !std::fs::read_to_string(daemon.machine_file())
                .unwrap()
                .contains(text)
        );
        let log = client.agent_session_log(id, None).unwrap();
        assert!(!format!("{log:?}").contains(text));

        // A connection that did not negotiate the input feature is refused
        // before it can touch the queue.
        let mut legacy = RawClient::connect_path(
            &daemon.control_sock,
            vec![feature::AGENT_SESSIONS.into(), feature::MACHINE_TREE.into()],
        );
        assert!(!legacy.hello.features.is_empty());
        let err = match legacy.call(ControlRequest::AgentSessionInput {
            id,
            text: "must not be queued".into(),
        }) {
            ControlReply::Err(e) => e,
            other => panic!("legacy input must be refused, got {other:?}"),
        };
        assert_eq!(err.kind, WireErrorKind::InvalidInput);
        assert!(err.msg.contains("not negotiated"), "{}", err.msg);
        let after_legacy = load_queue(&qdir, id).unwrap().unwrap();
        assert_eq!(after_legacy.items.len(), 1);
        assert_eq!(after_legacy.items[0].text, text);
        let mut no_sessions = RawClient::connect_path(&daemon.control_sock, vec![]);
        let err = match no_sessions
            .call(ControlRequest::AgentSessionInputCapability { id, version: 1 })
        {
            ControlReply::Err(e) => e,
            other => panic!("unfeatured input must be refused, got {other:?}"),
        };
        assert_eq!(err.kind, WireErrorKind::InvalidInput);

        record_ack(
            &qdir,
            id,
            &queue.channel_id,
            &[queued.message_id.clone()],
            42,
        )
        .unwrap();
        let accepted = client
            .agent_session_input_status(id, queued.message_id.clone())
            .unwrap();
        assert_eq!(accepted.state, AgentSessionInputState::Accepted);
        assert_eq!(accepted.acked_at_ms, Some(42));
        assert!(!qpath.exists());
        assert!(!ack_path(&qdir, id).exists());
        let summary = machine(&client)
            .workspaces
            .iter()
            .flat_map(|ws| ws.agent_sessions.iter())
            .find(|s| s.id == id)
            .cloned()
            .unwrap();
        assert_eq!(summary.phase, SessionPhase::Starting);
        assert_eq!(summary.outcome, None);

        // Queue full is a bounded error, not truncation or a new wire kind
        // for clients that did not see the feature? This client did, and the
        // message stays clear without echoing the text.
        let mut last = queued.clone();
        for _ in 0..8 {
            last = client.agent_session_input(id, "filler").unwrap();
        }
        let full = client.agent_session_input(id, "9th secret").unwrap_err();
        assert!(full.to_string().contains("full"), "{full}");

        // End removes queued files and receipts.
        client
            .agent_session_report(AgentSessionReport::End {
                id,
                outcome: SessionOutcome::Succeeded,
                message: None,
                reported_by: None,
            })
            .unwrap();
        assert!(!qpath.exists());
        assert_eq!(
            client
                .agent_session_input_status(id, last.message_id.clone())
                .unwrap()
                .state,
            AgentSessionInputState::Unknown
        );

        // Leave a queued file for the restart cleanup check.
        let start2 = match client
            .request(ControlRequest::AgentSessionReport {
                report: start_report(identity("pi", "input-restart"), Some(ws.id)),
            })
            .unwrap()
        {
            ReplyOk::AgentSessionReport(ack) => ack,
            other => panic!("expected session ack, got {other:?}"),
        };
        client.agent_session_input_capability(start2.id, 1).unwrap();
        client
            .agent_session_input(start2.id, "restart secret")
            .unwrap();
        assert!(queue_path(&qdir, start2.id).exists());
    }
    // Daemon restart clears stale queue files and marks prior sessions lost.
    let daemon = Daemon::start(dir.path());
    let qdir = dir.path().join("agent-session-input");
    if qdir.exists() {
        let leftovers: Vec<_> = std::fs::read_dir(&qdir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "stale input files remain: {leftovers:?}"
        );
    }
    let client = daemon.connect("after-restart");
    let machine = machine(&client);
    assert!(
        machine
            .workspaces
            .iter()
            .flat_map(|ws| ws.agent_sessions.iter())
            .all(|s| s.phase != SessionPhase::Running && s.phase != SessionPhase::Starting)
    );
}
