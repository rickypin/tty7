//! A window of this computer whose layout holds SSH panes, which this computer
//! connects itself. One that is over is connected again; while it cannot be,
//! its place says so. A shell there would be taken for the host.
//!
//! The tree is a real [`MachineStore`] behind a real control link. The panes are
//! played by [`FakeDaemon`].

use super::test_window::harness;
use super::unplaced_pane_gpui_tests::FakeDaemon;
use super::{Tab, Tty7App, spawn_probe};
use crate::core::session::{RemoteTarget, WindowView, WindowViews, WorkspaceId, WorkspaceStore};
use crate::daemon::protocol::{DaemonMsg, NativeSshSpec};
use crate::ui::host_registry::HostId;
use crate::ui::local_link::LocalLink;
use crate::ui::machine_mirror::MachineMirrors;
use crate::ui::pane::{Pane, PaneSlot};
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

/// A tab that is a shell.
fn a_shell(store: &MachineStore, ws: WorkspaceId) {
    let shell = PaneSeed::bare(SHELL);
    store.tab_create(ws, None, shell, None, None).unwrap();
}

/// A tab that is an SSH pane on `web`.
fn web_alone(store: &MachineStore, ws: WorkspaceId) {
    store.tab_create(ws, None, web_seed(), None, None).unwrap();
}

/// The same beside a shell that is there.
fn put_web_beside(store: &MachineStore, ws: WorkspaceId) {
    store
        .pane_split(ws, SHELL, Axis::Horizontal, 0.5, web_seed(), false, None)
        .unwrap();
}

fn web_beside_a_shell(store: &MachineStore, ws: WorkspaceId) {
    a_shell(store, ws);
    put_web_beside(store, ws);
}

struct Here {
    daemon: FakeDaemon,
    store: Arc<MachineStore>,
    ws: WorkspaceId,
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    link: Arc<ControlClient>,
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
        let link = Arc::new(client);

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
            LocalLink::set_client_for_test(cx, link.clone());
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
            link,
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

    /// There are `tabs`, and nothing is on its way in any of them.
    fn comes_to_rest(&mut self, tabs: usize) {
        self.until("it is all there", |app, cx| {
            let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            let mut waiting = slots.filter_map(|slot| match slot {
                PaneSlot::Connecting(pending) => Some(pending),
                PaneSlot::Ready(_) => None,
            });
            app.tabs.len() == tabs
                && waiting.all(|p| !matches!(p.read(cx).state, PendingState::Connecting))
        });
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
        self.hears_of(self.ws);
    }

    /// The window hears what has changed in `ws`.
    fn hears_of(&mut self, ws: WorkspaceId) {
        let deltas = std::mem::take(&mut *self.changes.lock().unwrap());
        assert!(!deltas.is_empty());
        let key = ws.to_string();
        // Not through the window: a delta takes it itself.
        self.vcx.cx.update(|cx| {
            for delta in deltas {
                tree_sync::on_layout_delta(cx, HostId::LOCAL, &key, delta);
            }
        });
    }

    /// The first place without a pane.
    fn waiting(&self) -> Entity<PendingPane> {
        let one = self.app.read_with(&self.vcx, |app, _| {
            let mut slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
            slots.find_map(|slot| match slot {
                PaneSlot::Connecting(pending) => Some(pending),
                PaneSlot::Ready(_) => None,
            })
        });
        one.expect("a place without a pane")
    }

    /// What the window does at once.
    fn press_try_again(&mut self) {
        let waiting = self.waiting();
        self.vcx
            .update(|_, cx| waiting.update(cx, |p, cx| p.start_over(cx)));
    }

    fn try_again(&mut self) {
        self.press_try_again();
        self.vcx.run_until_parked();
    }

