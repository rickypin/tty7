//! A pane is on a daemon that is gone, and the one in its place has given the
//! pane's number to a session on another server: what the panel and the
//! forwards of the first pane then ask for.
#![cfg(test)]

use super::{SftpEdit, SftpRoute};
use crate::core::config::RightPanelTab;
use crate::core::session::{RemoteTarget, WorkspaceId};
use crate::daemon::protocol::{
    ClientMsg, DaemonMsg, DaemonVersion, LoopbackForward, NativeSshSpec, RemoteContext, RemoteKind,
    SftpEntry, SftpEntryKind, SftpOp, SftpOpResult, SftpTransferKind, SftpTransferSpec,
    SshForwardKind, SshForwardRule, SshPhase,
};
use crate::daemon::transport;
use crate::terminal::view::{TerminalView, quiet_test_ssh_pane_with, test_stream_pair};
use crate::terminal::{PaneRoute, PaneWorkspace, TermSize};
use crate::ui::app::{ForwardRoute, Tab, Tty7App, test_window};
use crate::ui::i18n::{L10nKey, t};
use crate::ui::pane::{Pane, PaneSlot};
use gpui::{Context, Entity, TestAppContext, VisualTestContext, Window};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const DIR: &str = "/srv";

/// This computer's daemon, one process after another, and the servers its
/// panes are on.
#[derive(Default)]
struct Daemon {
    /// How many there have been before this one.
    before: u32,
    /// Predates the field that tells it from another.
    nameless: bool,
    servers: HashMap<u64, String>,
    /// The link of every pane.
    links: Vec<transport::Stream>,
    /// What each server was asked to change, or a transfer or forward there.
    changed: Vec<String>,
}

impl Daemon {
    fn answer(&mut self, msg: ClientMsg) -> Option<DaemonMsg> {
        let (pane_id, what) = match &msg {
            ClientMsg::Version => {
                let instance = match self.nameless {
                    true => String::new(),
                    false => format!("number {}", self.before),
                };
                return Some(DaemonMsg::Version(DaemonVersion {
                    instance,
                    ..DaemonVersion::current()
                }));
            }
            // A number of the daemon's own, whichever pane it is for.
            ClientMsg::SftpTransferCancel { job_id } => {
                self.changed.push(format!("cancel {job_id}"));
                return Some(DaemonMsg::SftpTransferProgress(Vec::new()));
            }
            ClientMsg::SftpList { pane_id, .. }
            | ClientMsg::SftpTransferList { pane_id }
            | ClientMsg::ListForwards { pane_id }
            | ClientMsg::SftpOp {
                pane_id,
                op: SftpOp::Realpath { .. },
            } => (*pane_id, None),
            ClientMsg::SftpOp { pane_id, op } => {
                let op = format!("{op:?}");
                (*pane_id, op.split(' ').next().map(str::to_string))
            }
            ClientMsg::SftpTransferStart(spec) => (spec.pane_id, Some(format!("{:?}", spec.kind))),
            ClientMsg::AddForward { pane_id, .. } => (*pane_id, Some("add".into())),
            ClientMsg::RemoveForward { pane_id, .. } => (*pane_id, Some("remove".into())),
            ClientMsg::SetForwardEnabled { pane_id, .. } => (*pane_id, Some("switch".into())),
            ClientMsg::EnsureLoopbackForward(req) => (req.pane_id, Some("ensure".into())),
            _ => return None,
        };
        let Some(server) = self.servers.get(&pane_id) else {
            return Some(DaemonMsg::Error(format!("no such pane {pane_id}")));
        };
        self.changed
            .extend(what.map(|what| format!("{server}: {what}")));
        Some(match msg {
            ClientMsg::SftpList { .. } => DaemonMsg::SftpEntries(vec![SftpEntry {
                name: format!("on-{server}.txt"),
                kind: SftpEntryKind::File,
                size: 3,
                mtime: 0,
                permissions: 0o644,
                target_is_dir: false,
            }]),
            ClientMsg::SftpOp { op, .. } => DaemonMsg::SftpOpResult(match op {
                SftpOp::Realpath { .. } => SftpOpResult::Link(DIR.into()),
                _ => SftpOpResult::Done,
            }),
            ClientMsg::SftpTransferStart(_) => DaemonMsg::SftpTransferStarted { job_id: 1 },
            ClientMsg::SftpTransferList { .. } => DaemonMsg::SftpTransferProgress(Vec::new()),
            ClientMsg::EnsureLoopbackForward(_) => {
                DaemonMsg::LoopbackForward(LoopbackForward { local_port: 1 })
            }
            _ => DaemonMsg::ForwardList(Vec::new()),
        })
    }
}

