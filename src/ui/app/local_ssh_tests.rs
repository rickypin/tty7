//! A window of this computer whose layout holds SSH panes, which this computer
//! connects itself. One that is over is connected again; while it cannot be,
//! its place says so. A shell there would be taken for the host.
//!
//! The tree is a real [`MachineStore`] behind a real control link. The panes are
//! played by [`FakeDaemon`].

use super::test_window::harness;
use super::unplaced_pane_gpui_tests::FakeDaemon;
use super::{Tty7App, spawn_probe};
use crate::core::session::{WindowView, WindowViews, WorkspaceId, WorkspaceStore};
use crate::daemon::protocol::{DaemonMsg, NativeSshSpec};
use crate::ui::host_registry::HostId;
use crate::ui::pane::PaneSlot;
use crate::ui::pending_pane::{PendingPane, PendingState};
use crate::ui::tree_sync;
use gpui::{Entity, TestAppContext, VisualTestContext};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tty7_core::core::machine::{Axis, LayoutDelta, MachineStore, PaneSeed, Subscription};
use tty7_core::daemon::control::{ControlClient, ControlHello};
use tty7_core::host::local::LocalHost;
use tty7_core::host::server::{PaneDirectory, Services, serve_with};

const SHELL: u64 = 10;
const WEB: u64 = 11;

