//! A row is made by a report from a directory whose disk does not answer: what
//! that holds up, and what it does not.

use super::*;
use crate::core::agent_session::{SessionOutcome, WaitingKind};
use crate::core::cli_agent::CLIAgent;
use crate::core::git::head::RepoHead;
use crate::core::machine::PaneSeed;
use crate::host::{self, Host, SharedHost};
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

const PANE: u64 = 42;
/// A worktree of the repository `/slow`, which is not read before the gate
/// opens.
const SLOW: &str = "/trees/slow";
/// A worktree of the repository `/quick`.
const QUICK: &str = "/trees/quick";

/// More than anything that waits for nothing takes.
const AT_ONCE: Duration = Duration::from_secs(20);
/// Enough for what should wait to get through if it does not.
const A_WHILE: Duration = Duration::from_millis(300);

struct SlowRepo {
    local: SharedHost,
    open: Mutex<bool>,
    /// How often a repository was looked for, and `/slow` among them.
    asked: AtomicUsize,
    asked_slow: AtomicUsize,
    git_runs: AtomicUsize,
    changed: Condvar,
}

impl SlowRepo {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            local: host::local::LocalHost::shared(),
            open: Mutex::new(false),
            asked: AtomicUsize::new(0),
            asked_slow: AtomicUsize::new(0),
            git_runs: AtomicUsize::new(0),
            changed: Condvar::new(),
        })
    }

    fn wait_until_asked(&self) {
        let open = self.open.lock().unwrap();
        let (_open, late) = self
            .changed
            .wait_timeout_while(open, AT_ONCE, |_| {
                self.asked_slow.load(Ordering::SeqCst) == 0
            })
            .unwrap();
        assert!(!late.timed_out(), "nobody looked for the repository");
    }

    fn answer(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl Host for SlowRepo {
    fn id(&self) -> host::HostId {
        host::HostId::from_connection_key("ssh-direct:me@box:22")
    }
    fn separator(&self) -> char {
        '/'
    }
    fn is_absolute(&self, p: &Path) -> bool {
        p.to_string_lossy().starts_with('/')
    }
    fn repo_head(&self, cwd: &Path) -> Option<Option<RepoHead>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let home = if cwd == Path::new(SLOW) {
            let open = self.open.lock().unwrap();
            self.asked_slow.fetch_add(1, Ordering::SeqCst);
            self.changed.notify_all();
            drop(self.changed.wait_while(open, |open| !*open).unwrap());
            "/slow"
        } else if cwd == Path::new(QUICK) {
            "/quick"
        } else {
            return Some(None);
        };
        Some(Some(RepoHead {
            root: cwd.into(),
            home: home.into(),
            branch: Some("main".into()),
        }))
    }
    fn git(&self, _cwd: &Path, _args: &[&str]) -> io::Result<host::Output> {
        self.git_runs.fetch_add(1, Ordering::SeqCst);
        Err(io::ErrorKind::Unsupported.into())
    }
    fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<host::Entry>> {
        self.local.read_dir(dir, root)
    }
    fn stat(&self, p: &Path) -> io::Result<host::Meta> {
        self.local.stat(p)
    }
    fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
        self.local.read_file(p, max_bytes)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.local.canonicalize(p)
    }
    fn search(
        &self,
        roots: &[PathBuf],
        query: &str,
        limit: usize,
        max_dirs: usize,
        show_hidden: bool,
    ) -> io::Result<Vec<host::SearchHit>> {
        self.local
            .search(roots, query, limit, max_dirs, show_hidden)
    }
    fn search_content(
        &self,
        roots: &[PathBuf],
        query: &host::ContentQuery,
        limits: &host::ContentLimits,
    ) -> io::Result<host::ContentResults> {
        self.local.search_content(roots, query, limits)
    }
    fn write_file(&self, p: &Path, bytes: &[u8]) -> io::Result<host::Meta> {
        self.local.write_file(p, bytes)
    }
    fn create_file_new(&self, p: &Path) -> io::Result<()> {
        self.local.create_file_new(p)
    }
    fn create_dir(&self, p: &Path, recursive: bool) -> io::Result<()> {
        self.local.create_dir(p, recursive)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.local.rename(from, to)
    }
    fn remove(&self, p: &Path, recursive: bool) -> io::Result<()> {
        self.local.remove(p, recursive)
    }
    fn repo_root(&self, p: &Path) -> io::Result<Option<PathBuf>> {
        self.local.repo_root(p)
    }
    fn shells(&self) -> io::Result<host::ShellInventory> {
        self.local.shells()
    }
    fn watch(&self, dirs: &[PathBuf]) -> io::Result<host::WatchSub> {
        self.local.watch(dirs)
    }
}

