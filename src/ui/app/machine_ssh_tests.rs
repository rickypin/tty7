//! A window on another machine, whose layout holds SSH panes of that machine's
//! own. They are used through the machine: this computer never connects to
//! what they are connected to, and puts nothing else in their place.
//!
//! The machine's tree is a real [`MachineStore`] behind a real control link. Its
//! panes, and this computer's daemon, are played by [`FakeDaemon`].

use super::test_window::harness;
use super::unplaced_pane_gpui_tests::FakeDaemon;
use super::{ForwardOwnerKey, SpawnWhere, Tab, Tty7App, tab_to_session};
use crate::core::config::Config;
use crate::core::session::{
    RemoteRef, RemoteTarget, SessionPane, SshPane, WindowView, WindowViews, WorkspaceId,
    WorkspaceStore,
};
use crate::core::ssh_profile::{AuthMode, ForwardRule, SshProfile};
use crate::daemon::protocol::{
    DaemonMsg, ForwardStatus, ManagedForward, NativeSshSpec, RemoteContext, RemoteKind, SshPhase,
};
use crate::terminal::view::TerminalView;
use crate::ui::forwards::Wanted;
use crate::ui::host_registry::HostId;
use crate::ui::machine_mirror::MachineMirrors;
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::pending_pane::PendingState;
use crate::ui::remote_workspace::RemoteLinks;
use crate::ui::tree_sync;
use gpui::{Entity, TestAppContext, VisualTestContext};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tty7_core::core::machine::{
    Axis, LayoutDelta, MachineStore, PaneSeed, Subscription, Tab as TreeTab,
};
use tty7_core::daemon::control::ControlHello;
use tty7_core::host::local::LocalHost;
use tty7_core::host::remote::RemoteHost;
use tty7_core::host::server::{PaneDirectory, Services, serve_with};

const SHELL: u64 = 10;
const WEB: u64 = 11;
const DB: u64 = 12;