    fn activate(&mut self, tab: usize) {
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.activate(tab, window, cx)
        });
    }

    fn open_a_tab(&mut self) {
        let slot = self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.new_tab_slot(None, None, window, cx)
        });
        assert!(slot.is_some());
    }

    fn close_tab(&mut self, tab: usize) {
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.close_tab_inner(tab, true, window, cx)
        });
    }

    fn close_the_one_waiting(&mut self) {
        let slot = PaneSlot::Connecting(self.waiting());
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.focus_leaf(&slot, window, cx);
            app.close_pane(window, cx);
        });
    }

    fn passes(&mut self, secs: u64) {
        let time = Duration::from_secs(secs);
        self.vcx.background_executor.advance_clock(time);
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
                PendingState::Failed(why) => format!("cannot reach {}: {why}", pending.machine),
                PendingState::Connecting => format!("connecting to {}", pending.machine),
                PendingState::NotRunning { .. } => "not running".into(),
                PendingState::Disconnected => "disconnected".into(),
            }
        }
    }
}

const CONNECTED: &str = "ssh web.example.com";
const UNREACHED: &str = "cannot reach me@web.example.com: \
                         daemon refused SpawnNativeSsh: native ssh spawn failed";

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
    a_shell(store, ws);
    let first = store.workspace(ws).unwrap().tabs[0].id;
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
        here.close_tab(1);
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

/// The ways a window comes to attach to one that runs, in its second tab: after a
/// restart of the app, and when another client opens the tab.
fn attached_to_web(cx: &mut TestAppContext, daemon: FakeDaemon, in_a_new_tab: bool) -> Here {
    let mut here = if in_a_new_tab {
        let mut here = Here::open(cx, daemon, a_shell);
        here.changes(web_alone);
        here
    } else {
        Here::open(cx, daemon, a_shell_and_web)
    };
    here.comes_to_rest(2);
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.attached(), [SHELL, WEB]);
    assert_eq!(here.daemon.dialled(), [""; 0]);
    here
}

/// It is an SSH pane of this computer's as much as when it was connected.
fn is_connected_again_when_its_tab_wakes(mut here: Here) {
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        assert!(app.can_hibernate_tab(1, cx));
        app.hibernate_tab(1, window, cx);
        assert!(app.tabs[1].is_asleep());
    });
    here.settle();
    assert!(!here.daemon.runs(WEB), "the machine stopped it");
    assert_eq!(here.daemon.dialled(), [""; 0]);

    here.activate(1);
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.dialled(), ["web.example.com"]);
    here.settle();
    let now = here.panes_in_the_tree()[1][0];
    assert_eq!(here.recorded(now).unwrap().0, "web.example.com");
}

#[gpui::test]
fn one_attached_to_again_is_connected_again_when_its_tab_wakes(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    is_connected_again_when_its_tab_wakes(attached_to_web(cx, daemon, false));
}

#[gpui::test]
fn one_in_a_tab_that_is_new_here_is_connected_again_when_it_wakes(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    is_connected_again_when_its_tab_wakes(attached_to_web(cx, daemon, true));
}

/// It can be connected again once its session is over, instead of being closed as
/// a shell is.
fn stays_when_its_session_ends(cx: &mut TestAppContext, in_a_new_tab: bool) {
    let daemon = FakeDaemon::running(&[SHELL, WEB]);
    daemon.says(WEB, vec![DaemonMsg::Exited { code: None }]);
    let mut here = attached_to_web(cx, daemon, in_a_new_tab);
    here.activate(1);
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
fn one_attached_to_again_stays_when_its_session_ends(cx: &mut TestAppContext) {
    stays_when_its_session_ends(cx, false);
}

#[gpui::test]
fn one_in_a_tab_that_is_new_here_stays_when_its_session_ends(cx: &mut TestAppContext) {
    stays_when_its_session_ends(cx, true);
}

#[gpui::test]
fn one_in_a_tab_that_is_new_here_splits_into_two_on_its_host(cx: &mut TestAppContext) {
    let mut here = attached_to_web(cx, FakeDaemon::running(&[SHELL, WEB]), true);
    here.activate(1);
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        app.split(gpui::Axis::Horizontal, window, cx)
    });
    let shown = here.shows();
    assert_eq!(shown[1], [CONNECTED, CONNECTED]);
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
    here.activate(1);
    assert_eq!(here.shows(), [["shell"], [UNREACHED]]);
    assert_eq!(here.daemon.started(), 0);
    here.settle();
    assert_eq!(here.panes_in_the_tree(), [[SHELL], [WEB]]);
    assert!(here.recorded(WEB).is_some());
}