struct Daemon {
    registry: Arc<AgentSessionRegistry>,
    store: Arc<MachineStore>,
    workspace: WorkspaceId,
    host: Arc<SlowRepo>,
    now: Arc<AtomicU64>,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn new() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let store = MachineStore::open(dir.path().join("machine.json"));
        let workspace = store
            .workspace_create(None, Some("one".into()), None)
            .unwrap()
            .id;
        store
            .tab_create(workspace, None, PaneSeed::bare(PANE), None, None)
            .unwrap();
        let now = Arc::new(AtomicU64::new(100));
        let clock = Arc::clone(&now);
        Self {
            registry: AgentSessionRegistry::with_clock(Arc::clone(&store), 60, move || {
                clock.load(Ordering::SeqCst)
            }),
            store,
            workspace,
            host: SlowRepo::new(),
            now,
            _dir: dir,
        }
    }

    /// `work` on a thread of its own, as each connection of the daemon has one.
    fn send<T: Send + 'static>(
        &self,
        work: impl FnOnce(&AgentSessionRegistry, &SlowRepo) -> T + Send + 'static,
    ) -> Receiver<T> {
        let (registry, host) = (Arc::clone(&self.registry), Arc::clone(&self.host));
        let (done, result) = channel();
        std::thread::spawn(move || {
            let _ = done.send(work(&registry, &host));
        });
        result
    }

    /// `work` while the disk behind `/slow` is stuck.
    fn at_once<T: Send + 'static>(
        &self,
        what: &str,
        work: impl FnOnce(&AgentSessionRegistry, &SlowRepo) -> T + Send + 'static,
    ) -> T {
        finish(what, &self.send(work))
    }

    fn start(&self, sub_id: &'static str, cwd: &'static str) -> Receiver<()> {
        self.send(move |registry, host| {
            let plan = HookSessionPlan::Start { kind_title: None };
            registry
                .apply_hook_child(&child(sub_id, cwd), &plan, host)
                .unwrap();
        })
    }

    fn row(&self, sub_id: &str) -> AgentSessionSummary {
        let mut rows: Vec<_> = self
            .rows()
            .into_iter()
            .filter(|row| row.external_sub_id.as_deref() == Some(sub_id))
            .collect();
        assert_eq!(rows.len(), 1, "one row for {sub_id}: {rows:#?}");
        rows.remove(0)
    }

    fn rows(&self) -> Vec<AgentSessionSummary> {
        self.store
            .machine()
            .workspaces
            .iter()
            .flat_map(|ws| ws.agent_sessions.clone())
            .collect()
    }
}

fn finish<T>(what: &str, result: &Receiver<T>) -> T {
    result
        .recv_timeout(AT_ONCE)
        .unwrap_or_else(|e| panic!("{what}: {e}"))
}

fn still_waits<T>(result: &Receiver<T>) -> bool {
    matches!(result.recv_timeout(A_WHILE), Err(RecvTimeoutError::Timeout))
}

fn child(sub_id: &str, cwd: &str) -> HookChildRoute {
    HookChildRoute {
        pane: Some(PANE),
        parent: ParentRef::Pane { pane: PANE },
        agent: CLIAgent::Claude.slug().into(),
        external_id: Some("main".into()),
        external_sub_id: Some(sub_id.into()),
        title: None,
        cwd: Some(cwd.into()),
    }
}