fn on_web() -> Box<NativeSshSpec> {
    serde_json::from_str(r#"{"host":"web.example.com","port":22,"user":"me","auth_mode":"agent"}"#)
        .map(Box::new)
        .unwrap()
}

fn web_seed() -> PaneSeed {
    PaneSeed {
        ssh_spec: Some(on_web()),
        cwd: Some("/srv/www".into()),
        ..PaneSeed::bare(WEB)
    }
}

/// A tab that is an SSH pane on `web`.
fn web_alone(store: &MachineStore, ws: WorkspaceId) {
    store.tab_create(ws, None, web_seed(), None, None).unwrap();
}

/// A shell with it beside.
fn web_beside_a_shell(store: &MachineStore, ws: WorkspaceId) {
    let shell = PaneSeed::bare(SHELL);
    store.tab_create(ws, None, shell, None, None).unwrap();
    store
        .pane_split(ws, SHELL, Axis::Horizontal, 0.5, web_seed(), false, None)
        .unwrap();
}

struct Here {
    daemon: FakeDaemon,
    store: Arc<MachineStore>,
    ws: WorkspaceId,
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    changes: Arc<Mutex<Vec<LayoutDelta>>>,
    _changes: Subscription,
    _dir: tempfile::TempDir,
}

impl Here {
    /// `tree` fills in the workspace before the window opens on it.
    fn open(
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
        let ws = store.workspace_create(None, None, None).unwrap().id;
        tree(&store, ws);
        let changes = Arc::new(Mutex::new(Vec::new()));
        let heard = changes.clone();
        let _changes = store.subscribe(Arc::new(move |_, delta| {
            heard.lock().unwrap().push(delta.clone());
        }));
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut services = Services::with_machine(store.clone());
        services.panes = panes;
        std::thread::spawn(move || {
            let _ = serve_with(server, LocalHost::new(), services);
        });
        let hello = ControlHello::gui("tok", "test");
        let client = ControlClient::over_unix(client, &hello, Box::new(|_| {})).unwrap();

        let (app, mut vcx) = harness(cx);
        app.update_in(&mut vcx, |app, window, cx| {
            crate::ui::windows::WindowRegistry::init(cx);
            let view = WindowView {
                id: ws,
                ..WindowView::default()
            };
            WorkspaceStore::install_for_test(
                cx,
                WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            crate::ui::local_link::LocalLink::set_client_for_test(cx, Arc::new(client));
            app.workspace = ws;
            let (handle, this) = (window.window_handle(), cx.weak_entity());
            crate::ui::windows::WindowRegistry::register(cx, ws, handle, this);
        });
        spawn_probe::take();
        vcx.update(|_, cx| tree_sync::hydrate_window_from_tree(cx, ws));
        let mut here = Here {
            daemon,
            store,
            ws,
            app,
            vcx,
            changes,
            _changes,
            _dir: dir,
        };
        let tabs = here.store.workspace(ws).unwrap().tabs.len();
        here.until("the layout is up", |app, _| app.tabs.len() == tabs);
        here.settle();
        here
    }

    fn until(&mut self, what: &str, done: impl Fn(&Tty7App, &gpui::App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.vcx.run_until_parked();
            if self.app.read_with(&self.vcx, |app, cx| done(app, cx)) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {:?}", self.shows());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything the window has told the machine so far has been answered.
    fn settle(&mut self) {
        self.until("the machine is told", |app, cx| {
            tree_sync::tree_ops_settled(cx, app.workspace)
        });
    }

    /// What is in each place of each tab.
    fn shows(&self) -> Vec<Vec<String>> {
        self.app.read_with(&self.vcx, |app, cx| {
            let tabs = app.tabs.iter().map(|tab| tab.pane.leaves());
            tabs.map(|slots| slots.iter().map(|slot| what_is_in(slot, cx)).collect())
                .collect()
        })
    }

    /// The host the machine's record has `pane` down as connected to, and where.
    fn recorded(&self, pane: u64) -> Option<(String, Option<String>)> {
        let record = self.store.pane(pane)?;
        Some((record.ssh_spec?.host, record.cwd))
    }

    fn panes_in_the_tree(&self) -> Vec<Vec<u64>> {
        let tabs = self.store.workspace(self.ws).unwrap().tabs;
        tabs.iter().map(|tab| tab.root.pane_ids()).collect()
    }

    /// Another client changes the layout, and the window hears of it.
    fn changes(&mut self, change: impl FnOnce(&MachineStore, WorkspaceId)) {
        self.changes.lock().unwrap().clear();
        change(&self.store, self.ws);
        let deltas = std::mem::take(&mut *self.changes.lock().unwrap());
        assert!(!deltas.is_empty());
        let key = self.ws.to_string();
        // Not through the window: a delta takes it itself.
        self.vcx.cx.update(|cx| {
            for delta in deltas {
                tree_sync::on_layout_delta(cx, HostId::LOCAL, &key, delta);
            }
        });
    }

    fn the_one_waiting(&self) -> Entity<PendingPane> {
        self.app.read_with(&self.vcx, |app, _| {
            let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            let mut waiting = slots.filter_map(|slot| match slot {
                PaneSlot::Connecting(pending) => Some(pending),
                PaneSlot::Ready(_) => None,
            });
            let one = waiting.next().expect("a place without a pane");
            assert!(waiting.next().is_none());
            one
        })
    }

    fn try_again(&mut self) {
        let waiting = self.the_one_waiting();
        self.vcx
            .update(|_, cx| waiting.update(cx, |p, cx| p.start_over(cx)));
        self.vcx.run_until_parked();
    }
}

/// `ssh web.example.com`, `shell`, or what is said in the place of a pane.
fn what_is_in(slot: &PaneSlot, cx: &gpui::App) -> String {
    match slot {
        PaneSlot::Ready(view) => match view.read(cx).ssh_spec() {
            Some(spec) => format!("ssh {}", spec.host),
            None => "shell".into(),
        },
        PaneSlot::Connecting(pending) => {
            let pending = pending.read(cx);
            match &pending.state {
                PendingState::Failed(_) => format!("cannot reach {}", pending.machine),
                PendingState::Connecting => format!("connecting to {}", pending.machine),
                PendingState::NotRunning { .. } => "not running".into(),
                PendingState::Disconnected => "disconnected".into(),
            }
        }
    }
}

const CONNECTED: &str = "ssh web.example.com";
const UNREACHED: &str = "cannot reach me@web.example.com";

/// The daemon will not connect to anything, and starts shells as ever.
fn daemon_that_does_not_dial(running: &[u64]) -> FakeDaemon {
    let daemon = FakeDaemon::running(running);
    daemon.refuse_to_dial(true);
    daemon
}

#[gpui::test]
fn one_that_cannot_be_connected_at_startup_says_so_in_its_place(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, daemon_that_does_not_dial(&[]), web_alone);
    assert_eq!(here.shows(), [[UNREACHED]]);
    assert_eq!(here.daemon.started(), 0, "no shell stands in for it");
    assert_eq!(here.daemon.dialled(), ["web.example.com"]);

    // What the machine knows of it is not forgotten meanwhile.
    here.settle();
    assert_eq!(here.panes_in_the_tree(), [[WEB]]);
    let host_and_place = Some(("web.example.com".into(), Some("/srv/www".into())));
    assert_eq!(here.recorded(WEB), host_and_place);

    here.try_again();
    assert_eq!(here.shows(), [[UNREACHED]]);
    assert_eq!(here.daemon.started(), 0);

    here.daemon.refuse_to_dial(false);
    here.try_again();
    assert_eq!(here.shows(), [[CONNECTED]]);
    here.settle();
    let now = here.panes_in_the_tree()[0][0];
    assert_ne!(now, WEB);
    assert_eq!(here.recorded(now).unwrap().0, "web.example.com");
}

#[gpui::test]
fn one_beside_a_shell_leaves_the_shell_where_it_is(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, daemon_that_does_not_dial(&[SHELL]), web_beside_a_shell);
    assert_eq!(here.shows(), [["shell", UNREACHED]]);
    assert_eq!(here.daemon.started(), 0);

    // The user is in the place without a pane, and stays there.
    let typing_in = |here: &mut Here| -> Vec<bool> {
        here.vcx.run_until_parked();
        here.app.update_in(&mut here.vcx, |app, window, cx| {
            let slots = app.tabs[0].pane.leaves();
            let focused = slots.iter().map(|slot| slot.contains_focused(window, cx));
            focused.collect()
        })
    };
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        let slot = app.tabs[0].pane.leaves()[1].clone();
        app.focus_leaf(&slot, window, cx);
    });
    assert_eq!(typing_in(&mut here), [false, true]);
    here.daemon.refuse_to_dial(false);
    here.try_again();
    assert_eq!(here.shows(), [["shell", CONNECTED]]);
    assert_eq!(typing_in(&mut here), [false, true]);
}