fn spec(host: &str) -> Box<NativeSshSpec> {
    let mut spec: NativeSshSpec =
        serde_json::from_str(r#"{"host":"","port":22,"user":"me","auth_mode":"agent"}"#).unwrap();
    spec.host = host.into();
    Box::new(spec)
}

fn ssh(pane: u64, spec: Box<NativeSshSpec>) -> PaneSeed {
    PaneSeed {
        ssh_spec: Some(spec),
        ..PaneSeed::bare(pane)
    }
}

/// What a daemon says of an SSH pane to whoever attaches to it.
fn connected_to(host: &str) -> Vec<DaemonMsg> {
    vec![
        DaemonMsg::RemoteContext(Some(RemoteContext {
            kind: RemoteKind::NativeSsh,
            argv: Vec::new(),
            target: host.into(),
        })),
        DaemonMsg::SshStatus {
            phase: SshPhase::Connected,
        },
    ]
}

/// The same once the session is over, with `reason`.
fn over(host: &str, reason: &str) -> Vec<DaemonMsg> {
    let mut said = connected_to(host);
    said.push(DaemonMsg::SshStatus {
        phase: SshPhase::Failed {
            reason: reason.into(),
        },
    });
    said.push(DaemonMsg::Exited { code: None });
    said
}

/// The other machine: its tree, its panes, and the window this computer has
/// open on its one workspace.
struct Far {
    daemon: FakeDaemon,
    store: Arc<MachineStore>,
    machine_ws: WorkspaceId,
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    host: HostId,
    changes: Arc<Mutex<Vec<LayoutDelta>>>,
    _changes: Subscription,
    _dir: tempfile::TempDir,
}

impl Far {
    /// `tree` fills in the workspace before the window opens on it.
    fn open(
        cx: &mut TestAppContext,
        running: &[u64],
        tree: impl FnOnce(&MachineStore, WorkspaceId),
    ) -> Self {
        let daemon = FakeDaemon::running(running);
        daemon.says(WEB, connected_to("web.example.com"));
        daemon.says(DB, connected_to("db.example.com"));
        Self::open_on(cx, daemon, tree)
    }

    /// `daemon` runs the machine's panes.
    fn open_on(
        cx: &mut TestAppContext,
        daemon: FakeDaemon,
        tree: impl FnOnce(&MachineStore, WorkspaceId),
    ) -> Self {
        let panes: Arc<dyn PaneDirectory> = Arc::new(daemon.directory());
        Self::open_with(cx, daemon, Some(panes), tree)
    }

    /// A machine whose control link knows of no `panes` keeps no closed tabs.
    fn open_with(
        cx: &mut TestAppContext,
        daemon: FakeDaemon,
        panes: Option<Arc<dyn PaneDirectory>>,
        tree: impl FnOnce(&MachineStore, WorkspaceId),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = MachineStore::open(dir.path().join("machine.json"));
        let machine_ws = store.workspace_create(None, None, None).unwrap().id;
        tree(&store, machine_ws);
        let changes = Arc::new(Mutex::new(Vec::new()));
        let heard = changes.clone();
        let _changes = store.subscribe(Arc::new(move |_, delta| {
            heard.lock().unwrap().push(delta.clone());
        }));

        let target = RemoteTarget::LocalStdio {
            program: "tty7-server".into(),
            args: Vec::new(),
        };
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut services = Services::with_machine(store.clone());
        services.panes = panes;
        std::thread::spawn(move || {
            let _ = serve_with(server, LocalHost::new(), services);
        });
        let link = RemoteHost::over_unix(
            client,
            &target.connection_key(),
            &ControlHello::gui("tok", "test"),
        )
        .unwrap();
        let host = target.host_id();

        let (app, mut vcx) = harness(cx);
        let view = WindowView::on_remote(RemoteRef::new(target, machine_ws));
        let client_ws = view.id;
        app.update_in(&mut vcx, |app, window, cx| {
            crate::ui::windows::WindowRegistry::init(cx);
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            crate::ui::remote_connect::HostLinks::insert(cx, link, "/home/me".into());
            app.workspace = client_ws;
            let (handle, this) = (window.window_handle(), cx.weak_entity());
            crate::ui::windows::WindowRegistry::register(cx, client_ws, handle, this);
        });
        super::spawn_probe::take();
        vcx.update(|_, cx| tree_sync::hydrate_window_from_tree(cx, client_ws));
        let mut far = Far {
            daemon,
            store,
            machine_ws,
            app,
            vcx,
            host,
            changes,
            _changes,
            _dir: dir,
        };
        let tabs = far.tree().len();
        far.until("the layout is up", |app, _| app.tabs.len() == tabs);
        far
    }

    fn until(&mut self, what: &str, done: impl Fn(&Tty7App, &gpui::App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.vcx.run_until_parked();
            if self.app.read_with(&self.vcx, |app, cx| done(app, cx)) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {}", self.state());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything the window has told the machine so far has been answered.
    fn settle(&mut self) {
        self.until("the machine is told", |app, cx| {
            tree_sync::tree_ops_settled(cx, app.workspace)
        });
    }

    fn state(&self) -> String {
        let slots = self.app.read_with(&self.vcx, |app, cx| {
            let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            slots.map(|slot| describe(&slot, cx)).collect::<Vec<_>>()
        });
        format!("{slots:?}; the tree: {:?}", self.tree())
    }

    /// The layout on the machine, without the sidebar group the window files a
    /// tab under: it writes that down whenever it has worked it out.
    fn tree(&self) -> Vec<TreeTab> {
        let mut tabs = self.store.workspace(self.machine_ws).unwrap().tabs;
        tabs.iter_mut().for_each(|tab| tab.last_auto = None);
        tabs
    }

    /// The host the machine's own records have `pane` down as connected to.
    fn recorded(&self, pane: u64) -> Option<String> {
        Some(self.store.pane(pane)?.ssh_spec?.host)
    }

    /// Something on the machine changes its layout, and the window hears of it.
    fn changes(&mut self, change: impl FnOnce(&MachineStore, WorkspaceId)) {
        self.changes.lock().unwrap().clear();
        change(&self.store, self.machine_ws);
        let deltas = std::mem::take(&mut *self.changes.lock().unwrap());
        assert!(!deltas.is_empty());
        let (host, key) = (self.host, self.machine_ws.to_string());
        // Not through the window: a delta takes it itself.
        self.vcx.cx.update(|cx| {
            for delta in deltas {
                tree_sync::on_layout_delta(cx, host, &key, delta);
            }
        });
        // With a pane there twice the window and the machine would correct each
        // other for good.
        let mut shown = self.app.read_with(&self.vcx, |app, cx| {
            let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            let numbers = slots.map(|slot| pane_number(&slot, cx));
            numbers.collect::<Vec<_>>()
        });
        shown.sort_unstable();
        let all = shown.len();
        shown.dedup();
        assert_eq!(shown.len(), all, "{}", self.state());
    }

    fn slot_state(&self, tab: usize) -> Vec<String> {
        self.app.read_with(&self.vcx, |app, cx| {
            let slots = app.tabs[tab].pane.leaves();
            slots.iter().map(|slot| describe(slot, cx)).collect()
        })
    }

    fn view(&self, pane: u64) -> Entity<TerminalView> {
        self.app.read_with(&self.vcx, |app, cx| {
            app.tabs
                .iter()
                .flat_map(|tab| tab.pane.terminals())
                .find(|view| view.read(cx).pane_id == pane)
                .unwrap_or_else(|| panic!("pane {pane} is up"))
        })
    }

    /// The window itself ended no pane, whichever its machine has ended.
    #[track_caller]
    fn assert_ended_none(&self) {
        self.vcx.background_executor.run_until_parked();
        assert_eq!(self.daemon.killed_by_now(), [0_u64; 0]);
    }

    /// This computer connected to nothing and started nothing.
    #[track_caller]
    fn assert_only_attached(&self) {
        assert_eq!(self.daemon.dialled(), [""; 0], "nothing is dialled");
        assert_eq!(self.daemon.started(), 0, "nothing stands in for a pane");
        let asked = super::spawn_probe::take();
        assert!(
            !asked
                .iter()
                .any(|spawn| matches!(spawn, super::spawn_probe::Spawn::Ssh(_))),
            "{asked:?}"
        );
    }
}

fn pane_number(slot: &PaneSlot, cx: &gpui::App) -> u64 {
    match slot {
        PaneSlot::Ready(view) => view.read(cx).pane_id,
        PaneSlot::Connecting(pending) => pending.read(cx).spawn.restore_pane.unwrap_or(0),
    }
}

/// `pane: ready`, or what the slot waiting for it says.
fn describe(slot: &PaneSlot, cx: &gpui::App) -> String {
    match slot {
        PaneSlot::Ready(view) => format!("{}: ready", view.read(cx).pane_id),
        PaneSlot::Connecting(pending) => {
            let pending = pending.read(cx);
            let pane = pending.spawn.restore_pane.unwrap_or(0);
            match &pending.state {
                PendingState::Connecting => format!("{pane}: connecting"),
                PendingState::Failed(why) => format!("{pane}: failed: {why}"),
                PendingState::NotRunning { ssh: true } => format!("{pane}: ssh not running"),
                PendingState::NotRunning { ssh: false } => format!("{pane}: not running"),
                PendingState::Disconnected => format!("{pane}: disconnected"),
            }
        }
    }
}

/// A shell beside an SSH pane on `web`, and a tab that is one on `db`.
fn split_and_ssh_tab(store: &MachineStore, ws: WorkspaceId) {
    split(store, ws);
    store
        .tab_create(ws, None, ssh(DB, spec("db.example.com")), None, None)
        .unwrap();
    let first = store.workspace(ws).unwrap().tabs[0].id;
    store.workspace_set_active_tab(ws, first, None).unwrap();
}

/// The first forward of `pane`, by this rule.
fn forward_of(pane: u64, rule: &ForwardRule) -> ManagedForward {
    let live = crate::ui::ssh_connect::map_forward(rule);
    ManagedForward {
        id: 1,
        pane_id: pane,
        kind: live.kind,
        bind_host: live.bind_host,
        bind_port: live.bind_port,
        target_host: live.target_host,
        target_port: live.target_port,
        description: None,
        status: ForwardStatus::Listening,
        enabled: true,
    }
}

fn split(store: &MachineStore, ws: WorkspaceId) {
    store
        .tab_create(ws, None, PaneSeed::bare(SHELL), None, None)
        .unwrap();
    let web = ssh(WEB, spec("web.example.com"));
    store
        .pane_split(ws, SHELL, Axis::Horizontal, 0.5, web, false, None)
        .unwrap();
}

/// A host saved on this computer, logged in to with the agent.
fn save_host(far: &mut Far, name: &str) -> uuid::Uuid {
    let mut profile = SshProfile::new(name);
    profile.host = format!("{name}.example.com");
    profile.auth = AuthMode::Agent;
    let id = profile.id;
    far.vcx
        .update(|_, cx| cx.global_mut::<Config>().ssh_profiles.push(profile));
    id
}

#[gpui::test]
fn opening_the_workspace_attaches_to_them_through_the_machine(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    let before = far.tree();
    far.until("every pane is up", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let views: Vec<_> = slots.filter_map(|slot| slot.terminal().cloned()).collect();
        views.len() == 3
            && views
                .iter()
                .all(|v| v.read(cx).pane_id == SHELL || v.read(cx).is_ssh_of_its_machine())
    });

    let mut attached = far.daemon.attached();
    attached.sort();
    assert_eq!(attached, [SHELL, WEB, DB]);
    for pane in [WEB, DB] {
        let view = far.view(pane);
        view.read_with(&far.vcx, |view, _| {
            assert_eq!(view.host_id(), far.host);
            assert!(view.ssh_spec().is_none(), "how it connects stays there");
        });
    }
    far.assert_only_attached();

    // A sync the window has something to say in leaves them where they are.
    far.app
        .update_in(&mut far.vcx, |app, window, cx| app.new_tab(window, cx));
    far.until("the new tab is up", |app, _| {
        app.tabs.iter().all(|tab| !tab.pane.terminals().is_empty())
    });
    far.settle();
    assert_eq!(far.tree().len(), 3);
    let kept: Vec<_> = far
        .tree()
        .into_iter()
        .filter(|tab| before.iter().any(|b| b.id == tab.id))
        .collect();
    assert_eq!(kept, before, "the machine's layout is as it was");
    assert_eq!(far.daemon.dialled(), [""; 0]);
}

/// The host in the machine's record being saved here too changes nothing.
#[gpui::test]
fn one_on_a_host_that_is_saved_here_is_not_connected_from_here_either(cx: &mut TestAppContext) {
    let saved = uuid::Uuid::new_v4();
    let mut far = Far::open(cx, &[], |store, ws| {
        let mut db = spec("db.example.com");
        db.profile_id = Some(saved.to_string());
        store.tab_create(ws, None, ssh(DB, db), None, None).unwrap();
    });
    let id = save_host(&mut far, "db");
    far.vcx
        .update(|_, cx| cx.global_mut::<Config>().ssh_profiles[0].id = saved);
    assert_ne!(id, saved);
    let ws = far.app.read_with(&far.vcx, |app, _| app.workspace);
    far.vcx
        .update(|_, cx| tree_sync::resync_window_from_tree(cx, ws));
    far.until("it is asked for", |app, cx| {
        describe(&app.tabs[0].pane.leaves()[0], cx).ends_with("not running")
    });
    far.assert_only_attached();
}

#[gpui::test]
fn one_the_machine_does_not_run_says_so_in_its_place(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL], split_and_ssh_tab);
    let before = far.tree();
    far.until("both are refused", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        slots
            .filter(|s| describe(s, cx).ends_with("ssh not running"))
            .count()
            == 2
    });
    assert_eq!(far.slot_state(0), ["10: ready", "11: ssh not running"]);
    assert_eq!(far.slot_state(1), ["12: ssh not running"]);

    // It is an answer, so it is not asked again.
    for _ in 0..4 {
        far.vcx
            .background_executor
            .advance_clock(Duration::from_secs(30));
        far.vcx.run_until_parked();
    }
    let mut refused = far.daemon.refused();
    refused.sort();
    assert_eq!(refused, [WEB, DB]);
    far.assert_only_attached();

    far.app.update_in(&mut far.vcx, |app, _, cx| {
        assert!(!app.can_hibernate_tab(0, cx));
        app.save_session(cx)
    });
    far.settle();
    assert_eq!(far.tree(), before, "and it keeps its place in the layout");
    assert_eq!(far.recorded(WEB).as_deref(), Some("web.example.com"));
}