/// A window with the panel open over pane 1, which is on `web`.
struct Desk {
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    daemon: Arc<Mutex<Daemon>>,
}

type Click = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>);

impl Desk {
    fn new(cx: &mut TestAppContext) -> Self {
        crate::ui::i18n::set_locale("en");
        let (app, vcx) = test_window::harness(cx);
        let daemon = Arc::new(Mutex::new(Daemon::default()));
        let listener = transport::bind().expect("the scratch endpoint is free");
        std::thread::spawn({
            let daemon = daemon.clone();
            move || {
                for mut stream in listener.incoming().flatten() {
                    let daemon = daemon.clone();
                    std::thread::spawn(move || {
                        #[cfg(windows)]
                        let _ = transport::authenticate(&mut stream);
                        if let Ok(msg) = ClientMsg::read(&mut stream)
                            && let Some(reply) = daemon.lock().unwrap().answer(msg)
                        {
                            let _ = reply.encode(&mut stream);
                        }
                    });
                }
            }
        });
        let mut this = Self { app, vcx, daemon };
        this.app.update(&mut this.vcx, |app, _| {
            app.right_panel_visible = true;
            app.right_panel_tab = RightPanelTab::Files;
        });
        this.tab(1, "web");
        this.until("the panel lists web", |s| s.listed() == ["on-web.txt"]);
        this
    }

    fn daemon(&self) -> MutexGuard<'_, Daemon> {
        self.daemon.lock().unwrap()
    }

    /// A tab in front, for a pane that the daemon has under `pane`.
    fn tab(&mut self, pane: u64, server: &str) -> Entity<TerminalView> {
        self.daemon().servers.insert(pane, server.into());
        let json = format!(r#"{{"host":"{server}","port":22,"user":"me","auth_mode":"auto"}}"#);
        let spec: NativeSshSpec = serde_json::from_str(&json).unwrap();
        let (view, link) = self.app.update_in(&mut self.vcx, |app, window, cx| {
            let (view, mut link) = quiet_test_ssh_pane_with(pane, spec, window, cx);
            for msg in [
                DaemonMsg::RemoteContext(Some(RemoteContext {
                    kind: RemoteKind::NativeSsh,
                    argv: Vec::new(),
                    target: server.into(),
                })),
                DaemonMsg::SshStatus {
                    phase: SshPhase::Connected,
                },
            ] {
                msg.encode(&mut link).unwrap();
            }
            let leaf = Pane::leaf(PaneSlot::Ready(view.clone()));
            app.tabs.push(Tab::new(leaf));
            app.active = app.tabs.len() - 1;
            (view, link)
        });
        self.daemon().links.push(link);
        view
    }

    fn pane(&self, tab: usize) -> Entity<TerminalView> {
        self.app.read_with(&self.vcx, |app, _| {
            app.tabs[tab].pane.terminals().into_iter().next().unwrap()
        })
    }

    /// The daemon of the panes there are is gone. The next one has these.
    fn cold_start(&mut self, panes: &[(u64, &str)]) {
        {
            let mut daemon = self.daemon();
            daemon.before += 1;
            let servers = panes.iter().map(|(id, server)| (*id, server.to_string()));
            daemon.servers = servers.collect();
        }
        self.drop_links();
    }

    /// The window loses the panes there are, and has noticed.
    fn drop_links(&mut self) {
        self.daemon().links.clear();
        self.until("the panes are lost", |s| {
            s.app.read_with(&s.vcx, |app, cx| {
                let mut panes = app.tabs.iter().flat_map(|tab| tab.pane.terminals());
                panes.all(|pane| pane.read(cx).terminal.exited)
            })
        });
    }

    fn until(&mut self, what: &str, so: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            self.app.update(&mut self.vcx, |_, cx| cx.notify());
            self.vcx.run_until_parked();
            if so(self) {
                return;
            }
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn click(&mut self, click: impl FnOnce(&mut Tty7App, &mut Window, &mut Context<Tty7App>)) {
        self.app.update_in(&mut self.vcx, click);
        self.vcx.run_until_parked();
    }

    fn listed(&self) -> Vec<String> {
        self.app.read_with(&self.vcx, |app, _| {
            let entries = app.sftp_panel.entries.iter();
            entries.map(|entry| entry.name.clone()).collect()
        })
    }

    /// The server that the panel says it is about.
    fn title(&mut self) -> Option<String> {
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.remote_files_host(window, cx)
        })
    }

    /// Why the last thing done in the panel was not.
    fn refusal(&self) -> Option<String> {
        self.app
            .read_with(&self.vcx, |app, _| app.sftp_panel.action_error.clone())
    }

    /// Why the panel lists nothing.
    fn not_listed(&self) -> Option<String> {
        self.app.read_with(&self.vcx, |app, _| {
            let error = app.sftp_panel.list_error.as_ref()?;
            Some(error.message.clone())
        })
    }

    fn take_changed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.daemon().changed)
    }
}