/// The window has connected one again, and before the machine knows another client
/// changes its tab, which names the one that is over.
#[gpui::test]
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
    here.comes_to_rest(1);
    here.settle();
    assert_eq!(here.shows(), [["shell", "shell", CONNECTED]]);
    let connections = here.daemon.dialled().len();
    assert_eq!(here.daemon.started(), connections as u64, "no shell");
}

/// A tab another client opens says which panes are in it, and not what they are.
#[gpui::test]
fn one_that_is_over_in_a_tab_that_is_new_here_is_connected_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), a_shell);
    here.changes(web_alone);
    here.comes_to_rest(2);
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.dialled_for(), [Some("/srv/www".into())]);

    here.daemon.refuse_to_dial(true);
    here.changes(|store, ws| {
        let again = PaneSeed {
            pane: 13,
            ..web_seed()
        };
        store.tab_create(ws, None, again, None, None).unwrap();
    });
    here.comes_to_rest(3);
    assert_eq!(here.shows(), [["shell"], [CONNECTED], [UNREACHED]]);
    assert_eq!(here.daemon.started(), 1, "the one connection");
}

/// One that is running is attached to, and is an SSH pane here too.
#[gpui::test]
fn one_that_another_client_puts_into_a_tab_is_attached_to(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB]), a_shell);
    here.changes(put_web_beside);
    assert_eq!(here.shows(), [["shell", CONNECTED]], "the change says it");
    assert_eq!(here.daemon.attached(), [SHELL, WEB]);
    assert_eq!(here.daemon.dialled(), [""; 0]);
}

/// Shells are as they were: in a tab another client opens one is attached to, and
/// started again if it has ended by the time the window hears of it.
#[gpui::test]
fn a_shell_that_is_over_in_a_tab_that_is_new_here_is_started_again(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, 14]), a_shell);
    here.changes(|store, ws| {
        for shell in [14, 15] {
            let shell = PaneSeed::bare(shell);
            store.tab_create(ws, None, shell, None, None).unwrap();
        }
    });
    here.comes_to_rest(3);
    here.settle();
    assert_eq!(here.shows(), [["shell"], ["shell"], ["shell"]]);
    assert_eq!(here.daemon.attached(), [SHELL, 14]);
    assert_eq!((here.daemon.started(), here.daemon.dialled().len()), (1, 0));
}

/// Until the machine has said what a pane in a new tab is, the user goes on working,
/// and what they did just before may still have to be passed on.
#[gpui::test]
fn nothing_the_user_does_is_lost_over_a_tab_that_is_new_here(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), a_shell);
    // One is on its way to the machine, and the other waits for it.
    here.open_a_tab();
    here.open_a_tab();
    let ws = here.ws;
    let unsent = |here: &mut Here| {
        let queued = here.vcx.update(|_, cx| tree_sync::queued_for_test(cx, ws));
        format!("{queued:?}")
    };
    let waiting = unsent(&mut here);
    assert!(waiting.contains("tab_create"), "{waiting}");
    here.changes(web_alone);
    assert_eq!(unsent(&mut here), waiting);
    here.open_a_tab();
    let said = here
        .vcx
        .update(|_, cx| MachineMirrors::pane_is_ssh(cx, HostId::LOCAL, WEB));
    assert_eq!(said, None, "nobody knows yet");

    here.comes_to_rest(5);
    here.settle();
    let mut shown = here.shows().concat();
    shown.sort();
    assert_eq!(shown, ["shell", "shell", "shell", "shell", CONNECTED]);
    let mut shown: Vec<u64> = here.app.read_with(&here.vcx, |app, cx| {
        let slots = app.tabs.iter().flat_map(|tab| tab.pane.leaves());
        slots.filter_map(|slot| slot.pane_id(cx)).collect()
    });
    let mut on_the_machine = here.panes_in_the_tree().concat();
    shown.sort();
    on_the_machine.sort();
    assert_eq!(on_the_machine, shown);
}