fn ended() -> HookSessionPlan {
    HookSessionPlan::End {
        outcome: SessionOutcome::Succeeded,
        reply: None,
    }
}

fn launch(sub_id: &str) -> HookLaunch {
    HookLaunch {
        agent_id: sub_id.into(),
        name: Some("scout".into()),
        task: None,
        running: true,
        finished: false,
    }
}

/// `Start` of the session `name`, for the row `id` when a trace chose it.
fn start_report(
    workspace: WorkspaceId,
    name: &str,
    id: Option<AgentSessionId>,
    cwd: &str,
    project_root: Option<&str>,
) -> AgentSessionReport {
    let (agent, reported_by) = match id {
        Some(_) => (CLIAgent::Pi, ReportedBy::Trace),
        None => (CLIAgent::Claude, ReportedBy::Explicit),
    };
    AgentSessionReport::Start {
        id,
        identity: AgentSessionIdentity {
            parent: None,
            agent: agent.slug().into(),
            external_id: Some(name.into()),
            external_sub_id: Some(name.into()),
            instance: None,
        },
        title: None,
        cwd: Some(cwd.into()),
        project_root: project_root.map(str::to_string),
        group: None,
        workspace: Some(workspace),
        resumable: false,
        capabilities: SessionCapabilities {
            decision_via_hook: true,
            input_channel: false,
        },
        reported_by,
    }
}

fn in_repo(root: &str) -> (Option<String>, Option<SessionGroup>) {
    let root = root.to_string();
    (Some(root.clone()), Some(SessionGroup::Repo { root }))
}

fn place(row: &AgentSessionSummary) -> (Option<String>, Option<SessionGroup>) {
    (row.project_root.clone(), row.group.clone())
}