/// Types `name` into the form that is open and presses OK.
fn commit(name: &str, app: &mut Tty7App, window: &mut Window, cx: &mut Context<Tty7App>) {
    if let Some(
        SftpEdit::NewFolder(input)
        | SftpEdit::NewFile(input)
        | SftpEdit::Rename { input, .. }
        | SftpEdit::Chmod { input, .. },
    ) = &app.sftp_panel.editing
    {
        let input = input.clone();
        input.update(cx, |input, cx| input.set_value(name, window, cx));
    }
    app.sftp_commit_edit(window, cx);
}

/// Everything in the panel that changes something on the server.
const CHANGES: [(&str, Click); 7] = [
    ("Mkdir", |app, window, cx| {
        app.sftp_begin_new_folder(window, cx);
        commit("logs", app, window, cx);
    }),
    ("CreateFile", |app, window, cx| {
        app.sftp_begin_new_file(window, cx);
        commit("new.txt", app, window, cx);
    }),
    ("Rename", |app, window, cx| {
        app.sftp_begin_rename("on-web.txt".into(), window, cx);
        commit("old.txt", app, window, cx);
    }),
    ("Chmod", |app, window, cx| {
        let entry = app.sftp_panel.entries[0].clone();
        app.sftp_begin_chmod(entry, window, cx);
        commit("600", app, window, cx);
    }),
    ("RemoveFile", |app, window, cx| {
        let entry = app.sftp_panel.entries[0].clone();
        app.sftp_delete_entry(entry, window, cx);
    }),
    ("Upload", |app, window, cx| {
        app.sftp_upload_paths(vec![PathBuf::from("/here/new.txt")], window, cx);
    }),
    ("Download", |app, _, cx| {
        let entry = app.sftp_panel.entries[0].clone();
        app.sftp_download_entry(entry, cx);
    }),
];

fn over() -> Option<String> {
    Some(t(L10nKey::PaneSessionOver).to_string())
}