/// A machine out of reach has not said that a pane is gone.
#[gpui::test]
fn one_whose_machine_is_not_reached_is_asked_for_again(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[DB]);
    daemon.says(DB, connected_to("db.example.com"));
    daemon.out_of_reach_for(1);
    let mut far = Far::open_on(cx, daemon, |store, ws| {
        store
            .tab_create(ws, None, ssh(DB, spec("db.example.com")), None, None)
            .unwrap();
    });
    far.until("the machine is not reached", |app, cx| {
        describe(&app.tabs[0].pane.leaves()[0], cx).starts_with("12: failed")
    });
    far.vcx
        .background_executor
        .advance_clock(Duration::from_secs(2));
    far.until("it comes up", |app, _| {
        app.tabs[0].pane.terminals().len() == 1
    });
    assert_eq!(far.daemon.attached(), [DB]);
    far.assert_only_attached();
}

#[gpui::test]
fn one_that_turns_up_in_the_layout_is_attached_to_and_nothing_else(cx: &mut TestAppContext) {
    const RUNS: u64 = 21;
    const GONE: u64 = 22;
    const GONE_BESIDE: u64 = 23;
    const SHELL_GONE: u64 = 24;
    let mut far = Far::open(cx, &[SHELL, RUNS], |store, ws| {
        store
            .tab_create(ws, None, PaneSeed::bare(SHELL), None, None)
            .unwrap();
    });
    far.daemon.says(RUNS, connected_to("web.example.com"));
    far.changes(|store, ws| {
        for pane in [RUNS, GONE] {
            let seed = ssh(pane, spec("web.example.com"));
            store.tab_create(ws, None, seed, None, None).unwrap();
        }
        let beside = ssh(GONE_BESIDE, spec("db.example.com"));
        store
            .pane_split(ws, SHELL, Axis::Vertical, 0.5, beside, false, None)
            .unwrap();
    });
    far.until("all are answered", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        !slots
            .map(|s| describe(&s, cx))
            .any(|s| s.ends_with("connecting"))
    });
    assert_eq!(far.slot_state(0), ["10: ready", "23: ssh not running"]);
    assert_eq!(far.slot_state(1), ["21: ready"]);
    // A new tab comes without its panes' records, so what this one was is not
    // known here. No shell is a safe guess.
    assert_eq!(far.slot_state(2), ["22: not running"]);
    far.assert_only_attached();

    // A pane the machine says is a shell is another matter.
    far.changes(|store, ws| {
        let shell = PaneSeed::bare(SHELL_GONE);
        store
            .pane_split(ws, RUNS, Axis::Vertical, 0.5, shell, false, None)
            .unwrap();
    });
    far.until("a shell takes its place", |app, _| {
        app.tabs[1].pane.terminals().len() == 2
    });
    assert_eq!(far.daemon.started(), 1);
    assert_eq!(far.daemon.dialled(), [""; 0]);
}

/// Closing ends the pane on its machine, so a reopen finds it gone. The
/// machine still knows where it went, for its own window to connect again.
#[gpui::test]
fn a_closed_one_reopens_as_the_machines(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split);
    // One the window has only heard of in passing: what its pane is comes with
    // the answer to the reopen.
    far.changes(|store, ws| {
        let db = ssh(DB, spec("db.example.com"));
        store.tab_create(ws, None, db, None, None).unwrap();
    });
    for (tab, pane, host) in [(1, DB, "db.example.com"), (0, WEB, "web.example.com")] {
        far.until("it is up", |app, cx| {
            let views = app.tabs[tab].pane.terminals();
            views.iter().any(|v| v.read(cx).is_ssh_of_its_machine())
        });
        far.app.update_in(&mut far.vcx, |app, window, cx| {
            app.close_tab_inner(tab, true, window, cx)
        });
        far.settle();
        assert_eq!(far.tree().len(), 1);
        assert!(!far.daemon.runs(pane), "the machine ended it with its tab");

        far.app.update_in(&mut far.vcx, |app, window, cx| {
            app.reopen_closed_tab(window, cx)
        });
        far.until("the machine gives it back", |app, cx| {
            let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            let gone = format!("{pane}: ssh not running");
            slots.map(|s| describe(&s, cx)).any(|s| s == gone)
        });
        far.settle();
        assert_eq!(far.tree().len(), 2);
        assert_eq!(far.recorded(pane).as_deref(), Some(host));
        assert_eq!(far.daemon.dialled(), [""; 0]);
    }

    // One that is only spoken for closes no other way.
    let spoken_for = far.app.update_in(&mut far.vcx, |app, window, cx| {
        let is_db = |tab: &Tab| describe(&tab.pane.leaves()[0], cx) == "12: ssh not running";
        let at = app.tabs.iter().position(is_db);
        app.close_tab_inner(at.unwrap(), true, window, cx);
        at
    });
    assert!(spoken_for.is_some());
    far.settle();
    assert_eq!(far.tree().len(), 1);
    far.assert_ended_none();
}