/// What everybody else wants of the registry while a new row for `new` waits
/// for its disk, then what became of that row.
fn others_are_served_while(stuck: impl FnOnce(&Daemon) -> Receiver<()>) {
    let daemon = Daemon::new();
    let workspace = daemon.workspace;
    let asking = daemon
        .registry
        .report(
            start_report(workspace, "asking", None, QUICK, None),
            &*daemon.host,
        )
        .unwrap()
        .id;
    let waits = |request: &'static str| {
        move |registry: &AgentSessionRegistry, host: &SlowRepo| {
            let event = AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: None,
                request_id: Some(request.into()),
            };
            let report = AgentSessionReport::Event {
                id: asking,
                event,
                reported_by: None,
            };
            registry.report(report, host).unwrap();
            registry
                .begin_decision_wait(asking, request, WaitingKind::Permission, None, PANE, 1, 0)
                .expect("the hook waits for an answer")
        }
    };

    let stuck = stuck(&daemon);
    daemon.host.wait_until_asked();

    finish("the start of another", &daemon.start("other", QUICK));
    daemon.at_once("the end of another", |registry, host| {
        registry
            .apply_hook_child(&child("other", QUICK), &ended(), host)
            .unwrap();
    });
    daemon.at_once("the log", move |registry, _| {
        registry.log(asking, None).unwrap();
    });
    daemon.at_once("the sweep", |registry, _| registry.sweep_expired());
    let wait = daemon.at_once("a question", waits("first"));
    daemon.at_once("the answer to it", move |registry, _| {
        registry
            .decide(asking, "first", AgentSessionDecision::Deny)
            .unwrap();
        assert!(registry.await_decision(wait).is_some());
    });
    let wait = daemon.at_once("a second question", waits("second"));
    daemon.at_once("a handoff", move |registry, _| {
        registry.cancel_all_pending_decisions();
        assert!(registry.await_decision(wait).is_none());
    });
    assert!(still_waits(&stuck));
    assert_eq!(daemon.rows().len(), 2);

    daemon.host.answer();
    finish("the new row", &stuck);
    assert_eq!(place(&daemon.row("new")), in_repo("/slow"));
    assert_eq!(place(&daemon.row("other")), in_repo("/quick"));
    assert_eq!(daemon.row("other").phase, SessionPhase::Ended);
    assert_eq!(daemon.host.git_runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_subagent_on_a_stuck_disk_holds_up_nobody_else() {
    others_are_served_while(|daemon| daemon.start("new", SLOW));
}

#[test]
fn a_launch_on_a_stuck_disk_holds_up_nobody_else() {
    others_are_served_while(|daemon| {
        daemon.send(|registry, host| {
            registry
                .apply_hook_launch(&child("new", SLOW), None, &launch("new"), host)
                .unwrap();
        })
    });
}

#[test]
fn a_session_on_a_stuck_disk_holds_up_nobody_else() {
    for id in [None, Some(AgentSessionId::new())] {
        others_are_served_while(|daemon| {
            let report = start_report(daemon.workspace, "new", id, SLOW, None);
            daemon.send(move |registry, host| {
                registry.report(report, host).unwrap();
            })
        });
    }
}

#[test]
fn what_is_said_about_a_row_that_is_being_made_counts_once_it_is_there() {
    let daemon = Daemon::new();
    let start = daemon.start("new", SLOW);
    daemon.host.wait_until_asked();

    let launched = daemon.send(|registry, host| {
        registry
            .apply_hook_launch(&child("new", SLOW), None, &launch("new"), host)
            .unwrap();
    });
    assert!(still_waits(&launched));
    let end = daemon.send(|registry, host| {
        registry
            .apply_hook_child(&child("new", SLOW), &ended(), host)
            .unwrap();
    });
    assert!(still_waits(&end));

    daemon.host.answer();
    for (what, report) in [("start", start), ("launch", launched), ("end", end)] {
        finish(what, &report);
    }
    let row = daemon.row("new");
    assert_eq!(row.phase, SessionPhase::Ended);
    assert_eq!(row.title, "scout");
    assert_eq!(place(&row), in_repo("/slow"));
    assert_eq!(daemon.host.asked(), 1, "the row was there for the others");
}

#[test]
fn a_trace_and_its_agent_can_speak_of_the_row_before_it_is_made() {
    let daemon = Daemon::new();
    let id = AgentSessionId::new();
    let report = start_report(daemon.workspace, "new", Some(id), SLOW, None);
    let start = daemon.send(move |registry, host| registry.report(report, host).unwrap());
    daemon.host.wait_until_asked();

    let announced = daemon.send(move |registry, _| {
        registry
            .register_input_capability(id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .map(|_| ())
    });
    assert!(still_waits(&announced));
    daemon.host.answer();
    finish("the start", &start);
    finish("what the agent says", &announced).unwrap();
    assert!(daemon.row("new").capabilities.input_channel);
}

#[test]
fn what_a_trace_learns_of_a_row_being_made_is_not_overtaken_by_its_start() {
    let daemon = Daemon::new();
    let id = AgentSessionId::new();
    let titled = |name: &str, cwd: &str, new_title: &str| {
        let mut report = start_report(daemon.workspace, name, Some(id), cwd, None);
        if let AgentSessionReport::Start { title, .. } = &mut report {
            *title = Some(new_title.into());
        }
        report
    };
    let first = titled("unknown yet", SLOW, "first");
    let first = daemon.send(move |registry, host| registry.report(first, host).unwrap());
    daemon.host.wait_until_asked();
    let second = titled("new", QUICK, "second");
    let second = daemon.send(move |registry, host| registry.report(second, host).unwrap());
    assert!(still_waits(&second));

    daemon.host.answer();
    assert!(finish("the first", &first).created);
    assert!(!finish("the second", &second).created);
    let row = daemon.row("new");
    assert_eq!((row.id, row.title.as_str()), (id, "second"));
    assert_eq!(place(&row), in_repo("/slow"));
    assert_eq!(daemon.host.asked(), 1, "the row was there for the second");
    assert_eq!(daemon.rows().len(), 1);
}

#[test]
fn the_end_of_a_trace_ends_the_row_that_was_being_made() {
    let daemon = Daemon::new();
    let id = AgentSessionId::new();
    let report = start_report(daemon.workspace, "new", Some(id), SLOW, None);
    let start = daemon.send(move |registry, host| registry.report(report, host).unwrap());
    daemon.host.wait_until_asked();

    let said = daemon.send(move |registry, host| {
        let event = AgentSessionEventKind::Reply {
            text: "done".into(),
        };
        let report = AgentSessionReport::Event {
            id,
            event,
            reported_by: Some(ReportedBy::Trace),
        };
        registry.report(report, host).map(|_| ())
    });
    assert!(still_waits(&said));
    let end = daemon.send(move |registry, host| {
        let report = AgentSessionReport::End {
            id,
            outcome: SessionOutcome::Succeeded,
            message: None,
            reported_by: Some(ReportedBy::Trace),
        };
        registry.report(report, host).map(|_| ())
    });
    assert!(still_waits(&end));

    daemon.host.answer();
    finish("the start", &start);
    finish("the end", &end).unwrap();
    // Either may be first now, and nothing is said of a session that is over.
    let _ = finish("the reply", &said);
    assert_eq!(daemon.row("new").phase, SessionPhase::Ended);
}

#[test]
fn a_row_that_expired_makes_place_for_one_where_the_agent_is_now() {
    let daemon = Daemon::new();
    daemon.host.answer();
    finish("the first", &daemon.start("again", QUICK));
    let first = daemon.row("again").id;
    daemon
        .registry
        .apply_hook_child(&child("again", QUICK), &ended(), &*daemon.host)
        .unwrap();

    daemon.now.fetch_add(120_000, Ordering::SeqCst);
    finish("the second", &daemon.start("again", SLOW));
    let row = daemon.row("again");
    assert_ne!(row.id, first);
    assert_eq!(place(&row), in_repo("/slow"));
}

#[test]
fn a_repository_is_looked_for_only_to_place_a_new_row() {
    let daemon = Daemon::new();
    let report = |cwd, project| start_report(daemon.workspace, "one", None, cwd, project);
    let host = &*daemon.host;

    let id = daemon
        .registry
        .report(report(QUICK, Some("/chosen")), host)
        .unwrap()
        .id;
    assert_eq!(host.asked(), 0, "the report says where it goes");
    assert_eq!(place(&daemon.row("one")), in_repo("/chosen"));

    // The disk is stuck: any of these would hang.
    daemon.at_once("a start of a row that is there", {
        let report = report(SLOW, None);
        move |registry, host| registry.report(report, host).unwrap()
    });
    daemon.at_once("a start that only changes a row", {
        let mut report = report(SLOW, None);
        if let AgentSessionReport::Start { id: chosen, .. } = &mut report {
            *chosen = Some(id);
        }
        move |registry, host| registry.report(report, host).unwrap()
    });
    daemon.at_once("a change of a row nobody knows", {
        let mut report = report(SLOW, None);
        if let AgentSessionReport::Start { id, identity, .. } = &mut report {
            *id = Some(AgentSessionId::new());
            identity.external_id = Some("unknown".into());
        }
        move |registry, host| registry.report(report, host).unwrap_err()
    });
    daemon.at_once("the end of a subagent nobody knows", |registry, host| {
        registry
            .apply_hook_child(&child("unknown", SLOW), &ended(), host)
            .unwrap();
    });
    daemon.at_once("a launch that is over already", |registry, host| {
        let over = HookLaunch {
            running: false,
            finished: true,
            ..launch("unknown")
        };
        registry
            .apply_hook_launch(&child("unknown", SLOW), None, &over, host)
            .unwrap();
    });
    assert_eq!(host.asked(), 0);
    assert_eq!(daemon.rows().len(), 1);
}