#[gpui::test]
fn a_panel_left_open_changes_nothing_on_the_server_that_got_its_number(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    s.cold_start(&[(1, "db")]);
    assert_eq!(s.title().as_deref(), Some("web"), "the panel is still open");
    for (what, click) in CHANGES {
        s.click(|app, _, cx| app.sftp_dismiss_action_error(cx));
        s.click(click);
        if s.vcx.has_pending_prompt() {
            s.vcx.simulate_prompt_answer(t(L10nKey::Delete));
            s.vcx.run_until_parked();
        }
        assert_eq!(s.take_changed(), [""; 0], "{what}");
        assert_eq!(s.refusal(), over(), "{what}");
    }
    assert_eq!(s.listed(), ["on-web.txt"]);

    s.click(|app, _, cx| app.sftp_refresh(cx));
    assert_eq!(s.not_listed(), over());
    assert!(!s.listed().contains(&"on-db.txt".to_string()));
}

/// The number of a transfer is the daemon's as well.
#[gpui::test]
fn a_transfer_of_another_daemon_is_not_cancelled(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    s.click(|app, _, cx| app.sftp_cancel_job(1, cx));
    assert_eq!(s.take_changed(), ["cancel 1"]);

    s.cold_start(&[(1, "db")]);
    s.click(|app, _, cx| app.sftp_cancel_job(1, cx));
    assert_eq!(s.take_changed(), [""; 0]);
    let why = s.app.read_with(&s.vcx, |app, _| {
        app.sftp_panel.cancel_failed.get(&1).cloned()
    });
    assert_eq!(why, over());
}

/// As when only the window lost its connection.
#[gpui::test]
fn a_panel_whose_pane_is_still_there_goes_on_without_its_link(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    s.drop_links();
    for (what, click) in CHANGES {
        s.click(click);
        if s.vcx.has_pending_prompt() {
            s.vcx.simulate_prompt_answer(t(L10nKey::Delete));
            s.vcx.run_until_parked();
        }
        assert_eq!(s.take_changed(), [format!("web: {what}")]);
        assert_eq!(s.refusal(), None, "{what}");
    }
    s.click(|app, _, cx| app.sftp_refresh(cx));
    assert_eq!(
        (s.listed(), s.not_listed()),
        (vec!["on-web.txt".into()], None)
    );
}

/// A daemon can take the place of another and have its panes go on. It gives
/// another name then, and the panes get other links.
#[gpui::test]
fn a_pane_that_got_a_new_link_is_asked_about_where_that_leads(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    let (_, new_folder) = CHANGES[0];
    s.cold_start(&[(1, "web")]);
    s.click(new_folder);
    assert_eq!((s.take_changed(), s.refusal()), (vec![], over()));

    let (link, theirs) = test_stream_pair();
    s.daemon().links.push(theirs);
    s.pane(0).update(&mut s.vcx, |view, cx| {
        let size = TermSize::new(80, 24);
        view.adopt_relink(link, Vec::new(), &PaneRoute::Local, size, 8, 17, cx)
            .unwrap();
    });
    for lost in [false, true] {
        if lost {
            s.drop_links();
        }
        s.click(|app, _, cx| app.sftp_dismiss_action_error(cx));
        s.click(new_folder);
        assert_eq!(s.take_changed(), ["web: Mkdir"]);
        assert_eq!(s.refusal(), None);
    }
}

/// Before the update that restarts it, a daemon can be one that does not say
/// which it is.
#[gpui::test]
fn a_daemon_without_a_name_is_only_asked_while_the_pane_has_its_link(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    s.daemon().nameless = true;
    let there = s.tab(2, "old");
    s.until("the panel lists old", |s| s.listed() == ["on-old.txt"]);
    let (_, new_folder) = CHANGES[0];
    s.click(new_folder);
    assert_eq!(s.take_changed(), ["old: Mkdir"]);

    s.drop_links();
    s.click(new_folder);
    assert_eq!((s.take_changed(), s.refusal()), (vec![], over()));
    drop(there);
}

