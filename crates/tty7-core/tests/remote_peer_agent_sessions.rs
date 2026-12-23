//! Remote/peer boundary for virtual agent sessions: summaries travel through
//! the normal WorkspaceTree/MachineGet and LayoutDelta paths, logs are
//! forwarded one hop only when the peer advertises the feature, and an old
//! peer receives none of the new requests.
#![cfg(unix)]

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tty7_core::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionLogEntry, AgentSessionSummary,
};
use tty7_core::core::machine::{LayoutDelta, Machine, Workspace};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{
    AgentSessionLogReply, AgentSessionReport, CONTROL_VERSION, ControlClientMsg, ControlEvent,
    ControlHello, ControlHelloOk, ControlReply, ControlRequest, ControlServerMsg, ReplyOk,
    WireError, WireErrorKind, feature,
};
use tty7_core::daemon::protocol::PROTOCOL_VERSION;
use tty7_core::host::Host as _;
use tty7_core::host::remote::RemoteHost;

fn hello_ok(features: Vec<String>) -> ControlHelloOk {
    ControlHelloOk {
        control_version: CONTROL_VERSION,
        protocol_version: PROTOCOL_VERSION,
        build: "fake-peer".into(),
        separator: '/',
        home: "/home/fake".into(),
        features,
        instance: "fake-instance".into(),
    }
}

fn summary_json(workspace: WorkspaceId, revision: u64, title: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "0f8fad5b-d9cb-469f-a165-70867728950e",
        "workspace": workspace,
        "agent": "pi",
        "title": title,
        "phase": "running",
        "status": "working",
        "created_at": 10,
        "last_activity_at": 20,
        "revision": revision
    })
}

