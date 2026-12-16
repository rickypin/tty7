//! LocalHost's four virtual-session helpers against isolated in-process
//! control servers: one with a registry, one old/files-only server.
#![cfg(unix)]

use std::io;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tty7_core::core::agent_session::{
    AgentSessionDecision, AgentSessionId, AgentSessionIdentity, ReportedBy, SessionCapabilities,
    SessionOutcome,
};
use tty7_core::core::machine::MachineStore;
use tty7_core::daemon::control::AgentSessionReport;
use tty7_core::host::local::LocalHost;
use tty7_core::host::server::{Services, serve_with};

struct TestControlServer {
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TestControlServer {
    fn start(path: &Path, services: Services) -> TestControlServer {
        let listener = UnixListener::bind(path).expect("bind isolated control socket");
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let accept_stop = Arc::clone(&stop);
        let accept_conns = Arc::clone(&connections);
        let accept = thread::spawn(move || {
            while !accept_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let host = LocalHost::new();
                        let services = services.clone();
                        let handle = thread::spawn(move || {
                            let _ = serve_with(stream, host, services);
                        });
                        accept_conns
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(handle);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        TestControlServer {
            stop,
            accept: Some(accept),
            connections,
        }
    }
}

impl Drop for TestControlServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        let handles =
            std::mem::take(&mut *self.connections.lock().unwrap_or_else(|e| e.into_inner()));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

struct EnvRestore {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: &Path) -> EnvRestore {
        let previous = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        EnvRestore { key, previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

fn start_report(workspace: tty7_core::core::session::WorkspaceId) -> AgentSessionReport {
    AgentSessionReport::Start {
        id: None,
        identity: AgentSessionIdentity {
            parent: None,
            agent: "pi".into(),
            external_id: Some("local-host-helper".into()),
            external_sub_id: None,
            instance: None,
        },
        title: Some("local host helper".into()),
        cwd: None,
        project_root: None,
        group: None,
        workspace: Some(workspace),
        resumable: false,
        capabilities: SessionCapabilities::default(),
        reported_by: ReportedBy::Explicit,
    }
}

#[test]
fn local_host_helpers_work_with_isolation_and_degrade_on_an_old_server() {
    let dir = tempfile::TempDir::new().unwrap();
    let _config = EnvRestore::set("TTY7_CONFIG_DIR", dir.path());
    let new_sock: PathBuf = dir.path().join("new-control.sock");
    let _sock = EnvRestore::set("TTY7_CONTROL_SOCK", &new_sock);

    let store = MachineStore::open(dir.path().join("machine.json"));
    let workspace = store
        .workspace_create(None, Some("local-host".into()), None)
        .unwrap();
    let new_server =
        TestControlServer::start(&new_sock, Services::with_machine(Arc::clone(&store)));
    let host = LocalHost::new();

    assert!(host.supports_agent_sessions());
    assert!(host.supports_agent_session_decisions());
    let err = host
        .agent_session_decision(
            AgentSessionId::new(),
            "req-local-1".into(),
            AgentSessionDecision::Allow,
        )
        .expect_err("no pending decision exists");
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
    let ack = host
        .agent_session_report(start_report(workspace.id))
        .expect("LocalHost reports through the isolated control socket");
    assert!(ack.created && ack.applied);
    let log = host
        .agent_session_log(ack.id, None)
        .expect("LocalHost fetches the ring");
    assert_eq!(log.entries.len(), 1);
    assert!(!log.truncated);

    let err = host
        .agent_session_dismiss(ack.id)
        .expect_err("an active session is not dismissed");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(
        err.to_string()
            .contains("agent session is active; only ended or lost sessions can be dismissed"),
        "{err}"
    );

    let ended = host
        .agent_session_report(AgentSessionReport::End {
            id: ack.id,
            outcome: SessionOutcome::Succeeded,
            message: None,
            reported_by: Some(ReportedBy::Explicit),
        })
        .expect("LocalHost ends through the isolated control socket");
    assert!(ended.applied && !ended.created);
    host.agent_session_dismiss(ack.id)
        .expect("ended sessions are dismissible");
    let err = host
        .agent_session_log(ack.id, None)
        .expect_err("dismissed sessions have no log");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);

    // An old/files-only control server does not advertise the feature and the
    // helpers refuse locally without sending any new request.
    drop(new_server);
    let old_sock: PathBuf = dir.path().join("old-control.sock");
    let _old_sock_env = EnvRestore::set("TTY7_CONTROL_SOCK", &old_sock);
    let _old_server = TestControlServer::start(&old_sock, Services::none());
    assert!(!host.supports_agent_sessions());
    assert!(!host.supports_agent_session_decisions());
    for result in [
        host.agent_session_report(start_report(workspace.id))
            .map(|_| ()),
        host.agent_session_log(ack.id, None).map(|_| ()),
        host.agent_session_dismiss(ack.id),
        host.agent_session_decision(ack.id, "req-old-1".into(), AgentSessionDecision::Deny)
            .map(|_| ()),
    ] {
        let err = result.expect_err("an old server has no virtual sessions");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
    }
}