/// With no answer there is nothing to go by. It is asked again for, by itself and by
/// the user.
#[gpui::test]
fn one_that_cannot_be_looked_up_says_so_until_it_is(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB, 14]), a_shell);
    here.vcx.update(|_, cx| LocalLink::invalidate(cx));
    here.changes(|store, ws| {
        let shell = PaneSeed::bare(14);
        store.tab_create(ws, None, shell, None, None).unwrap();
        web_alone(store, ws);
    });
    here.comes_to_rest(3);
    let unknown = "cannot reach the local server: not connected to this computer's server";
    assert_eq!(here.shows(), [["shell"], [unknown], [unknown]]);
    here.try_again();
    assert_eq!(here.shows(), [["shell"], [unknown], [unknown]]);

    let link = here.link.clone();
    here.vcx
        .update(|_, cx| LocalLink::set_client_for_test(cx, link));
    here.try_again();
    assert_eq!(here.shows(), [["shell"], ["shell"], [unknown]]);
    here.passes(2);
    assert_eq!(here.shows(), [["shell"], ["shell"], [CONNECTED]]);
    assert_eq!(here.daemon.attached(), [SHELL, 14, WEB]);
    assert_eq!(here.daemon.started(), 0);
}

/// Another client closes the tab again, and the window hears of that after the machine
/// has said that it has no such pane.
#[gpui::test]
fn one_that_is_out_of_the_tree_by_then_has_nothing_in_its_place(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), a_shell);
    here.changes(web_alone);
    let web = here.store.workspace(here.ws).unwrap().tabs[1].id;
    here.store.tab_close(here.ws, web, None).unwrap();
    here.comes_to_rest(2);
    assert_eq!(here.shows(), [["shell"], ["not running"]]);
    here.hears_of(here.ws);
    assert_eq!(here.shows(), [["shell"]]);
    assert_eq!(here.daemon.started(), 0);
}

/// The machine keeps what a closed tab had in it for a while, to open it again.
#[gpui::test]
fn one_in_a_tab_that_is_closed_again_is_not_connected(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL]), a_shell);
    here.changes(web_alone);
    let web = here.store.workspace(here.ws).unwrap().tabs[1].id;
    let now = crate::ui::home::now_secs();
    here.store
        .tab_close_remembered(here.ws, web, &[WEB], now, None)
        .unwrap();
    assert!(here.recorded(WEB).is_some());
    here.comes_to_rest(2);
    assert_eq!(here.shows(), [["shell"], ["not running"]]);
    assert_eq!(here.daemon.dialled(), [""; 0]);
    here.hears_of(here.ws);
    assert_eq!(here.shows(), [["shell"]]);
}

#[gpui::test]
fn one_that_is_closed_before_it_is_looked_up_stays_closed(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB, 14]), a_shell);
    here.changes(|store, ws| {
        web_alone(store, ws);
        let shell = PaneSeed::bare(14);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    here.close_tab(2);
    here.close_tab(1);
    here.settle();
    assert_eq!(here.shows(), [["shell"]]);
    assert_eq!(here.panes_in_the_tree(), [[SHELL]]);
    let running = [WEB, 14].map(|pane| here.daemon.runs(pane));
    assert_eq!(running, [false, false], "they are ended");
    assert_eq!(here.daemon.attached(), [SHELL]);
    assert_eq!(here.daemon.started(), 0);
}

/// Nobody knows any more what it was, if the machine keeps no closed tabs.
#[gpui::test]
fn one_that_is_closed_before_it_is_looked_up_does_not_reopen_as_a_shell(cx: &mut TestAppContext) {
    let mut here = Here::open_with(cx, FakeDaemon::running(&[SHELL, WEB]), None, a_shell);
    here.changes(web_alone);
    here.close_tab(1);
    here.settle();
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        app.reopen_closed_tab(window, cx)
    });
    here.settle();
    assert_eq!(here.shows(), [["shell"]]);
    assert_eq!(here.daemon.started(), 0);
}

/// Attaching to its panes would take them from whoever has it now.
#[gpui::test]
fn one_in_a_workspace_that_is_taken_over_meanwhile_is_let_be(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, FakeDaemon::running(&[SHELL, WEB]), a_shell);
    here.changes(web_alone);
    let ws = here.ws;
    here.vcx
        .update(|_, cx| LocalLink::preempt_for_test(cx, ws, "a phone"));
    here.vcx.run_until_parked();
    let connecting = "connecting to the local server";
    assert_eq!(here.shows(), [["shell"], [connecting]]);
    assert_eq!(here.daemon.attached(), [SHELL]);
    assert_eq!(here.daemon.started(), 0);
}