#[test]
fn peer_boundary_syncs_summaries_and_gates_one_hop_logs_by_feature() {
    let workspace = WorkspaceId::new();
    let initial: AgentSessionSummary =
        serde_json::from_value(summary_json(workspace, 1, "parser fix")).unwrap();
    let changed: AgentSessionSummary =
        serde_json::from_value(summary_json(workspace, 2, "parser fix updated")).unwrap();
    let removed = AgentSessionId::new();

    let observed = Arc::new(Mutex::new(
        Vec::<(tty7_core::host::HostId, ControlEvent)>::new(),
    ));
    let sink = Arc::clone(&observed);
    tty7_core::daemon::control::set_event_observer(Arc::new(move |host, event| {
        sink.lock().unwrap().push((host, event));
    }));

    // New peer: advertises the feature, returns a summary in WorkspaceTree and
    // MachineGet, pushes summary deltas and activity, and answers log requests
    // from its own ring (a fresh reply per request, proving no forwarder cache).
    let (peer_client, peer_server) = UnixStream::pair().unwrap();
    let peer_initial = initial.clone();
    let peer_changed = changed.clone();
    let new_peer = thread::spawn(move || {
        let mut r = peer_server.try_clone().unwrap();
        let mut w = peer_server;
        let hello = match ControlClientMsg::read(&mut r).unwrap() {
            ControlClientMsg::Hello(hello) => hello,
            other => panic!("expected Hello, got {other:?}"),
        };
        assert!(
            hello.features.iter().any(|f| f == feature::AGENT_SESSIONS),
            "host boundary declares the feature: {:?}",
            hello.features
        );
        ControlServerMsg::HelloOk(hello_ok(vec![
            feature::CONTROL.into(),
            feature::HOST_RPC.into(),
            feature::MACHINE_TREE.into(),
            feature::AGENT_SESSIONS.into(),
        ]))
        .encode(&mut w)
        .unwrap();
        let mut pushed_events = false;
        let mut log_revision = 0u64;
        loop {
            match ControlClientMsg::read(&mut r) {
                Ok(ControlClientMsg::Request { req_id, req }) => {
                    let reply = match &req {
                        ControlRequest::WorkspaceTree { workspace: asked } => {
                            assert_eq!(*asked, workspace);
                            ControlReply::Ok(ReplyOk::WorkspaceTree(Box::new(Workspace {
                                id: workspace,
                                agent_sessions: vec![peer_initial.clone()],
                                ..Workspace::default()
                            })))
                        }
                        ControlRequest::MachineGet => {
                            ControlReply::Ok(ReplyOk::MachineTree(Box::new(Machine {
                                workspaces: vec![Workspace {
                                    id: workspace,
                                    agent_sessions: vec![peer_initial.clone()],
                                    ..Workspace::default()
                                }],
                                panes: Vec::new(),
                            })))
                        }
                        ControlRequest::AgentSessionLog { id, limit } => {
                            if *limit == Some(0) {
                                ControlReply::Err(WireError::new(
                                    WireErrorKind::LimitExceeded,
                                    "peer ring is full",
                                ))
                            } else {
                                log_revision += 1;
                                ControlReply::Ok(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                                    task: None,
                                    operation: None,
                                    id: *id,
                                    revision: log_revision,
                                    entries: vec![AgentSessionLogEntry {
                                        seq: log_revision,
                                        at_ms: 10,
                                        event: AgentSessionEventKind::Start,
                                    }],
                                    truncated: false,
                                }))
                            }
                        }
                        ControlRequest::Ping => ControlReply::Ok(ReplyOk::Pong),
                        other => panic!("fake peer received unexpected request {other:?}"),
                    };
                    ControlServerMsg::Response { req_id, reply }
                        .encode(&mut w)
                        .unwrap();
                    if !pushed_events && matches!(req, ControlRequest::WorkspaceTree { .. }) {
                        pushed_events = true;
                        for event in [
                            ControlEvent::Layout {
                                workspace: workspace.to_string(),
                                delta: LayoutDelta::AgentSessionChanged {
                                    session: peer_changed.clone(),
                                },
                            },
                            ControlEvent::Layout {
                                workspace: workspace.to_string(),
                                delta: LayoutDelta::AgentSessionRemoved { id: removed },
                            },
                            ControlEvent::AgentSessionActivity {
                                id: peer_changed.id,
                                revision: 2,
                            },
                        ] {
                            ControlServerMsg::Event(event).encode(&mut w).unwrap();
                        }
                    }
                }
                Ok(_) => return,
                Err(_) => return,
            }
        }
    });

    let new_remote = RemoteHost::over_unix(
        peer_client,
        "remote:new-peer",
        &ControlHello::host_rpc("host", "server"),
    )
    .unwrap();
    assert!(new_remote.supports_agent_sessions());
    let host_id = new_remote.id();

    // Summary in WorkspaceTree and MachineGet snapshots.
    let tree = match new_remote
        .client()
        .call(ControlRequest::WorkspaceTree { workspace })
        .unwrap()
    {
        ReplyOk::WorkspaceTree(tree) => *tree,
        other => panic!("expected WorkspaceTree, got {other:?}"),
    };
    assert_eq!(tree.agent_sessions, vec![initial.clone()]);
    let machine = match new_remote
        .client()
        .call(ControlRequest::MachineGet)
        .unwrap()
    {
        ReplyOk::MachineTree(machine) => *machine,
        other => panic!("expected MachineTree, got {other:?}"),
    };
    assert_eq!(machine.workspaces[0].agent_sessions, vec![initial.clone()]);

    // Summary deltas and the revision-only activity event reach the remote
    // host boundary intact.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let events = observed.lock().unwrap().clone();
        let changed_seen = events.iter().any(|(host, event)| {
            *host == host_id
                && matches!(
                    event,
                    ControlEvent::Layout { workspace: key, delta: LayoutDelta::AgentSessionChanged { session } }
                        if key == &workspace.to_string() && session == &changed
                )
        });
        let removed_seen = events.iter().any(|(host, event)| {
            *host == host_id
                && matches!(
                    event,
                    ControlEvent::Layout { workspace: key, delta: LayoutDelta::AgentSessionRemoved { id } }
                        if key == &workspace.to_string() && *id == removed
                )
        });
        let activity_seen = events.iter().any(|(host, event)| {
            *host == host_id
                && matches!(
                    event,
                    ControlEvent::AgentSessionActivity { id, revision }
                        if *id == changed.id && *revision == 2
                )
        });
        if changed_seen && removed_seen && activity_seen {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "remote host did not deliver summary events: {events:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Each log fetch is a fresh one-hop request; the forwarder returns the peer
    // reply without retaining it.
    let first = new_remote.agent_session_log(changed.id, None).unwrap();
    assert_eq!(first.revision, 1);
    let second = new_remote.agent_session_log(changed.id, None).unwrap();
    assert_eq!(second.revision, 2);
    assert_eq!(second.entries[0].seq, 2);

    // A forwarded LimitExceeded keeps its wire kind across the io::Error
    // boundary instead of collapsing to Other.
    let err = new_remote
        .agent_session_log(changed.id, Some(0))
        .unwrap_err();
    let wire = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<WireError>())
        .expect("the forwarded wire error stays attached to io::Error");
    assert_eq!(wire.kind, WireErrorKind::LimitExceeded);
    assert_eq!(wire.msg, "peer ring is full");

    drop(new_remote);
    new_peer.join().unwrap();

    // Old peer: no feature in its hello, so the host refuses the new calls
    // locally and the peer never sees an AgentSession* request.
    let (peer_client, peer_server) = UnixStream::pair().unwrap();
    let (seen_tx, seen_rx) = mpsc::channel();
    let old_peer = thread::spawn(move || {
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
                        _ => ControlReply::Ok(ReplyOk::Unit),
                    };
                    let _ = seen_tx.send(req);
                    if (ControlServerMsg::Response { req_id, reply })
                        .encode(&mut w)
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(_) => return,
                Err(_) => return,
            }
        }
    });
    let old_remote = RemoteHost::over_unix(
        peer_client,
        "remote:old-peer",
        &ControlHello::host_rpc("host", "server"),
    )
    .unwrap();
    assert!(!old_remote.supports_agent_sessions());
    let report: AgentSessionReport = serde_json::from_value(serde_json::json!({
        "kind": "start",
        "identity": {"agent": "pi"},
        "workspace": workspace
    }))
    .unwrap();
    assert_eq!(
        old_remote.agent_session_report(report).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        old_remote
            .agent_session_log(changed.id, None)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        old_remote
            .agent_session_dismiss(changed.id)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        old_remote.client().call(ControlRequest::Ping).unwrap(),
        ReplyOk::Pong,
        "the old link stays up"
    );
    drop(old_remote);
    old_peer.join().unwrap();
    let requests: Vec<ControlRequest> = seen_rx.try_iter().collect();
    assert!(
        !requests.iter().any(|req| matches!(
            req,
            ControlRequest::AgentSessionReport { .. }
                | ControlRequest::AgentSessionLog { .. }
                | ControlRequest::AgentSessionDismiss { .. }
        )),
        "old peer was sent a new request: {requests:?}"
    );
}