/// A daemon that was too busy to say what it runs may well run it.
#[gpui::test]
fn one_that_runs_after_all_is_attached_to_when_tried_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, daemon_that_does_not_dial(&[]), web_alone);
    assert_eq!(here.shows(), [[UNREACHED]]);
    here.daemon.run(WEB, std::path::Path::new("/"));
    here.try_again();
    assert_eq!(here.shows(), [[CONNECTED]]);
    assert_eq!(here.daemon.attached(), [WEB]);
    assert_eq!(here.daemon.dialled(), ["web.example.com"], "the first time");
    here.settle();
    assert_eq!(here.panes_in_the_tree(), [[WEB]]);
}

#[gpui::test]
fn a_shell_that_is_gone_is_started_again_all_the_same(cx: &mut TestAppContext) {
    let here = Here::open(cx, daemon_that_does_not_dial(&[]), web_beside_a_shell);
    assert_eq!(here.shows(), [["shell", UNREACHED]]);
    assert_eq!(here.daemon.started(), 1, "the shell alone");
}

/// A shell's tab, and one that is an SSH pane on `web`.
fn a_shell_and_web(store: &MachineStore, ws: WorkspaceId) {
    let shell = PaneSeed::bare(SHELL);
    let first = store.tab_create(ws, None, shell, None, None).unwrap().id;
    web_alone(store, ws);
    store.workspace_set_active_tab(ws, first, None).unwrap();
}

/// `here` has [`a_shell_and_web`] up.
fn closed_and_reopened(mut here: Here) {
    assert_eq!(here.daemon.attached(), [SHELL, WEB]);
    here.daemon.refuse_to_dial(true);
    here.daemon.end(WEB);
    // The second time there is only what stood in its place to close.
    for _ in 0..2 {
        here.app.update_in(&mut here.vcx, |app, window, cx| {
            app.close_tab_inner(1, true, window, cx)
        });
        here.settle();
        assert_eq!(here.panes_in_the_tree(), [[SHELL]]);
        here.app.update_in(&mut here.vcx, |app, window, cx| {
            app.reopen_closed_tab(window, cx)
        });
        here.until("it is back", |app, _| app.tabs.len() == 2);
        assert_eq!(here.shows(), [["shell"], [UNREACHED]]);
        here.settle();
        assert_eq!(here.panes_in_the_tree(), [[SHELL], [WEB]]);
        assert_eq!(here.recorded(WEB).unwrap().0, "web.example.com");
    }

    here.daemon.refuse_to_dial(false);
    here.try_again();
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.started(), 1, "the one connection");
}

#[gpui::test]
fn a_closed_one_that_cannot_be_connected_reopens_saying_so(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    closed_and_reopened(Here::open(cx, daemon, a_shell_and_web));
}

/// A window keeps closed tabs itself where the machine does not.
#[gpui::test]
fn so_does_one_from_the_windows_own_list(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    closed_and_reopened(Here::open_with(cx, daemon, None, a_shell_and_web));
}

/// After a restart of the app a pane that is still connected is only attached to.
/// It is an SSH pane of this computer's as much as before.
#[gpui::test]
fn one_attached_to_again_is_connected_again_when_its_tab_wakes(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB]), a_shell_and_web);
    assert_eq!(here.daemon.attached(), [SHELL, WEB]);
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        assert!(app.can_hibernate_tab(1, cx));
        app.hibernate_tab(1, window, cx);
        assert!(app.tabs[1].is_asleep());
    });
    here.settle();
    assert!(!here.daemon.runs(WEB), "the machine stopped it");
    assert_eq!(here.daemon.dialled(), [""; 0]);

    here.app
        .update_in(&mut here.vcx, |app, window, cx| app.activate(1, window, cx));
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.dialled(), ["web.example.com"]);
    here.settle();
    let now = here.panes_in_the_tree()[1][0];
    assert_eq!(here.recorded(now).unwrap().0, "web.example.com");
}