/// A window keeps closed tabs itself where the machine does not.
#[gpui::test]
fn one_from_the_windows_own_list_is_the_machines_too(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    daemon.says(WEB, connected_to("web.example.com"));
    let mut far = Far::open_with(cx, daemon, None, split_and_ssh_tab);
    far.until("one is up, the other gone", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let said: Vec<_> = slots.map(|s| describe(&s, cx)).collect();
        said == ["10: ready", "11: ready", "12: ssh not running"]
            && app.tabs[0].pane.terminals()[1]
                .read(cx)
                .is_ssh_of_its_machine()
    });
    far.daemon.end(WEB);
    far.daemon.end(SHELL);
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        for _ in 0..2 {
            app.close_tab_inner(0, true, window, cx);
        }
        assert_eq!(app.closed.len(), 2);
    });
    far.settle();
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        app.reopen_closed_here(window, cx);
        app.reopen_closed_here(window, cx);
    });
    far.until("the shell is back, the others say why not", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let said: Vec<_> = slots.map(|s| describe(&s, cx)).collect();
        let count = |end| said.iter().filter(|s| s.ends_with(end)).count();
        count(": ready") == 1 && count("ssh not running") == 2
    });
    assert_eq!(far.daemon.started(), 1, "the shell alone is started again");
    assert_eq!(far.daemon.dialled(), [""; 0]);
}

/// A tab on `db`, and a closed one: a shell beside an SSH pane on `web`.
fn one_open_and_one_closed(store: &MachineStore, ws: WorkspaceId) {
    let db = ssh(DB, spec("db.example.com"));
    store.tab_create(ws, None, db, None, None).unwrap();
    let shell = PaneSeed {
        cwd: Some("/srv".into()),
        ..PaneSeed::bare(SHELL)
    };
    let tab = store.tab_create(ws, None, shell, None, None).unwrap().id;
    let web = ssh(WEB, spec("web.example.com"));
    store
        .pane_split(ws, SHELL, Axis::Vertical, 0.25, web, false, None)
        .unwrap();
    store
        .tab_rename(ws, tab, Some("deploy".into()), None)
        .unwrap();
    let now = crate::ui::home::now_secs();
    store.tab_close_remembered(ws, tab, &[], now, None).unwrap();
}

/// The machine gives a tab back to a window that has left for a workspace of
/// this computer. It goes back where it was, as it was.
#[gpui::test]
fn a_reopen_answered_after_the_window_moved_on_goes_back_to_its_workspace(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[DB], one_open_and_one_closed);
    far.settle();
    let ws = far.machine_ws;
    let closed = far.store.workspace(ws).unwrap().closed[0].tab.clone();
    let from = far.app.update_in(&mut far.vcx, |app, window, cx| {
        let from = app.workspace;
        app.reopen_closed_tab(window, cx);
        app.switch_workspace(None, window, cx);
        assert_ne!(app.workspace, from);
        from
    });
    let store = far.store.clone();
    far.until("it is back on the machine", |_, _| {
        let now = store.workspace(ws).unwrap();
        now.closed.is_empty() && now.tabs.last().unwrap().root == closed.root
    });
    assert_eq!(far.tree().last(), Some(&closed), "whole, under its name");
    assert_eq!(far.tree().len(), 2);
    assert_eq!(far.recorded(WEB).as_deref(), Some("web.example.com"));
    let shell = far.store.pane(SHELL).unwrap();
    assert_eq!(shell.cwd.as_deref(), Some("/srv"));
    let host = far.host;
    far.app.read_with(&far.vcx, |app, cx| {
        assert_eq!((app.tabs.len(), app.closed.len()), (0, 0));
        let machine = MachineMirrors::machine(cx, host).unwrap();
        let known = &machine.workspaces.iter().find(|w| w.id == ws).unwrap().tabs;
        assert_eq!(known.last(), Some(&closed));
        let known = machine.workspaces.iter().find(|w| w.id == ws).unwrap();
        assert_eq!(known.active_tab, Some(closed.id), "as over there");
    });
    far.assert_only_attached();

    far.app.update_in(&mut far.vcx, |app, window, cx| {
        app.switch_workspace(Some(from), window, cx)
    });
    far.until("whoever goes back finds it", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let said: Vec<_> = slots.map(|s| describe(&s, cx)).collect();
        said == ["12: ready", "9000: ready", "11: ssh not running"]
    });
    assert_eq!(far.daemon.dialled(), [""; 0]);
}

/// The window can be back by then, or another one can be there.
#[gpui::test]
fn a_tab_that_goes_back_to_its_workspace_is_shown_there(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], one_open_and_one_closed);
    far.settle();
    let (ws, now) = (far.machine_ws, crate::ui::home::now_secs());
    let (reopened, _) = far.store.tab_reopen(ws, None, now, None).unwrap();
    let (host, here) = (
        far.host,
        far.app.read_with(&far.vcx, |app, _| app.workspace),
    );
    far.vcx.cx.update(|cx| {
        let client = tree_sync::control_for(cx, host).unwrap();
        tree_sync::put_back_on_machine(cx, client, host, (here, ws), reopened.unwrap());
    });
    far.until("it is on screen", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        let said: Vec<_> = slots.map(|s| describe(&s, cx)).collect();
        said == ["12: ready", "10: ready", "11: ready"]
    });
    far.assert_only_attached();
}

/// The window reads the workspace again for it, and has something to tell the
/// machine first.
#[gpui::test(iterations = 10)]
fn a_tab_that_goes_back_takes_no_change_with_it(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], one_open_and_one_closed);
    far.settle();
    let (ws, now) = (far.machine_ws, crate::ui::home::now_secs());
    let (reopened, _) = far.store.tab_reopen(ws, None, now, None).unwrap();
    let host = far.host;
    far.app.update_in(&mut far.vcx, |app, _, cx| {
        for name in ["one", "two"] {
            app.tabs[0].name = Some(name.into());
            app.save_session(cx);
        }
        let client = tree_sync::control_for(cx, host).unwrap();
        tree_sync::put_back_on_machine(cx, client, host, (app.workspace, ws), reopened.unwrap());
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while far.app.read_with(&far.vcx, |app, _| app.tabs.len()) < 2 {
        assert!(Instant::now() < deadline, "{}", far.state());
        far.vcx
            .background_executor
            .advance_clock(Duration::from_millis(50));
        far.vcx.run_until_parked();
    }
    far.settle();
    assert_eq!(far.tree()[0].name.as_deref(), Some("two"));
    let name = |app: &Tty7App| app.tabs[0].name.clone();
    let shown = far.app.read_with(&far.vcx, |app, _| name(app));
    assert_eq!(shown.as_deref(), Some("two"));
}

/// What the next workspace has closed is no answer to what was asked in this one.
#[gpui::test]
fn a_reopen_answered_with_nothing_reopens_nothing_elsewhere(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    far.settle();
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        let mut st = tab_to_session(&app.tabs[0], cx);
        st.tree_id = None;
        app.reopen_closed_tab(window, cx);
        app.switch_workspace(None, window, cx);
        app.remember_closed_here(st);
    });
    far.vcx.run_until_parked();
    far.app.read_with(&far.vcx, |app, _| {
        assert_eq!((app.tabs.len(), app.closed.len()), (0, 1));
    });
    far.assert_only_attached();
}