/// The window waits while it is tried again, so it does not wait for good.
#[gpui::test]
fn a_daemon_that_does_not_answer_is_not_waited_for(cx: &mut TestAppContext) {
    let mut here = Here::open(cx, daemon_that_does_not_dial(&[]), web_alone);
    here.daemon.leave_lists_unanswered();
    here.daemon.refuse_to_dial(false);
    here.press_try_again();
    let silent = "cannot reach me@web.example.com: no answer to List within 2s";
    assert_eq!(here.shows(), [[silent]]);
    assert_eq!(here.daemon.started(), 0, "it may be running");
    here.daemon.answer_lists_again();
    here.try_again();
    assert_eq!(here.shows(), [[CONNECTED]]);
}

impl Here {
    /// [`WEB`] runs after all, and the daemon says nothing of what it runs.
    fn web_runs_unsaid(&self) {
        self.daemon.run(WEB, std::path::Path::new("/"));
        self.daemon.leave_lists_unanswered();
    }

    /// It has been asked whether [`WEB`] runs, and asked again it says so.
    fn it_is_said_that_web_runs(&mut self) {
        self.vcx.run_until_parked();
        assert!(self.daemon.runs(WEB));
        self.daemon.answer_lists_again();
        self.passes(1);
    }
}

#[gpui::test]
fn closing_the_place_of_one_that_runs_ends_it(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, web_beside_a_shell);
    assert_eq!(here.shows(), [["shell", UNREACHED]]);
    here.web_runs_unsaid();
    here.close_the_one_waiting();
    assert_eq!(here.shows(), [["shell"]]);
    here.it_is_said_that_web_runs();
    assert_eq!(here.daemon.killed_by_now(), [WEB]);
}

/// A machine that keeps closed tabs ends their panes. This one keeps none.
#[gpui::test]
fn closing_the_tab_of_one_that_runs_ends_it(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open_with(cx, daemon, None, a_shell_and_web);
    assert_eq!(here.shows(), [["shell"], [UNREACHED]]);
    here.web_runs_unsaid();
    here.close_tab(1);
    here.it_is_said_that_web_runs();
    assert_eq!(here.daemon.killed_by_now(), [WEB]);
}

/// Another client closed the tab first and left the pane running, so the machine has
/// no such tab to close.
#[gpui::test]
fn closing_the_tab_of_one_that_runs_ends_it_if_the_machine_does_not(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, a_shell_and_web);
    assert_eq!(here.shows(), [["shell"], [UNREACHED]]);
    here.daemon.run(WEB, std::path::Path::new("/"));
    let web = here.store.workspace(here.ws).unwrap().tabs[1].id;
    here.store.tab_close(here.ws, web, None).unwrap();
    here.close_tab(1);
    here.until("it is refused", |app, _| app.tabs.len() == 1);
    here.settle();
    assert_eq!(here.daemon.killed_by_now(), [WEB]);
}

/// The window is told of nothing it does while another client has the workspace.
#[gpui::test]
fn closing_the_tab_of_one_that_runs_ends_it_if_the_machine_is_not_told(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, a_shell_and_web);
    here.daemon.run(WEB, std::path::Path::new("/"));
    let ws = here.ws;
    here.vcx
        .update(|_, cx| LocalLink::preempt_for_test(cx, ws, "a phone"));
    here.close_tab(1);
    here.vcx.run_until_parked();
    assert_eq!(here.daemon.killed_by_now(), [WEB]);
}

/// Another machine's pane of the same number is another pane.
#[gpui::test]
fn closing_the_place_of_one_that_runs_ends_it_whatever_a_machine_has(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, web_beside_a_shell);
    here.web_runs_unsaid();
    here.close_the_one_waiting();
    let remote = crate::terminal::PaneWorkspace {
        workspace: WorkspaceId::new(),
        target: RemoteTarget::direct("me", "dev.example.com", 22),
        spec: Ok(on_web()),
        label: None,
        resize_echo: false,
        size_lease: false,
    };
    let _stream = here.app.update_in(&mut here.vcx, |app, window, cx| {
        let (theirs, stream) = crate::terminal::view::quiet_test_pane(WEB, window, cx);
        theirs.update(cx, |view, _| view.set_workspace(Some(remote)));
        let theirs = Pane::leaf(PaneSlot::Ready(theirs));
        app.tabs.push(Tab::new(theirs));
        stream
    });
    here.it_is_said_that_web_runs();
    assert_eq!(here.daemon.killed_by_now(), [WEB]);
}