/// It can be connected again once its session is over, instead of being closed as
/// a shell is.
#[gpui::test]
fn one_attached_to_again_stays_when_its_session_ends(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    daemon.says(WEB, vec![DaemonMsg::Exited { code: None }]);
    let mut here = Here::open(cx, daemon, a_shell_and_web);
    here.app
        .update_in(&mut here.vcx, |app, window, cx| app.activate(1, window, cx));
    here.until("its session is over", |app, cx| {
        let views = app.tabs[1].pane.terminals();
        views.iter().any(|view| view.read(cx).ssh_disconnected())
    });
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        app.restart_ssh_session(window, cx)
    });
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.dialled(), ["web.example.com"]);
}

#[gpui::test]
fn one_that_cannot_be_connected_when_its_tab_wakes_says_so(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, daemon_that_does_not_dial(&[SHELL]), |store, ws| {
        a_shell_and_web(store, ws);
        let web = store.workspace(ws).unwrap().tabs[1].id;
        store.tab_set_hibernated(ws, web, true, None).unwrap();
    });
    here.app.read_with(&here.vcx, |app, _| {
        assert!(app.tabs[1].is_asleep());
    });
    here.app
        .update_in(&mut here.vcx, |app, window, cx| app.activate(1, window, cx));
    assert_eq!(here.shows(), [["shell"], [UNREACHED]]);
    assert_eq!(here.daemon.started(), 0);
    here.settle();
    assert_eq!(here.panes_in_the_tree(), [[SHELL], [WEB]]);
    assert!(here.recorded(WEB).is_some());
}

/// The window has connected one again, and before the machine knows another client
/// changes its tab, which names the one that is over. Whether the window ends up
/// on the new connection or on yet another depends on who is first.
#[gpui::test(iterations = 10)]
fn a_change_that_names_one_that_is_over_connects_it_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB]), web_beside_a_shell);
    here.daemon.end(WEB);
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        let web = app.tabs[0].pane.terminals().remove(1);
        app.respawn_native_ssh_in_place(&web, on_web(), window, cx);
    });
    here.daemon.run(12, std::path::Path::new("/"));
    here.changes(|store, ws| {
        let more = PaneSeed::bare(12);
        store
            .pane_split(ws, SHELL, Axis::Vertical, 0.5, more, false, None)
            .unwrap();
    });
    here.settle();
    assert_eq!(here.shows(), [["shell", "shell", CONNECTED]]);
    let connections = here.daemon.dialled().len();
    assert_eq!(here.daemon.started(), connections as u64, "no shell");
}

/// A tab another client opens says which panes are in it, and not what they are.
#[gpui::test]
fn one_that_is_over_in_a_tab_that_is_new_here_is_connected_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), |store, ws| {
        let shell = PaneSeed::bare(SHELL);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    here.changes(web_alone);
    here.until("it is up", |app, _| app.tabs.len() == 2);
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);

    here.daemon.refuse_to_dial(true);
    here.changes(|store, ws| {
        let again = PaneSeed {
            pane: 13,
            ..web_seed()
        };
        store.tab_create(ws, None, again, None, None).unwrap();
    });
    here.until("it is there", |app, _| app.tabs.len() == 3);
    assert_eq!(here.shows(), [["shell"], [CONNECTED], [UNREACHED]]);
    assert_eq!(here.daemon.started(), 1, "the one connection");
}

/// One that is running is attached to, and is an SSH pane here too.
#[gpui::test]
fn one_that_another_client_puts_into_a_tab_is_attached_to(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB]), |store, ws| {
        let shell = PaneSeed::bare(SHELL);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    here.changes(|store, ws| {
        store
            .pane_split(ws, SHELL, Axis::Vertical, 0.5, web_seed(), false, None)
            .unwrap();
    });
    assert_eq!(here.shows(), [["shell", CONNECTED]]);
    assert_eq!(here.daemon.attached(), [SHELL, WEB]);
    assert_eq!(here.daemon.dialled(), [""; 0]);
}

/// Shells are as they were: in a tab another client opens, one that has ended by
/// the time the window hears of it is started again.
#[gpui::test]
fn a_shell_that_is_over_in_a_tab_that_is_new_here_is_started_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), |store, ws| {
        let shell = PaneSeed::bare(SHELL);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    here.changes(|store, ws| {
        let shell = PaneSeed::bare(14);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    here.until("it is up", |app, _| app.tabs.len() == 2);
    here.settle();
    assert_eq!(here.shows(), [["shell"], ["shell"]]);
    assert_eq!((here.daemon.started(), here.daemon.dialled().len()), (1, 0));
}