#[gpui::test]
fn a_sleeping_one_is_not_connected_by_a_wake_from_here(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[DB], |store, ws| {
        split_and_ssh_tab(store, ws);
        let tabs = store.workspace(ws).unwrap().tabs;
        store
            .tab_set_hibernated(ws, tabs[0].id, true, None)
            .unwrap();
        store
            .workspace_set_active_tab(ws, tabs[1].id, None)
            .unwrap();
    });
    let before = far.tree();
    far.app.update_in(&mut far.vcx, |app, _, cx| {
        assert!(app.tabs[0].is_asleep());
        let (desired, _, held) = tree_sync::desired_tabs(app, cx);
        assert_eq!((desired.len(), held.len()), (2, 0), "it is spoken for");
        assert!(
            matches!(desired[0].root, tree_sync::DesiredNode::Split { .. }),
            "with both its panes"
        );
        app.save_session(cx)
    });
    far.settle();
    assert_eq!(
        far.tree(),
        before,
        "asleep it is in the layout all the same"
    );

    far.app.update_in(&mut far.vcx, |app, window, cx| {
        assert!(app.wake_tab(0, window, cx));
    });
    far.until("the shell is back, the other says why not", |app, cx| {
        let said: Vec<_> = app.tabs[0]
            .pane
            .leaves()
            .iter()
            .map(|s| describe(s, cx))
            .collect();
        said[0].ends_with("ready") && said[1] == "11: ssh not running"
    });
    far.settle();
    assert_eq!(far.daemon.started(), 1, "the shell alone is started again");
    assert_eq!(far.daemon.dialled(), [""; 0]);
    assert!(!far.tree()[0].hibernated);
    assert!(far.tree()[0].root.contains(WEB));
    assert_eq!(far.recorded(WEB).as_deref(), Some("web.example.com"));
}

/// Its session over, the pane stays and says who can connect it again. A
/// login question reaches such an end from here: it is let go of, not answered.
#[gpui::test]
fn one_whose_session_ends_stays_in_the_layout(cx: &mut TestAppContext) {
    const LEFT: u64 = 13;
    let daemon = FakeDaemon::running(&[SHELL, WEB, DB, LEFT]);
    daemon.says(WEB, connected_to("web.example.com"));
    daemon.says(DB, over("db.example.com", "authentication cancelled"));
    let mut left = connected_to("mail.example.com");
    left.push(DaemonMsg::Exited { code: Some(0) });
    daemon.says(LEFT, left);
    let mut far = Far::open_on(cx, daemon, |store, ws| {
        split_and_ssh_tab(store, ws);
        let mail = ssh(LEFT, spec("mail.example.com"));
        store.tab_create(ws, None, mail, None, None).unwrap();
    });
    let before = far.tree();
    far.until("both are over", |app, cx| {
        let views = app.tabs[1..].iter().flat_map(|tab| tab.pane.terminals());
        views
            .filter(|v| v.read(cx).ssh_ended_on_its_machine())
            .count()
            == 2
    });
    far.vcx.run_until_parked();
    far.settle();
    assert_eq!(far.slot_state(1), ["12: ready"]);
    assert_eq!(far.slot_state(2), ["13: ready"]);
    assert_eq!(far.tree(), before);
    let [ended, left, live] = [DB, LEFT, WEB].map(|pane| far.view(pane));
    far.app.update_in(&mut far.vcx, |app, _, cx| {
        for over in [ended, left] {
            assert!(app.render_ssh_status_strip(&over, cx).is_some());
        }
        assert!(app.render_ssh_status_strip(&live, cx).is_none());
        for tab in &app.tabs[1..] {
            assert_eq!(app.tab_ssh_dot(tab, cx), Some(0xEF4444));
        }
    });
    far.assert_only_attached();
}

/// A wake from here could not connect them again.
#[gpui::test]
fn a_tab_with_one_is_not_put_to_sleep_from_here(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB, 13], |store, ws| {
        split_and_ssh_tab(store, ws);
        store
            .tab_create(ws, None, PaneSeed::bare(13), None, None)
            .unwrap();
    });
    far.until("all are up", |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        slots.filter(|s| describe(s, cx).ends_with("ready")).count() == 4
            && [(0, 1), (1, 0)].iter().all(|&(tab, leaf)| {
                let views = app.tabs[tab].pane.terminals();
                views[leaf].read(cx).is_ssh_of_its_machine()
            })
    });
    far.app.read_with(&far.vcx, |app, cx| {
        let can: Vec<_> = (0..3).map(|tab| app.can_hibernate_tab(tab, cx)).collect();
        assert_eq!(can, [false, false, true]);
    });
}