/// A daemon that was started again can have given its id to another workspace.
#[gpui::test]
fn closing_the_place_of_one_leaves_the_pane_of_another_workspace(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL, WEB]);
    daemon.has_down_as(WEB, WorkspaceId::new());
    let mut here = Here::open(cx, daemon, web_beside_a_shell);
    assert_eq!(here.shows(), [["shell", UNREACHED]]);
    assert_eq!(here.daemon.attached(), [SHELL]);
    here.close_the_one_waiting();
    here.vcx.run_until_parked();
    assert_eq!(here.daemon.killed_by_now(), [0; 0]);
}

/// Of an SSH pane the daemon does not know whose it is. The tree does.
#[gpui::test]
fn closing_the_place_of_one_leaves_what_is_in_another_workspace(cx: &mut TestAppContext) {
    let elsewhere = std::cell::Cell::new(None);
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, |store, ws| {
        web_beside_a_shell(store, ws);
        elsewhere.set(Some(store.workspace_create(None, None, None).unwrap().id));
    });
    let elsewhere = elsewhere.get().unwrap();
    here.web_runs_unsaid();
    here.close_the_one_waiting();
    here.settle();
    here.changes.lock().unwrap().clear();
    web_alone(&here.store, elsewhere);
    here.hears_of(elsewhere);
    here.it_is_said_that_web_runs();
    assert_eq!(here.daemon.killed_by_now(), [0; 0]);
}

/// The user has opened the tab again before the daemon answers.
#[gpui::test]
fn closing_the_tab_of_one_leaves_it_if_it_is_opened_again(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open_with(cx, daemon, None, a_shell_and_web);
    here.web_runs_unsaid();
    here.close_tab(1);
    here.vcx.run_until_parked();
    here.daemon.answer_lists_again();
    here.app.update_in(&mut here.vcx, |app, window, cx| {
        app.reopen_closed_tab(window, cx)
    });
    assert_eq!(here.shows(), [["shell"], [CONNECTED]]);
    here.passes(1);
    assert_eq!(here.daemon.killed_by_now(), [0; 0]);
}

/// It is a shell, and has been attached to by the time the user closes its place.
#[gpui::test]
fn closing_the_place_of_one_that_is_about_to_come_up_leaves_the_pane_of_another_workspace(
    cx: &mut TestAppContext,
) {
    const OTHER: u64 = 14;
    let mut here = Here::open_with(cx, FakeDaemon::running(&[SHELL, OTHER]), None, a_shell);
    here.changes(|store, ws| {
        let shell = PaneSeed::bare(OTHER);
        store.tab_create(ws, None, shell, None, None).unwrap();
    });
    while !here.daemon.attached().contains(&OTHER) {
        assert!(here.vcx.background_executor.tick(), "never attached to");
    }
    here.daemon.has_down_as(OTHER, WorkspaceId::new());
    here.close_tab(1);
    here.vcx.run_until_parked();
    assert_eq!(here.shows(), [["shell"]]);
    assert_eq!(here.daemon.killed_by_now(), [0; 0]);
}

/// Another client has the workspace by the time the daemon answers, and may have the
/// pane in front of its user.
#[gpui::test]
fn closing_the_place_of_one_leaves_it_if_the_workspace_is_taken_over(cx: &mut TestAppContext) {
    let daemon = daemon_that_does_not_dial(&[SHELL]);
    let mut here = Here::open(cx, daemon, web_beside_a_shell);
    here.web_runs_unsaid();
    here.close_the_one_waiting();
    here.vcx.run_until_parked();
    let ws = here.ws;
    here.vcx
        .update(|_, cx| LocalLink::preempt_for_test(cx, ws, "a phone"));
    here.it_is_said_that_web_runs();
    assert_eq!(here.daemon.killed_by_now(), [0; 0]);
}