#[gpui::test]
fn two_panes_of_one_number_each_list_their_own_server(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    s.click(|app, _, cx| app.sftp_navigate("/srv/only-on-web".into(), cx));
    s.cold_start(&[]);
    s.tab(1, "db");
    s.until("the panel lists db", |s| s.listed() == ["on-db.txt"]);
    assert_eq!(s.title().as_deref(), Some("db"));
    let folder = |s: &Desk| s.app.read_with(&s.vcx, |app, _| app.sftp_panel.cwd.clone());
    assert_eq!(folder(&s), DIR, "not the one that was open on web");

    s.app.update(&mut s.vcx, |app, _| app.active = 0);
    s.until("the panel is over web's again", |s| {
        s.not_listed().is_some()
    });
    assert_eq!(s.title().as_deref(), Some("web"));
    assert_eq!((s.listed(), s.not_listed()), (vec![], over()));

    s.app.update(&mut s.vcx, |app, _| app.active = 1);
    s.until("the panel lists db again", |s| s.listed() == ["on-db.txt"]);
    let (_, new_folder) = CHANGES[0];
    s.click(new_folder);
    assert_eq!(s.take_changed(), ["db: Mkdir"]);
}

fn rule() -> SshForwardRule {
    SshForwardRule {
        kind: SshForwardKind::Local,
        bind_host: "127.0.0.1".into(),
        bind_port: 8080,
        target_host: "10.0.0.5".into(),
        target_port: 80,
        description: None,
        enabled: true,
    }
}

type Ask = fn(&ForwardRoute) -> anyhow::Result<()>;

const FORWARDS: [(&str, Ask); 5] = [
    ("list", |route| route.list().map(drop)),
    ("add", |route| route.add(rule()).map(drop)),
    ("remove", |route| route.remove(1).map(drop)),
    ("switch", |route| route.set_enabled(1, false).map(drop)),
    ("ensure", |route| {
        route.ensure_loopback("localhost", 3000).map(drop)
    }),
];

#[gpui::test]
fn forwards_are_not_changed_on_the_server_that_got_the_number(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    let route = s.pane(0).read_with(&s.vcx, |view, _| view.forward_route());
    for (what, ask) in FORWARDS {
        ask(&route).unwrap();
        let asked = match what {
            "list" => vec![],
            what => vec![format!("web: {what}")],
        };
        assert_eq!(s.take_changed(), asked);
    }

    s.cold_start(&[(1, "db")]);
    for (what, ask) in FORWARDS {
        let why = ask(&route).unwrap_err().to_string();
        assert_eq!(Some(why), over(), "{what}");
        assert_eq!(s.take_changed(), [""; 0], "{what}");
    }

    let there = s.tab(1, "db");
    let [theirs, ours] = [s.pane(0), there]
        .map(|pane| pane.read_with(&s.vcx, |view, _| view.forward_route().owner_key()));
    assert_ne!(theirs, ours, "what one asked for is not the other's");
}

/// The daemon here has a pane by that number too.
#[gpui::test]
fn a_workspace_with_no_connection_is_not_taken_for_a_pane_here(cx: &mut TestAppContext) {
    let mut s = Desk::new(cx);
    let pane = s.pane(0).read_with(&s.vcx, |view, _| view.local_pane());
    let nowhere = "no SSH connection".to_string();
    let workspace = PaneWorkspace {
        workspace: WorkspaceId::new(),
        target: RemoteTarget::direct("me", "box", 22),
        spec: Err(nowhere.clone()),
        label: None,
        resize_echo: false,
        size_lease: false,
    };
    let route = SftpRoute::new(pane, Some(workspace));
    assert_eq!(route.list(DIR).unwrap_err(), nowhere);
    assert_eq!(route.transfer_list().unwrap_err(), nowhere);
    let upload = SftpTransferSpec {
        pane_id: 1,
        kind: SftpTransferKind::Upload,
        local: "/here/new.txt".into(),
        remote: "/srv/new.txt".into(),
        recursive: false,
        keep_existing: true,
    };
    assert_eq!(route.transfer_start(upload).unwrap_err(), nowhere);
    let gone = SftpOp::RemoveFile {
        path: "/srv/on-web.txt".into(),
    };
    assert!(matches!(route.op(gone), SftpOpResult::Error(why) if why == nowhere));
    assert_eq!(s.take_changed(), [""; 0]);
}