/// The layout says what they are. The machine can take its time to say it too:
/// nothing is done with one in between that is only for a shell.
#[gpui::test]
fn one_is_known_from_the_layout_before_its_machine_says_so(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB, DB, 13]);
    for (pane, host) in [(WEB, "web.example.com"), (DB, "db.example.com")] {
        daemon.says(pane, connected_to(host));
        daemon.is_silent_on(pane);
    }
    let mut far = Far::open_on(cx, daemon, |store, ws| {
        split_and_ssh_tab(store, ws);
        let shell = PaneSeed::bare(13);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    far.until("all are up", |app, _| {
        let views = app.tabs.iter().map(|tab| tab.pane.terminals().len());
        views.sum::<usize>() == 4
    });
    let theirs = [WEB, DB].map(|pane| far.view(pane));
    let said = |cx: &gpui::App| theirs.iter().all(|v| v.read(cx).remote_context().is_some());
    let checked = |app: &Tty7App, cx: &gpui::App| {
        assert!(theirs.iter().all(|v| v.read(cx).is_ssh_of_its_machine()));
        let can: Vec<_> = (0..3).map(|tab| app.can_hibernate_tab(tab, cx)).collect();
        assert_eq!(can, [false, false, true]);
        match tab_to_session(&app.tabs[1], cx).pane {
            SessionPane::Leaf { ssh, .. } => assert_eq!(ssh, Some(SshPane::Theirs)),
            split => panic!("{split:?}"),
        }
    };
    far.app.read_with(&far.vcx, |app, cx| {
        assert!(!said(cx));
        checked(app, cx);
    });
    far.daemon.speaks_of(WEB);
    far.daemon.speaks_of(DB);
    far.until("their machine has said it", |_, cx| said(cx));
    far.app.read_with(&far.vcx, checked);
}

/// A tab made elsewhere comes without a word on what its pane is. It is taken
/// for one of these until its machine has said, or has gone past it.
#[gpui::test]
fn one_nobody_has_named_may_be_one_until_its_machine_says(cx: &mut TestAppContext) {
    const IN_A_DIRECTORY: u64 = 21;
    const PRINTS: u64 = 22;
    const NEW: [u64; 3] = [DB, IN_A_DIRECTORY, PRINTS];
    let mut far = Far::open(cx, &[SHELL, DB, IN_A_DIRECTORY, PRINTS], |store, ws| {
        let shell = PaneSeed::bare(SHELL);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    let shell = |said| vec![said];
    far.daemon
        .says(IN_A_DIRECTORY, shell(DaemonMsg::Cwd("/srv".into())));
    far.daemon
        .says(PRINTS, shell(DaemonMsg::Output(b"$ ".to_vec())));
    NEW.iter().for_each(|pane| far.daemon.is_silent_on(*pane));
    far.changes(|store, ws| {
        for pane in NEW {
            let seed = match pane {
                DB => ssh(DB, spec("db.example.com")),
                _ => PaneSeed::bare(pane),
            };
            store.tab_create(ws, None, seed, None, None).unwrap();
        }
    });
    far.until("all are up", |app, _| {
        app.tabs.iter().all(|tab| !tab.pane.terminals().is_empty())
    });
    // Whatever the window tells the machine, it makes up records for what the
    // mirror has none of.
    let open_another = |far: &mut Far| {
        far.app.update_in(&mut far.vcx, |app, window, cx| {
            app.active = 0;
            app.new_tab(window, cx);
        });
        far.until("the new tab is up", |app, _| {
            app.tabs.iter().all(|tab| !tab.pane.terminals().is_empty())
        });
        far.settle();
    };
    let host = far.host;
    let can_and_known = |app: &Tty7App, cx: &gpui::App| {
        NEW.map(|pane| {
            let numbers = |tab: &Tab| tab.pane.terminals()[0].read(cx).pane_id;
            let tab = app.tabs.iter().position(|tab| numbers(tab) == pane);
            let known = MachineMirrors::pane_is_ssh(cx, host, pane);
            (app.can_hibernate_tab(tab.unwrap(), cx), known)
        })
    };
    open_another(&mut far);
    let seen = far.app.read_with(&far.vcx, can_and_known);
    assert_eq!(seen, [(false, None); 3]);

    NEW.iter().for_each(|pane| far.daemon.speaks_of(*pane));
    far.until("the shells are known for what they are", |app, cx| {
        can_and_known(app, cx).map(|(can, _)| can) == [false, true, true]
    });
    open_another(&mut far);
    let shell = (true, Some(false));
    let seen = far.app.read_with(&far.vcx, can_and_known);
    assert_eq!(seen, [(false, None), shell, shell]);
    assert_eq!(far.recorded(DB).as_deref(), Some("db.example.com"));
}

/// This computer's way to the machine ends there, so the files it could show for
/// such a pane are the machine's and not the host's.
#[gpui::test]
fn no_files_are_offered_for_one(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    far.until("it is up", |app, cx| {
        let views = app.tabs[1].pane.terminals();
        views.iter().any(|v| v.read(cx).is_ssh_of_its_machine())
    });
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        app.active = 1;
        assert_eq!(app.remote_files_host(window, cx), None);
        assert!(!app.panel_search_ssh_pane(window, cx), "nor pointed to");
    });
}

/// The workspace's forwards lead to its machine. Next to the ports of such a
/// pane they would pass for ways to its host.
#[gpui::test]
fn no_forwards_are_offered_for_one(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], |store, ws| {
        for pane in [PaneSeed::bare(SHELL), ssh(DB, spec("db.example.com"))] {
            store.tab_create(ws, None, pane, None, None).unwrap();
        }
    });
    far.until("both are up", |app, cx| {
        let views = |tab: usize| app.tabs[tab].pane.terminals();
        views(0).len() == 1 && views(1).iter().any(|v| v.read(cx).is_ssh_of_its_machine())
    });
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        for (tab, pane, theirs) in [(0, SHELL, false), (1, DB, true)] {
            app.active = tab;
            app.loopback_panel.managed = vec![forward_of(pane, &ForwardRule::default())];
            let ctx = app.pane_forward_ctx(window, cx).unwrap();
            assert_eq!(ctx.pane_id, pane);
            assert_eq!(ctx.route.is_none(), theirs);
            assert_eq!(app.forward_rows(pane, cx).is_empty(), theirs);
        }
    });
}

/// What the user connects from here in such a window is this computer's: it
/// comes back by being connected again, and the machine never hears of it.
#[gpui::test]
fn one_connected_from_here_in_the_same_window_stays_this_computers(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    far.until("the split is up", |app, _| {
        app.tabs[0].pane.terminals().len() == 2
    });
    let before = far.tree();
    let mine = save_host(&mut far, "mine");
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        app.active = 0;
        app.focus_active(window, cx);
        app.connect_ssh_profile_at(mine, SpawnWhere::Split, window, cx);
        app.connect_ssh_profile_at(mine, SpawnWhere::NewTab, window, cx);
    });
    let own = |app: &Tty7App, cx: &gpui::App| {
        let views = app.tabs.iter().flat_map(|tab| tab.pane.terminals());
        views.filter(|v| v.read(cx).ssh_spec().is_some()).count()
    };
    far.until("both are up", |app, cx| own(app, cx) == 2);
    far.settle();
    assert_eq!(far.daemon.dialled(), ["mine.example.com"; 2]);
    assert_eq!(far.tree(), before, "the machine is told of neither");

    far.app.read_with(&far.vcx, |app, cx| {
        let alone = app.tabs.iter().position(|tab| own_leaf(tab, cx)).unwrap();
        assert!(
            !app.can_hibernate_tab(alone, cx),
            "nothing there could stop it"
        );
    });

    // The machine changes the tab under it.
    far.daemon.run(14, std::path::Path::new("/"));
    far.changes(|store, ws| {
        store
            .pane_split(
                ws,
                WEB,
                Axis::Vertical,
                0.5,
                PaneSeed::bare(14),
                false,
                None,
            )
            .unwrap();
    });
    far.until("the new pane is up", |app, _| {
        let tab = &app.tabs[0].pane;
        tab.terminals().len() == 4 && tab.leaves().len() == 4
    });
    far.settle();
    assert_eq!(far.tree()[0].root.pane_ids(), [SHELL, WEB, 14]);

    // Closed and reopened, its tab is connected again, from here.
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        let at = app
            .tabs
            .iter()
            .position(|tab| tab.pane.leaves().len() == 1 && own_leaf(tab, cx))
            .unwrap();
        let closed = tab_to_session(&app.tabs[at], cx);
        assert!(matches!(
            &closed.pane,
            SessionPane::Leaf { ssh: Some(SshPane::Ours(spec)), .. }
                if spec.host == "mine.example.com"
        ));
        app.close_tab_inner(at, true, window, cx);
        app.reopen_closed_here(window, cx);
    });
    far.until("both are up again", |app, cx| own(app, cx) == 2);
    far.settle();
    assert_eq!(far.daemon.dialled(), ["mine.example.com"; 3]);
    let ids: Vec<_> = far.tree().iter().map(|tab| tab.id).collect();
    assert_eq!(ids, before.iter().map(|tab| tab.id).collect::<Vec<_>>());
    assert!(far.store.machine().panes.iter().all(|p| {
        p.ssh_spec
            .as_ref()
            .is_none_or(|s| s.host != "mine.example.com")
    }));
}

/// One that cannot be connected again says so in its place, and stays this
/// computer's: what is done with the machine's panes is not done with it.
#[gpui::test]
fn one_connected_from_here_that_cannot_be_again_says_so(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    let before = far.tree();
    connect_one_from_here(&mut far);
    far.daemon.refuse_to_dial(true);
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        let at = app.tabs.iter().position(|tab| own_leaf(tab, cx)).unwrap();
        app.close_tab_inner(at, true, window, cx);
        app.reopen_closed_here(window, cx);
    });
    let shows = |far: &Far| {
        far.app.read_with(&far.vcx, |app, cx| {
            let slots = app.tabs.iter().map(|tab| tab.pane.leaves());
            let said = slots.map(|slots| slots.iter().map(|s| describe(s, cx)).collect());
            said.collect::<Vec<Vec<_>>>()
        })
    };
    let waiting = "0: failed: daemon refused SpawnNativeSsh: native ssh spawn failed";
    assert!(
        shows(&far).contains(&vec![waiting.into()]),
        "{:?}",
        shows(&far)
    );
    assert_eq!(far.daemon.started(), 1, "no shell, there or here");
    far.settle();
    assert_eq!(far.tree(), before, "the machine is told of nothing");
    // What it is told of the rest it still is.
    for tab in [1, 0] {
        let id = far.tree()[tab].id;
        far.app.update_in(&mut far.vcx, |app, window, cx| {
            let at = app.tabs.iter().position(|t| t.tree_id.get() == id);
            app.activate(at.unwrap(), window, cx);
        });
        far.settle();
        let ws = far.store.workspace(far.machine_ws).unwrap();
        assert_eq!(ws.active_tab, Some(id));
    }

    // Beside panes of the machine's.
    let slot = far.app.update_in(&mut far.vcx, |app, _, cx| {
        let is_waiting = |tab: &Tab| describe(&tab.pane.leaves()[0], cx) == waiting;
        let at = app.tabs.iter().position(is_waiting).unwrap();
        let slot = app.tabs.remove(at).pane.leaves().remove(0);
        let first = std::mem::replace(&mut app.tabs[0].pane, Pane::Empty);
        let slot_too = Pane::leaf(slot.clone());
        app.tabs[0].pane = Pane::split_node(gpui::Axis::Vertical, 0.5, first, slot_too);
        app.active = 0;
        app.save_session(cx);
        slot
    });
    far.settle();
    assert_eq!(far.tree(), before);
    far.daemon.run(14, std::path::Path::new("/"));
    far.changes(|store, ws| {
        let more = PaneSeed::bare(14);
        store
            .pane_split(ws, WEB, Axis::Vertical, 0.5, more, false, None)
            .unwrap();
    });
    let whole = ["10: ready", "11: ready", "14: ready", waiting];
    far.until("the new pane is up", |app, cx| {
        let slots = app.tabs[0].pane.leaves();
        slots.iter().map(|s| describe(s, cx)).eq(whole)
    });

    // The window is drawn from the machine's account of it again.
    let ws = far.app.read_with(&far.vcx, |app, _| app.workspace);
    far.vcx
        .cx
        .update(|cx| tree_sync::resync_window_from_tree(cx, ws));
    far.vcx.run_until_parked();
    far.until("it is drawn again", |app, cx| {
        let slots = app.tabs[0].pane.leaves();
        slots.iter().map(|s| describe(s, cx)).eq(whole)
    });

    // Its tab closed over there, and the machine let go of.
    far.changes(|store, ws| {
        let first = store.workspace(ws).unwrap().tabs[0].id;
        store.tab_close(ws, first, None).unwrap();
    });
    assert_eq!(shows(&far), [[waiting], ["12: ready"]]);
    let host = far.host;
    far.vcx.cx.update(|cx| RemoteLinks::disconnect(cx, host));
    assert_eq!(shows(&far)[0], [waiting]);

    far.daemon.refuse_to_dial(false);
    let PaneSlot::Connecting(slot) = slot else {
        panic!("it is waiting");
    };
    far.vcx
        .update(|_, cx| slot.update(cx, |p, cx| p.start_over(cx)));
    far.vcx.run_until_parked();
    far.app.read_with(&far.vcx, |app, cx| {
        assert_eq!(app.tabs[0].pane.terminals().len(), 1);
        assert!(own_leaf(&app.tabs[0], cx));
    });
    assert_eq!(far.daemon.dialled(), ["mine.example.com"; 3]);
    assert_eq!(far.daemon.started(), 2);
}

fn own_leaf(tab: &Tab, cx: &gpui::App) -> bool {
    let views = tab.pane.terminals();
    views.iter().all(|v| v.read(cx).ssh_spec().is_some())
}

/// The number of the pane of one SSH tab connected from here, beside the
/// machine's three.
fn connect_one_from_here(far: &mut Far) -> u64 {
    far.until("the machine's are up", |app, cx| {
        let views = app.tabs.iter().flat_map(|tab| tab.pane.terminals());
        let numbers = views.map(|v| (v.read(cx).pane_id, v.read(cx).is_ssh_of_its_machine()));
        numbers.collect::<Vec<_>>() == [(SHELL, false), (WEB, true), (DB, true)]
    });
    let mine = save_host(far, "mine");
    far.app.update_in(&mut far.vcx, |app, window, cx| {
        app.connect_ssh_profile_at(mine, SpawnWhere::NewTab, window, cx)
    });
    let of_ours = |app: &Tty7App, cx: &gpui::App| {
        let tab = app.tabs.iter().find(|tab| own_leaf(tab, cx))?;
        Some(tab.pane.terminals()[0].read(cx).pane_id)
    };
    far.until("the one from here is up", |app, cx| {
        of_ours(app, cx).is_some()
    });
    far.settle();
    far.app
        .read_with(&far.vcx, |app, cx| of_ours(app, cx).unwrap())
}

/// A disconnect is from the machine, and its SSH panes are the machine's as much
/// as its shells are. What this computer is connected to itself is not.
#[gpui::test]
fn a_disconnect_lets_go_of_them_and_of_none_connected_from_here(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    let ours = connect_one_from_here(&mut far);
    let let_go = |far: &Far| {
        let panes = [SHELL, WEB, DB, ours].map(|pane| far.view(pane));
        far.app.read_with(&far.vcx, |_, cx| {
            panes.map(|v| (v.read(cx).terminal.exited, v.read(cx).wants_relink()))
        })
    };
    assert_eq!(let_go(&far), [(false, false); 4]);

    let host = far.host;
    far.vcx.cx.update(|cx| RemoteLinks::disconnect(cx, host));
    far.vcx.run_until_parked();
    let (gone, kept) = ((true, true), (false, false));
    assert_eq!(let_go(&far), [gone, gone, gone, kept]);
    assert_eq!(far.daemon.dialled(), ["mine.example.com"]);
    far.assert_ended_none();
}

/// Once the machine is let go of nobody can say what runs in its panes. This
/// computer's daemon would answer for others of the same numbers.
#[gpui::test]
fn what_runs_on_a_machine_out_of_reach_is_not_asked_of_this_computer(cx: &mut TestAppContext) {
    let mut far = Far::open(cx, &[SHELL], |store, ws| {
        let shell = PaneSeed::bare(SHELL);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    far.until("the shell is up", |app, _| {
        !app.tabs[0].pane.terminals().is_empty()
    });
    let look = |far: &mut Far| {
        far.app.update_in(&mut far.vcx, |app, window, cx| {
            app.right_panel_visible = true;
            app.right_panel_tab = crate::core::config::RightPanelTab::Info;
            app.sync_port_watch(window, cx);
        });
        far.vcx.executor().advance_clock(Duration::from_secs(10));
        far.vcx.run_until_parked();
        far.app.read_with(&far.vcx, |app, _| {
            assert_eq!(app.right_panel.procs_pane, Some(SHELL));
            app.right_panel.procs_unsupported
        })
    };
    assert!(!look(&mut far), "the machine says");
    let host = far.host;
    far.vcx.cx.update(|cx| RemoteLinks::disconnect(cx, host));
    assert!(look(&mut far), "nobody can");
    assert_eq!(far.daemon.procs_asked(), [0_u64; 0]);
}

/// The machine ends the SSH panes of a workspace that is stopped or deleted along
/// with its shells, and the question counts them as those. One connected from
/// here is named instead, as in `ssh_leave`.
fn ending_the_workspace(
    cx: &mut TestAppContext,
    verb: &str,
    ask: fn(&mut gpui::App, &mut gpui::Window, WorkspaceId),
) {
    let mut far = Far::open(cx, &[SHELL, WEB, DB], split_and_ssh_tab);
    let ours = connect_one_from_here(&mut far);
    far.vcx.update(|window, cx| {
        let here = far.app.read(cx).workspace;
        ask(cx, window, here)
    });
    far.vcx.run_until_parked();
    let (_, said) = far.vcx.cx.pending_prompt().expect("it asks first");
    assert!(said.contains("3 running shells"), "{said}");
    assert!(said.contains("also ends 1 SSH session"), "{said}");
    assert!(said.contains("mine.example.com"), "{said}");
    assert!(!said.contains("web.example.com"), "{said}");
    far.vcx.cx.simulate_prompt_answer(verb);
    let killed = |far: &Far| {
        let mut killed = far.daemon.killed();
        killed.sort_unstable();
        killed
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while killed(&far) != [SHELL, WEB, DB, ours] {
        assert!(Instant::now() < deadline, "{:?}", far.daemon.killed());
        far.vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(far.daemon.dialled(), ["mine.example.com"]);
}

#[gpui::test]
fn stopping_the_workspace_ends_them_on_the_machine(cx: &mut TestAppContext) {
    ending_the_workspace(cx, "Stop", crate::ui::windows::confirm_and_stop);
}

#[gpui::test]
fn deleting_the_workspace_ends_them_on_the_machine(cx: &mut TestAppContext) {
    ending_the_workspace(cx, "Delete", crate::ui::windows::confirm_and_delete);
}

/// This computer's own layout is another matter: it made those connections, and
/// makes them again.
#[gpui::test]
fn this_computers_own_layout_is_connected_again_from_here(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[]);
    let (app, mut vcx) = harness(cx);
    let dir = tempfile::tempdir().unwrap();
    let store = MachineStore::open(dir.path().join("machine.json"));
    let ws = store.workspace_create(None, None, None).unwrap().id;
    split_and_ssh_tab(&store, ws);
    let tree = store.machine();
    let layout = tree_sync::session_from_tree(HostId::LOCAL, &tree.workspaces[0], &tree.panes);
    app.update_in(&mut vcx, |app, window, cx| {
        app.adopt_workspace(WorkspaceId::new(), layout, window, cx)
    });
    let mut dialled = daemon.dialled();
    dialled.sort();
    assert_eq!(dialled, ["db.example.com", "web.example.com"]);
    app.read_with(&vcx, |app, cx| {
        for tab in &app.tabs {
            let views = tab.pane.terminals();
            assert_eq!(views.len(), tab.pane.leaves().len());
            assert!(views.last().unwrap().read(cx).ssh_spec().is_some());
        }
    });
}

/// The two daemons number their panes each on its own.
#[gpui::test]
fn a_pane_is_not_taken_for_the_other_daemons_of_the_same_number(cx: &mut TestAppContext) {
    let (app, mut vcx) = harness(cx);
    let mut rule = ForwardRule::default();
    rule.bind.port = 8080;
    let forward = forward_of(5, &rule);
    let mut mine = SshProfile::new("mine");
    mine.forwards = vec![rule];
    let id = mine.id;
    let workspace = WorkspaceId::new();
    let remote = crate::terminal::PaneWorkspace {
        workspace,
        target: RemoteTarget::direct("me", "dev.example.com", 22),
        spec: Ok(spec("dev.example.com")),
        label: None,
        resize_echo: false,
        size_lease: false,
    };
    let _streams = app.update_in(&mut vcx, |app, window, cx| {
        cx.global_mut::<Config>().ssh_profiles = vec![mine];
        let (theirs, a) = crate::terminal::view::quiet_test_pane(5, window, cx);
        theirs.update(cx, |view, _| view.set_workspace(Some(remote)));
        let (ours, b) = crate::terminal::view::quiet_test_ssh_pane_of(5, Some(id), window, cx);
        for view in [theirs, ours] {
            app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(view))));
        }
        (a, b)
    });
    app.update(&mut vcx, |app, cx| {
        let ours = app.tabs[1].pane.terminals().remove(0);
        let of_ours = ForwardOwnerKey::Pane(ours.read(cx).local_pane().key());
        let mut switched = |app: &mut Tty7App| {
            app.loopback_panel.managed = vec![forward.clone()];
            app.set_managed_forward_enabled(5, 1, false, cx);
            let of = app.forward_route(5, cx).owner_key();
            assert!(app.loopback_panel.requests.any_out(of), "asked of its own");
            match &app.loopback_panel.requests.about(of, 1).unwrap().wanted {
                Wanted::Enabled { profile, .. } => (of, *profile),
                other => panic!("{other:?}"),
            }
        };
        app.active = 0;
        let of_the_machine = ForwardOwnerKey::Workspace(workspace);
        assert_eq!(
            switched(app),
            (of_the_machine, None),
            "on no host saved here"
        );

        app.active = 1;
        app.loopback_panel.requests = Default::default();
        assert_eq!(switched(app), (of_ours, Some(id)));

        // Side by side in one tab, it is the one in front of the two.
        let theirs = app.tabs[0].pane.terminals().remove(0);
        for (in_front, owner) in [(&theirs, of_the_machine), (&ours, of_ours)] {
            let [a, b] = [&ours, &theirs].map(|view| Pane::leaf(PaneSlot::Ready(view.clone())));
            let mut tab = Tab::new(Pane::split_node(gpui::Axis::Horizontal, 0.5, a, b));
            tab.last_focused = Some(in_front.entity_id());
            app.tabs = vec![tab];
            app.active = 0;
            assert_eq!(app.forward_route(5, cx).owner_key(), owner);
        }
    });
}

#[test]
fn a_layout_read_off_a_machine_names_no_host_of_its_ssh_panes() {
    let tab = TreeTab::leaf(DB);
    let mut record = PaneSeed::bare(DB).into_record(false);
    record.ssh_spec = Some(spec("db.example.com"));
    let reopened = tty7_core::core::machine::ReopenedTab {
        tab,
        panes: vec![record],
        closed_at: 0,
    };
    let ssh_of = |host| match tree_sync::session_tab_from_reopened(host, &reopened).pane {
        SessionPane::Leaf { ssh, .. } => ssh,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        ssh_of(HostId::LOCAL),
        Some(SshPane::Ours(spec("db.example.com")))
    );
    let another = RemoteTarget::direct("me", "dev.example.com", 22).host_id();
    assert_eq!(ssh_of(another), Some(SshPane::Theirs));
}
