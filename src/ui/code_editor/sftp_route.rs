//! Files opened over SFTP, kept on a connection that is there.
//!
//! An SFTP host is the SSH connection of one pane, and a pane does not
//! outlive its connection: Reconnect puts a new pane in the old one's place,
//! and so do waking a tab, restarting the server and opening the host again.
//! A file opened through the old pane is moved to a pane that is connected to
//! the same server, and never to any other: a save there would put the file
//! on another machine.

use std::sync::Arc;

use gpui::{App, EntityId};

use super::{BufferId, OpenFile};
use crate::daemon::ssh::ConnectionKey;
use crate::terminal::view::TerminalView;
use crate::ui::app::Tty7App;
use crate::ui::host_ops::HostId;
use crate::ui::machine_mirror::MachineMirrors;
use crate::ui::sftp::SftpRoute;
use crate::ui::sftp_host::SftpHost;

/// The server at the far end of a pane's SSH connection, by all that decides
/// which machine that is: the login, the address, and the proxy and jump hosts
/// on the way. The name of a saved host is not in it. That one can be edited
/// to stand for another machine between two connections.
///
/// `None` when it cannot be told, which is no match for anything. That goes
/// for every pane of a remote workspace: it was dialled from the machine it
/// runs on, where an address can lead somewhere else than it does from here.
pub(crate) fn server_of(view: &TerminalView, cx: &App) -> Option<ConnectionKey> {
    if view.workspace().is_some() {
        return None;
    }
    if let Some(spec) = view.ssh_spec() {
        return Some(ConnectionKey::from_spec(&spec));
    }
    // A pane this window attached to rather than dialled, as after a restart
    // of the app.
    server_on_record(view.pane_id, cx)
}

/// The same for any pane of the daemon on this computer, whichever window it
/// is in, by what the machine's tree says it was dialled with.
fn server_on_record(pane: u64, cx: &App) -> Option<ConnectionKey> {
    MachineMirrors::machine(cx, HostId::LOCAL)?
        .panes
        .iter()
        .find(|record| record.id == pane)?
        .ssh_spec
        .as_deref()
        .map(ConnectionKey::from_spec)
}

/// Where a file opened over SFTP belongs. Kept with the file, because its host
/// cannot tell: that one is known by the id of a pane, and after a restart of
/// the daemon the same id can be a pane on another server.
pub(super) struct SftpOrigin {
    pane: u64,
    server: Option<ConnectionKey>,
}

/// A pane of this window, as a way to a server.
struct SftpPane {
    entity: EntityId,
    id: u64,
    route: SftpRoute,
    host: HostId,
    server: Option<ConnectionKey>,
    connected: bool,
    /// Its session is over, and only Reconnect brings it back.
    over: bool,
}

impl SftpPane {
    fn of(entity: EntityId, view: &TerminalView, cx: &App) -> Self {
        use crate::daemon::protocol::SshPhase;
        let route = view.sftp_route();
        SftpPane {
            entity,
            id: view.pane_id,
            host: route.host_id(),
            route,
            server: server_of(view, cx),
            connected: !view.terminal.exited
                && matches!(view.ssh_phase(), Some(SshPhase::Connected)),
            over: view.ssh_disconnected(),
        }
    }

    /// Whether `f` can be reached here. By its server, and by the pane it was
    /// opened through only where one of the two servers cannot be told.
    fn leads_to(&self, f: &OpenFile) -> bool {
        match (
            &self.server,
            f.sftp.as_ref().and_then(|o| o.server.as_ref()),
        ) {
            (Some(here), Some(there)) => here == there,
            _ => self.host == f.host.id(),
        }
    }
}

impl Tty7App {
    fn sftp_panes(&self, cx: &App) -> Vec<SftpPane> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .map(|view| SftpPane::of(view.entity_id(), view.read(cx), cx))
            .collect()
    }

    /// Where files opened through `host` belong, if that is the connection of
    /// a pane in this window.
    pub(super) fn editor_sftp_origin(&self, host: HostId, cx: &App) -> Option<SftpOrigin> {
        let pane = self.sftp_panes(cx).into_iter().find(|p| p.host == host)?;
        Some(SftpOrigin {
            pane: pane.id,
            server: pane.server,
        })
    }

    /// Moves the files whose pane is gone, or lost its connection, to one that
    /// is connected to the same server. What the file on it was like when it
    /// was last read moves along, so the next save still finds out if somebody
    /// else has written it since.
    ///
    /// Each file by its own server, whatever host it shares with others: two
    /// files on one pane id can be on two servers.
    pub(super) fn editor_follow_sftp_panes(&mut self, cx: &App) {
        if self.editor.buffers.iter().all(|f| f.sftp.is_none()) {
            return;
        }
        let panes = self.sftp_panes(cx);
        for f in &mut self.editor.buffers {
            let Some(SftpOrigin {
                pane: id,
                server: Some(server),
            }) = &mut f.sftp
            else {
                continue;
            };
            let on_it = |pane: &&SftpPane| pane.server.as_ref() == Some(&*server);
            let own = panes.iter().find(|pane| pane.host == f.host.id());
            if own.is_some_and(|pane| on_it(&pane) && !pane.over) {
                continue;
            }
            if let Some(to) = panes.iter().find(|pane| pane.connected && on_it(pane)) {
                f.host = Arc::new(SftpHost::new(to.route.clone()));
                *id = to.id;
                continue;
            }
            // The pane can have moved to another window, and is as good there.
            // But not if that id is a pane on another server by now.
            let in_its_place = || {
                let of_here = panes.iter().filter(|pane| pane.server.is_some());
                of_here.into_iter().find(|pane| pane.id == *id)
            };
            let there = match own.or_else(in_its_place) {
                Some(pane) => pane.server.clone(),
                None => server_on_record(*id, cx),
            };
            if there.is_some_and(|there| there != *server) {
                f.host = Arc::new(SftpHost::lost(server.as_str()));
            }
        }
    }

    /// Whether a file is reached another way by now than through `started`,
    /// where something asked of it began. What comes from there says nothing
    /// about the connection the file is on now, so it is asked again.
    ///
    /// Moves the files first: an answer can land before the next frame, and
    /// with it from a server that has just got the number of the old pane.
    pub(super) fn editor_host_moved(&mut self, id: BufferId, started: HostId, cx: &App) -> bool {
        self.editor_follow_sftp_panes(cx);
        self.buffer(id).is_some_and(|f| f.host.id() != started)
    }

    /// Unsaved files that closing these panes would leave with no way to be
    /// saved: nothing else in the window leads to the server they are on.
    fn editor_unsaved_stranded(&self, closing: &[EntityId], cx: &App) -> Vec<BufferId> {
        let on_sftp = |f: &&OpenFile| f.dirty && f.sftp.is_some();
        if !self.editor.buffers.iter().any(|f| on_sftp(&f)) {
            return Vec::new();
        }
        let (closing, left): (Vec<_>, Vec<_>) = self
            .sftp_panes(cx)
            .into_iter()
            .partition(|pane| closing.contains(&pane.entity));
        self.editor
            .buffers
            .iter()
            .filter(on_sftp)
            .filter(|f| closing.iter().any(|pane| pane.leads_to(f)))
            .filter(|f| !left.iter().any(|pane| pane.leads_to(f)))
            .map(OpenFile::id)
            .collect()
    }

    /// Unsaved files that closing the tab would lose: the ones only it shows,
    /// and the ones reached through its panes alone.
    pub(crate) fn editor_unsaved_closing_tab(&self, tab_ix: usize, cx: &App) -> Vec<BufferId> {
        let mut unsaved = self.editor_unsaved_in_tab(tab_ix);
        let panes: Vec<EntityId> = self.tabs.get(tab_ix).map_or_else(Vec::new, |tab| {
            tab.pane.leaves().iter().map(|l| l.entity_id()).collect()
        });
        for id in self.editor_unsaved_stranded(&panes, cx) {
            if !unsaved.contains(&id) {
                unsaved.push(id);
            }
        }
        unsaved
    }

    /// The same for one pane, which takes its tab along if it is the last.
    pub(crate) fn editor_unsaved_closing_pane(&self, pane: EntityId, cx: &App) -> Vec<BufferId> {
        let last_of = self.tabs.iter().position(
            |tab| matches!(tab.pane.leaves().as_slice(), [only] if only.entity_id() == pane),
        );
        match last_of {
            Some(tab_ix) => self.editor_unsaved_closing_tab(tab_ix, cx),
            None => self.editor_unsaved_stranded(&[pane], cx),
        }
    }
}

#[cfg(test)]
mod gpui_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use gpui::{Axis, Entity, TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;

    use super::super::*;
    use crate::core::actions::CloseActiveTab;
    use crate::core::config::RightPanelTab;
    use crate::daemon::protocol::{
        ClientMsg, DaemonMsg, DaemonVersion, NativeSshSpec, RemoteContext, RemoteKind, SftpEntry,
        SftpEntryKind, SftpOp, SftpOpResult, SshPhase, SshProxy,
    };
    use crate::daemon::transport;
    use crate::terminal::view::{TerminalView, quiet_test_pane, quiet_test_ssh_pane_with};
    use crate::ui::app::{Tab, test_window};
    use crate::ui::machine_mirror::MachineMirrors;
    use crate::ui::pane::{Pane, PaneSlot};

    const FILE: &str = "/srv/notes.txt";
    const MORE: &str = "/srv/more.txt";
    /// Not a folder of this computer, whichever system it runs. A path in a
    /// scratch folder would do for that, but on Windows not for a server.
    const NOT_HERE: &str = "/tty7-no-such-folder";

    /// Servers behind one daemon. A server is known by its host name, and what
    /// a pane reaches is whatever `conns` says it is connected to.
    #[derive(Default)]
    struct Daemon {
        state: Mutex<Far>,
        moved: Condvar,
    }

    #[derive(Default)]
    struct Far {
        conns: HashMap<u64, String>,
        files: HashMap<(String, String), (String, u32)>,
        clock: u32,
        last_pane: u64,
        restarts: u32,
        /// What reached a file: the pane it came through, and the text.
        writes: Vec<(u64, String)>,
        /// The kind of operation, and the pane, that is kept waiting.
        hold: Option<(&'static str, u64)>,
        /// How many of them are.
        waiting: usize,
        streams: Vec<transport::Stream>,
    }

    fn kind_of(op: &SftpOp) -> &'static str {
        match op {
            SftpOp::Stat { .. } => "stat",
            SftpOp::ReadFile { .. } => "read",
            SftpOp::WriteFile { .. } => "write",
            _ => "other",
        }
    }

    fn entry(path: &str, text: &str, mtime: u32) -> SftpEntry {
        SftpEntry {
            name: path.rsplit('/').next().unwrap().into(),
            kind: SftpEntryKind::File,
            size: text.len() as u64,
            mtime: mtime.into(),
            permissions: 0o644,
            target_is_dir: false,
        }
    }

    impl Daemon {
        fn far(&self) -> std::sync::MutexGuard<'_, Far> {
            self.state.lock().unwrap()
        }

        fn sftp(&self, pane: u64, op: SftpOp) -> DaemonMsg {
            let mut far = self.far();
            if far.hold == Some((kind_of(&op), pane)) {
                far.waiting += 1;
                far = self
                    .moved
                    .wait_while(far, |far| far.hold.is_some())
                    .unwrap();
                far.waiting -= 1;
            }
            let Some(server) = far.conns.get(&pane).cloned() else {
                return DaemonMsg::Error(format!("no such pane {pane}"));
            };
            let missing = || SftpOpResult::Error("No such file".into());
            DaemonMsg::SftpOpResult(match op {
                SftpOp::Realpath { path } if path == "." => SftpOpResult::Link("/srv".into()),
                SftpOp::Realpath { path } => SftpOpResult::Link(path),
                SftpOp::Stat { path } => match far.files.get(&(server, path.clone())) {
                    Some((text, mtime)) => SftpOpResult::Stat(entry(&path, text, *mtime)),
                    None => missing(),
                },
                SftpOp::ReadFile { path, .. } => match far.files.get(&(server, path.clone())) {
                    Some((text, mtime)) => SftpOpResult::File {
                        entry: entry(&path, text, *mtime),
                        bytes: text.clone().into_bytes(),
                    },
                    None => missing(),
                },
                SftpOp::WriteFile { path, bytes } => {
                    let text = String::from_utf8(bytes).unwrap();
                    far.clock += 1;
                    let mtime = far.clock;
                    far.writes.push((pane, text.clone()));
                    let written = entry(&path, &text, mtime);
                    far.files.insert((server, path), (text, mtime));
                    SftpOpResult::Stat(written)
                }
                _ => SftpOpResult::Done,
            })
        }

        fn serve(&self, mut stream: transport::Stream) {
            #[cfg(windows)]
            let _ = transport::authenticate(&mut stream);
            let reply = match ClientMsg::read(&mut stream) {
                Ok(ClientMsg::SftpOp { pane_id, op }) => self.sftp(pane_id, op),
                Ok(ClientMsg::SftpList { pane_id, path }) => {
                    let far = self.far();
                    let server = far.conns.get(&pane_id).cloned().unwrap_or_default();
                    let listed = far
                        .files
                        .iter()
                        .filter(|((on, file), _)| {
                            *on == server && file.rsplit_once('/').unwrap().0 == path
                        })
                        .map(|((_, file), (text, mtime))| entry(file, text, *mtime));
                    DaemonMsg::SftpEntries(listed.collect())
                }
                Ok(ClientMsg::SftpTransferList { .. }) => {
                    DaemonMsg::SftpTransferProgress(Vec::new())
                }
                Ok(ClientMsg::Version) => DaemonMsg::Version(DaemonVersion {
                    instance: format!("started {} times", self.far().restarts),
                    ..DaemonVersion::current()
                }),
                Ok(ClientMsg::SpawnNativeSsh { spec, .. }) => {
                    let mut far = self.far();
                    far.last_pane += 1;
                    let pane_id = far.last_pane;
                    far.conns.insert(pane_id, spec.host.clone());
                    DaemonMsg::Spawned { pane_id }.encode(&mut stream).unwrap();
                    connected(&mut stream, &spec.host);
                    far.streams.push(stream);
                    return;
                }
                _ => return,
            };
            let _ = reply.encode(&mut stream);
        }
    }

    /// What a daemon says once a pane's SSH connection is up.
    fn connected(pane: &mut transport::Stream, host: &str) {
        for msg in [
            DaemonMsg::RemoteContext(Some(RemoteContext {
                kind: RemoteKind::NativeSsh,
                argv: Vec::new(),
                target: host.into(),
            })),
            DaemonMsg::SshStatus {
                phase: SshPhase::Connected,
            },
        ] {
            msg.encode(pane).unwrap();
        }
    }

    fn spec(host: &str) -> NativeSshSpec {
        let json = format!(r#"{{"host":"{host}","port":22,"user":"me","auth_mode":"auto"}}"#);
        serde_json::from_str(&json).unwrap()
    }

    /// A window with one tab, pane 1 of it an SSH session on `web`, and
    /// [`FILE`] there open in the editor with an edit that is not saved.
    struct Open {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        daemon: Arc<Daemon>,
        id: BufferId,
    }

    impl Open {
        fn new(cx: &mut TestAppContext) -> Self {
            crate::ui::i18n::set_locale("en");
            let (app, vcx) = test_window::harness(cx);
            let daemon = Arc::new(Daemon::default());
            {
                let mut far = daemon.far();
                far.clock = 100;
                far.last_pane = 10;
                far.conns.insert(1, "web".into());
                for server in ["web", "db"] {
                    let file = (server.to_string(), FILE.to_string());
                    far.files
                        .insert(file, (format!("as {server} has it\n"), 100));
                }
            }
            let listener = transport::bind().expect("the scratch endpoint is free");
            std::thread::spawn({
                let daemon = daemon.clone();
                move || {
                    for stream in listener.incoming().flatten() {
                        let daemon = daemon.clone();
                        std::thread::spawn(move || daemon.serve(stream));
                    }
                }
            });
            // Any id stands in until the file is open.
            let id = app.entity_id();
            let mut this = Self {
                app,
                vcx,
                daemon,
                id,
            };
            let daemon = this.daemon.clone();
            this.update(|app, window, cx| {
                let (view, mut pane) = quiet_test_ssh_pane_with(1, spec("web"), window, cx);
                connected(&mut pane, "web");
                daemon.far().streams.push(pane);
                app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(view))));
                app.active = 0;
                app.right_panel_visible = true;
                app.right_panel_tab = RightPanelTab::Files;
            });
            this.open_the_file();
            this.edit("mine\n");
            this
        }

        fn update<R>(
            &mut self,
            f: impl FnOnce(&mut Tty7App, &mut Window, &mut Context<Tty7App>) -> R,
        ) -> R {
            let out = self.app.update_in(&mut self.vcx, |app, window, cx| {
                let out = f(app, window, cx);
                cx.notify();
                out
            });
            self.vcx.run_until_parked();
            out
        }

        fn wait(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                self.update(|_, _, _| ());
                if done(self) {
                    return;
                }
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Through the panel, as a click on its row does.
        fn open_the_file(&mut self) {
            self.wait("the panel never listed the file", |s| {
                s.update(|app, _, _| {
                    app.sftp_panel.cwd == "/srv" && !app.sftp_panel.entries.is_empty()
                })
            });
            self.update(|app, window, cx| {
                let entry = app.sftp_panel.entries[0].clone();
                app.sftp_open_entry(entry, window, cx)
            });
            self.wait("the file never opened", |s| {
                s.update(|app, _, _| app.active_buffer().is_some())
            });
            self.id = self.update(|app, _, _| app.active_buffer().unwrap().id());
        }

        /// [`MORE`] on `web` as well, in the same tab and in front there.
        fn open_another(&mut self) -> BufferId {
            self.someone_writes("web", MORE, "more\n");
            self.update(|app, window, cx| {
                let mut entry = app.sftp_panel.entries[0].clone();
                entry.name = MORE.rsplit('/').next().unwrap().into();
                app.sftp_open_entry(entry, window, cx)
            });
            self.wait("the other file never opened", |s| {
                s.update(|app, _, _| app.active_buffer().unwrap().path == Path::new(MORE))
            });
            self.update(|app, _, _| app.active_buffer().unwrap().id())
        }

        fn edit(&mut self, text: &str) {
            let id = self.id;
            self.update(|app, window, cx| {
                let input = app.buffer(id).unwrap().input.clone();
                replace_buffer_text(&input, text, window, cx);
                app.editor_note_edit(id, cx);
            });
        }

        fn save(&mut self) {
            let id = self.id;
            self.update(|app, window, cx| app.editor_save_file(id, false, false, window, cx));
        }

        /// Until nothing the file asked for is still out.
        fn settle(&mut self) {
            let id = self.id;
            self.wait("the save never came back", |s| {
                s.update(|app, _, _| app.buffer(id).is_none_or(|f| !f.saving))
            });
        }

        fn ssh_pane(&mut self, tab: usize) -> Entity<TerminalView> {
            self.update(|app, _, cx| {
                app.tabs[tab]
                    .pane
                    .terminals()
                    .into_iter()
                    .find(|view| view.read(cx).ssh_spec().is_some())
                    .expect("an SSH pane")
            })
        }

        /// The connection of `pane` is lost, and nothing goes through it.
        fn drop_connection(&mut self, pane: u64) {
            self.daemon.far().conns.remove(&pane);
        }

        /// The same, with the pane told, which leaves it to offer Reconnect.
        fn lose(&mut self, pane: &Entity<TerminalView>) {
            pane.update(&mut self.vcx, |view, _| view.terminal.exited = true);
            let id = pane.read_with(&self.vcx, |view, _| view.pane_id);
            self.drop_connection(id);
        }

        /// What reconnecting the pane in the first tab does, with the spec the
        /// saved host makes by now.
        fn reconnect_to(&mut self, spec: NativeSshSpec) {
            let dead = self.ssh_pane(0);
            self.update(|app, window, cx| {
                app.respawn_native_ssh_in_place(&dead, Box::new(spec), window, cx)
            });
        }

        /// Until the file is on the connection of `pane`.
        fn moved_to(&mut self, pane: u64) {
            self.wait("the file never moved to the new pane", |s| {
                let host = s.host();
                s.update(|app, _, cx| {
                    app.sftp_panes(cx)
                        .iter()
                        .any(|there| there.id == pane && there.host == host)
                })
            });
        }

        /// The host the file is on, once the window has been drawn as it is.
        fn host(&mut self) -> HostId {
            self.update(|_, _, _| ());
            let id = self.id;
            self.update(|app, _, _| app.buffer(id).unwrap().host.id())
        }

        /// Until the SSH pane of the first tab is connected, which is when a
        /// file could move to it.
        fn wait_connected(&mut self) {
            let pane = self.ssh_pane(0);
            self.wait("the new pane never connected", |s| {
                pane.read_with(&s.vcx, |view, _| {
                    matches!(view.ssh_phase(), Some(SshPhase::Connected))
                })
            });
        }

        /// The next operation of this kind through `pane` is kept waiting.
        fn hold(&mut self, kind: &'static str, pane: u64) {
            self.daemon.far().hold = Some((kind, pane));
        }

        fn held(&mut self) {
            self.all_held(1);
        }

        /// The same, for as many of them at once.
        fn all_held(&mut self, n: usize) {
            self.wait("nothing was asked of the server", |s| {
                s.daemon.far().waiting == n
            });
        }

        fn release(&mut self) {
            self.daemon.far().hold = None;
            self.daemon.moved.notify_all();
        }

        /// The same, and until all that was asked of a machine has come back.
        fn release_and_drain(&mut self) {
            self.release();
            self.wait("something is still out", |_| {
                crate::ui::host_ops::all_done()
            });
            self.update(|_, _, _| ());
        }

        /// A tab of its own for an SSH pane that is connected to `host`.
        fn ssh_tab(&mut self, pane_id: u64, host: &str) {
            let daemon = self.daemon.clone();
            daemon.far().conns.insert(pane_id, host.into());
            self.update(|app, window, cx| {
                let (view, mut pane) = quiet_test_ssh_pane_with(pane_id, spec(host), window, cx);
                connected(&mut pane, host);
                daemon.far().streams.push(pane);
                app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(view))));
            });
        }

        /// A second tab, pane 2 on `db`, with the file there open and edited.
        /// Answers with the two files, the one on `web` first.
        fn and_one_on_db(&mut self) -> [BufferId; 2] {
            let on_web = self.id;
            self.edit("for web\n");
            self.ssh_tab(2, "db");
            self.update(|app, _, _| app.active = 1);
            self.open_the_file();
            assert_eq!(self.text(), "as db has it\n");
            self.edit("for db\n");
            [on_web, self.id]
        }

        /// The daemon was restarted, and has given pane ids out anew: these.
        fn restart(&mut self, panes: &[(u64, Option<&str>)]) {
            let ended = {
                let mut far = self.daemon.far();
                far.restarts += 1;
                std::mem::take(&mut far.streams)
            };
            self.put_in_tabs(panes);
            drop(ended);
        }

        /// Each tab has one pane by now, with this id, on this server or a
        /// plain shell. All are connected by the time the window shows any.
        fn put_in_tabs(&mut self, panes: &[(u64, Option<&str>)]) {
            let daemon = self.daemon.clone();
            let views = self.update(|_, window, cx| {
                let mut views = Vec::new();
                for (id, server) in panes {
                    let (view, mut pane) = match server {
                        Some(host) => quiet_test_ssh_pane_with(*id, spec(host), window, cx),
                        None => quiet_test_pane(*id, window, cx),
                    };
                    if let Some(host) = server {
                        connected(&mut pane, host);
                    }
                    daemon.far().streams.push(pane);
                    views.push((view, server.is_some()));
                }
                views
            });
            self.wait("the panes never connected", |s| {
                views.iter().all(|(view, ssh)| {
                    let phase = view.read_with(&s.vcx, |view, _| view.ssh_phase());
                    !ssh || matches!(phase, Some(SshPhase::Connected))
                })
            });
            daemon.far().conns = panes
                .iter()
                .filter_map(|(id, server)| Some((*id, server.as_ref()?.to_string())))
                .collect();
            self.update(|app, _, _| {
                for (tab, (view, _)) in app.tabs.iter_mut().zip(views) {
                    tab.pane = Pane::leaf(PaneSlot::Ready(view));
                }
            });
        }

        /// The machine's own record of pane `id`, which may be another
        /// window's: an SSH pane on `server`.
        fn on_record(&mut self, id: u64, server: &str) {
            self.update(|_, _, cx| {
                let record = serde_json::json!({ "id": id, "ssh_spec": spec(server) });
                let mut machine = tty7_core::core::machine::Machine::default();
                machine.panes.push(serde_json::from_value(record).unwrap());
                MachineMirrors::install(cx, HostId::LOCAL, machine);
            });
        }

        fn save_each(&mut self, files: [BufferId; 2]) {
            for id in files {
                self.id = id;
                self.save();
                self.settle();
            }
        }

        /// The SSH pane of the first tab, out of its split and into a tab of
        /// its own, as dragging it there does.
        fn drag_the_ssh_pane_out(&mut self) {
            let ssh = self.ssh_pane(0);
            self.update(|app, _, _| {
                app.tabs[0].pane.close_leaf(ssh.entity_id());
                app.tabs.push(Tab::new(Pane::leaf(PaneSlot::Ready(ssh))));
            });
        }

        /// Save As, On This Computer, and then `to` in the native panel.
        fn save_here(&mut self, to: &Path) {
            let id = self.id;
            self.update(|app, window, cx| app.editor_save_as(id, false, window, cx));
            assert_eq!(self.bar().as_deref(), Some(FILE));
            self.press_save_here(to);
        }

        /// The same, with the path bar up already.
        fn press_save_here(&mut self, to: &Path) {
            let button = self.vcx.debug_bounds("editor-save-as-here");
            let at = button.expect("the bar has the button").center();
            self.vcx.simulate_click(at, gpui::Modifiers::none());
            let to = to.to_path_buf();
            self.vcx.simulate_new_path_selection(move |_| Some(to));
            self.wait("the file never got here", |s| !s.dirty());
        }

        fn save_as(&mut self, path: &str) {
            let id = self.id;
            self.update(|app, window, cx| {
                let kind = BarKind::SaveAs {
                    id,
                    then_close: false,
                };
                app.editor_open_bar(kind, path.into(), window, cx);
                app.editor_submit_bar(window, cx);
            });
        }

        fn bar(&mut self) -> Option<String> {
            self.update(|app, _, cx| {
                let bar = app.editor.bar.as_ref()?;
                Some(bar.input.read(cx).value().to_string())
            })
        }

        fn text(&mut self) -> String {
            let id = self.id;
            self.update(|app, _, cx| app.buffer(id).unwrap().input.read(cx).text().to_string())
        }

        fn answer(&mut self, answer: &str) {
            self.vcx.simulate_prompt_answer(answer);
            self.vcx.run_until_parked();
        }

        /// The file on `server`, as somebody else leaves it.
        fn someone_writes(&mut self, server: &str, path: &str, text: &str) {
            let mut far = self.daemon.far();
            far.clock += 1;
            let mtime = far.clock;
            let file = (server.to_string(), path.to_string());
            far.files.insert(file, (text.into(), mtime));
        }

        fn on_server(&mut self, server: &str, path: &str) -> String {
            let file = (server.to_string(), path.to_string());
            self.daemon.far().files[&file].0.clone()
        }

        fn split_with_a_shell(&mut self) {
            let daemon = self.daemon.clone();
            self.update(|app, window, cx| {
                let (shell, stream) = quiet_test_pane(5, window, cx);
                let first = app.tabs[0].pane.first_leaf().unwrap().entity_id();
                assert!(app.tabs[0].pane.split_leaf(
                    first,
                    Axis::Horizontal,
                    false,
                    PaneSlot::Ready(shell)
                ));
                daemon.far().streams.push(stream);
            });
        }

        fn close(&mut self, pane: &Entity<TerminalView>) {
            let handle = pane.read_with(&self.vcx, |view, _| view.focus_handle.clone());
            self.update(|_, window, cx| window.focus(&handle, cx));
            self.vcx.dispatch_action(CloseActiveTab);
            self.vcx.run_until_parked();
        }

        fn panes(&mut self) -> usize {
            self.update(|app, _, _| app.tabs.iter().map(|t| t.pane.leaves().len()).sum())
        }

        fn writes(&mut self) -> Vec<(u64, String)> {
            self.daemon.far().writes.clone()
        }

        fn dirty(&mut self) -> bool {
            let id = self.id;
            self.update(|app, _, _| app.buffer(id).unwrap().dirty)
        }

        fn toasts(&mut self) -> usize {
            self.vcx.update(|window, cx| window.notifications(cx).len())
        }
    }

    #[gpui::test]
    fn a_file_is_saved_through_the_pane_that_took_its_place(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.drop_connection(1);
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
        assert!(!s.dirty());

        // And again: the pane it is on now is no more lasting than the first.
        s.edit("mine, later\n");
        s.drop_connection(11);
        s.reconnect_to(spec("web"));
        s.moved_to(12);
        s.save();
        s.settle();
        assert_eq!(s.on_server("web", FILE), "mine, later\n");
        assert_eq!(s.toasts(), 0);
    }

    #[gpui::test]
    fn a_change_made_during_the_outage_is_asked_about_first(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.drop_connection(1);
        s.someone_writes("web", FILE, "theirs\n");
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.save();
        s.settle();
        assert!(s.vcx.has_pending_prompt());
        assert_eq!(s.writes(), []);
        assert_eq!(s.on_server("web", FILE), "theirs\n");
        s.answer("Overwrite");
        s.settle();
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
    }

    /// The panes here all lead to a server that has a file by that name and
    /// would take the write.
    #[gpui::test]
    fn a_file_is_never_moved_to_another_server(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.drop_connection(1);
        let old = s.host();
        let other = |edit: fn(&mut NativeSshSpec)| {
            let mut spec = spec("web");
            edit(&mut spec);
            spec
        };
        for elsewhere in [
            spec("db"),
            other(|spec| spec.user = "root".into()),
            other(|spec| spec.port = 2222),
            other(|spec| spec.jump = Some(Box::new(self::spec("bastion")))),
            other(|spec| spec.proxy = SshProxy::Command("nc %h %p".into())),
        ] {
            s.reconnect_to(elsewhere);
            s.wait_connected();
            assert!(s.host() == old);
            s.save();
            s.settle();
        }
        assert_eq!(s.writes(), []);
        assert!(s.dirty());
        assert!(!s.vcx.has_pending_prompt());
        assert_eq!(s.on_server("db", FILE), "as db has it\n");
    }

    /// The same address dialled from another machine can be another server.
    #[gpui::test]
    fn a_file_is_never_moved_to_a_pane_of_a_remote_workspace(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let old = s.host();
        s.ssh_tab(2, "web");
        s.update(|app, _, cx| {
            app.tabs[1].pane.terminals()[0].update(cx, |view, _| {
                view.set_workspace(Some(crate::terminal::PaneWorkspace {
                    workspace: crate::core::session::WorkspaceId::new(),
                    target: crate::core::session::RemoteTarget::Wsl {
                        distro: "Ubuntu".into(),
                    },
                    spec: Err("not over SSH".into()),
                    label: None,
                    resize_echo: false,
                    size_lease: false,
                }))
            })
        });
        let theirs = s.update(|app, _, _| app.tabs[1].pane.terminals()[0].clone());
        s.wait("the pane never connected", |s| {
            theirs.read_with(&s.vcx, |view, _| {
                matches!(view.ssh_phase(), Some(SshPhase::Connected))
            })
        });
        let ssh = s.ssh_pane(0);
        s.lose(&ssh);
        assert!(s.host() == old);
    }

    /// Restarting the daemon gives pane ids out from the start again, so the
    /// one a file was opened through can come back as a pane on another server.
    /// The save comes before the window has been drawn with it.
    #[gpui::test]
    fn a_pane_id_that_comes_back_on_another_server_is_not_followed(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.ssh_tab(1, "db");
        let id = s.id;
        s.update(|app, window, cx| {
            let restarted = app.tabs.pop().unwrap();
            app.tabs[0].pane = restarted.pane;
            app.editor_save_file(id, false, true, window, cx);
        });
        s.settle();
        assert_eq!(s.writes(), []);
        assert!(s.dirty());
        assert!(!s.vcx.has_pending_prompt(), "a conflict with a file on db");

        s.ssh_tab(2, "web");
        s.moved_to(2);
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(2, "mine\n".to_string())]);
        assert_eq!(s.on_server("db", FILE), "as db has it\n");
    }

    /// The pane is in its tab yet, to be connected again, and no other window
    /// has said what has its id by now.
    #[gpui::test]
    fn a_file_of_an_ended_session_is_not_saved_on_the_server_that_got_its_id(
        cx: &mut TestAppContext,
    ) {
        let mut s = Open::new(cx);
        let ended = {
            let mut far = s.daemon.far();
            far.restarts += 1;
            far.conns = HashMap::from([(1, "db".to_string())]);
            std::mem::take(&mut far.streams)
        };
        drop(ended);
        let pane = s.ssh_pane(0);
        s.wait("the pane is over", |s| {
            pane.read_with(&s.vcx, |view, _| view.ssh_disconnected())
        });
        s.save();
        s.settle();
        assert_eq!(s.writes(), []);
        assert_eq!(s.on_server("db", FILE), "as db has it\n");
        assert!(s.dirty());
        assert_eq!(s.toasts(), 1, "and says so");

        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
    }

    /// What was asked through the pane can be answered before the window has
    /// been drawn, too.
    #[gpui::test]
    fn an_answer_from_a_pane_id_that_came_back_is_told_by_then(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let (id, asked) = (s.id, s.host());
        s.ssh_tab(1, "db");
        s.update(|app, _, cx| {
            assert!(!app.editor_host_moved(id, asked, cx));
            let restarted = app.tabs.pop().unwrap();
            app.tabs[0].pane = restarted.pane;
            assert!(app.editor_host_moved(id, asked, cx));
        });
    }

    /// Each file's own pane id now leads to the other one's server.
    #[gpui::test]
    fn files_stay_on_their_servers_when_pane_ids_change_places(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let files = s.and_one_on_db();
        s.restart(&[(2, Some("web")), (1, Some("db"))]);
        s.save_each(files);
        assert_eq!(s.on_server("web", FILE), "for web\n");
        assert_eq!(s.on_server("db", FILE), "for db\n");
        assert_eq!(s.writes().len(), 2);
        assert_eq!(s.toasts(), 0);
    }

    /// The pane the file on `db` had is one on `web` by now, where the other
    /// file goes, and nothing leads to `db`.
    #[gpui::test]
    fn a_file_does_not_go_along_with_one_that_took_its_pane_id(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let files = s.and_one_on_db();
        s.restart(&[(2, Some("web")), (5, None)]);
        s.save_each([files[1], files[0]]);
        assert_eq!(s.writes(), [(2, "for web\n".to_string())]);
        s.id = files[1];
        assert!(s.dirty());
        assert_eq!(s.toasts(), 1, "and says so");

        s.ssh_tab(9, "db");
        s.moved_to(9);
        s.save();
        s.settle();
        assert_eq!(s.on_server("web", FILE), "for web\n");
        assert_eq!(s.on_server("db", FILE), "for db\n");
    }

    /// The pane is not in this window, but the daemon has one by that id.
    #[gpui::test]
    fn a_pane_of_another_window_is_used_only_on_the_same_server(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.restart(&[(3, Some("web"))]);
        s.moved_to(3);
        // Moved to another window: it is still the pane the file goes through.
        s.put_in_tabs(&[(5, None)]);
        s.daemon.far().conns.insert(3, "web".into());
        s.on_record(3, "web");
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(3, "mine\n".to_string())]);

        s.edit("mine, later\n");
        s.daemon.far().conns.insert(3, "db".into());
        s.on_record(3, "db");
        let id = s.id;
        s.update(|app, window, cx| app.editor_save_file(id, false, true, window, cx));
        s.settle();
        assert_eq!(s.writes().len(), 1);
        assert_eq!(s.on_server("db", FILE), "as db has it\n");
        assert!(s.dirty());
        assert_eq!(s.toasts(), 1, "and says so");
    }

    /// The window attached to this pane instead of dialling it, so only the
    /// machine's own record says where it leads.
    #[gpui::test]
    fn a_pane_attached_to_after_a_restart_of_the_app_counts_too(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.drop_connection(1);
        let daemon = s.daemon.clone();
        daemon.far().conns.insert(7, "web".into());
        s.on_record(7, "web");
        s.update(|app, window, cx| {
            let (view, mut pane) = quiet_test_pane(7, window, cx);
            connected(&mut pane, "web");
            daemon.far().streams.push(pane);
            app.tabs[0].pane = Pane::leaf(PaneSlot::Ready(view));
        });
        s.moved_to(7);
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(7, "mine\n".to_string())]);
    }

    fn save_across_the_move(held: &'static str, cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.hold(held, 1);
        s.save();
        s.held();
        s.drop_connection(1);
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.release();
        s.settle();
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
        assert!(!s.dirty());
        assert_eq!(s.toasts(), 0);
    }

    #[gpui::test]
    fn a_save_whose_check_fails_on_the_old_connection_moves(cx: &mut TestAppContext) {
        save_across_the_move("stat", cx);
    }

    #[gpui::test]
    fn a_save_whose_write_fails_on_the_old_connection_moves(cx: &mut TestAppContext) {
        save_across_the_move("write", cx);
    }

    #[gpui::test]
    fn a_close_waiting_for_saves_goes_on_after_the_move(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.id = s.open_another();
        s.edit("more of mine\n");
        s.split_with_a_shell();
        let ssh = s.ssh_pane(0);
        s.close(&ssh);
        s.hold("write", 1);
        s.answer("Save All");
        s.all_held(2);
        s.lose(&ssh);
        s.ssh_tab(2, "web");
        s.moved_to(2);
        s.release();
        s.wait("the pane never closed", |s| s.panes() == 2);
        assert_eq!(s.writes().len(), 2);
        assert_eq!(s.on_server("web", FILE), "mine\n");
        assert_eq!(s.on_server("web", MORE), "more of mine\n");
        assert_eq!(s.toasts(), 0);
    }

    /// The save is stuck, and so is the server for any other path on it.
    #[gpui::test]
    fn a_close_goes_on_once_the_file_is_saved_on_this_computer(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("notes.txt");
        s.split_with_a_shell();
        let ssh = s.ssh_pane(0);
        s.close(&ssh);
        s.hold("write", 1);
        s.answer("Save");
        s.held();
        s.lose(&ssh);
        s.save_as("/srv/copy.txt");
        s.wait("the bar never came back", |s| s.bar().is_some());
        assert_eq!(s.panes(), 2);
        // What says that it was not checked lies over the button for a while.
        assert_eq!(s.toasts(), 1);
        s.vcx.executor().advance_clock(Duration::from_secs(6));
        s.wait("the toast stayed", |s| s.toasts() == 0);
        s.press_save_here(&here);
        s.wait("the pane never closed", |s| s.panes() == 1);
        assert_eq!(std::fs::read_to_string(&here).unwrap(), "mine\n");
    }

    fn reload_across_the_move(held: &'static str, cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let id = s.id;
        s.someone_writes("web", FILE, "theirs\n");
        s.hold(held, 1);
        s.update(|app, window, cx| app.editor_reload_from_disk(id, true, window, cx));
        s.held();
        s.drop_connection(1);
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.release();
        s.wait("the file was never read again", |s| s.text() == "theirs\n");
        assert!(!s.dirty());
        // Read together with its time, or this would be taken for a conflict.
        s.edit("mine\n");
        s.save();
        s.settle();
        assert!(!s.vcx.has_pending_prompt());
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
    }

    #[gpui::test]
    fn a_reload_that_fails_on_the_old_connection_moves(cx: &mut TestAppContext) {
        reload_across_the_move("read", cx);
    }

    #[gpui::test]
    fn a_reload_whose_check_fails_on_the_old_connection_moves(cx: &mut TestAppContext) {
        reload_across_the_move("stat", cx);
    }

    /// They were not there when the banner asked about the ones that were.
    #[gpui::test]
    fn a_reload_that_moves_leaves_the_edits_made_since(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let id = s.id;
        s.someone_writes("web", FILE, "theirs\n");
        s.hold("read", 1);
        s.update(|app, window, cx| app.editor_reload_from_disk(id, true, window, cx));
        s.held();
        s.edit("mine, later\n");
        s.drop_connection(1);
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.release();
        s.wait("the file was never read again", |s| {
            s.update(|app, _, _| {
                let conflict = app.buffer(id).unwrap().conflict;
                matches!(conflict, Some(DiskConflict::Changed(Some(_))))
            })
        });
        assert_eq!(s.text(), "mine, later\n");
        assert!(s.dirty());
    }

    /// Asking again needs neither the file in front nor the bar, and takes the
    /// focus from nothing.
    #[gpui::test]
    fn save_as_asks_again_where_the_old_connection_could_not_tell(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let taken = "/srv/taken.txt";
        s.someone_writes("web", taken, "theirs\n");
        s.open_another();
        s.hold("stat", 1);
        s.save_as(taken);
        s.held();
        s.drop_connection(1);
        s.reconnect_to(spec("web"));
        s.moved_to(11);
        s.update(|app, window, cx| {
            app.editor_activate(1, window, cx);
            app.editor_open_bar(BarKind::GoToLine, "7".into(), window, cx);
        });
        s.release();
        s.wait("nothing was asked", |s| s.vcx.has_pending_prompt());
        assert_eq!(s.bar().as_deref(), Some("7"));
        assert!(s.update(|app, window, cx| {
            let input = app.editor.bar.as_ref().unwrap().input.read(cx);
            input.focus_handle(cx).is_focused(window)
        }));
        assert_eq!(s.writes(), []);
        s.answer("Replace");
        s.settle();
        assert_eq!(s.writes(), [(11, "mine\n".to_string())]);
        assert_eq!(s.on_server("web", taken), "mine\n");
        assert_eq!(s.toasts(), 0);
    }

    /// The check comes back from `db`, which has the number of the old pane by
    /// now. The file is `on` one of the two.
    fn save_as_checked_on_another_server(on: &str, cx: &mut TestAppContext) -> Open {
        let mut s = Open::new(cx);
        s.someone_writes(on, "/srv/taken.txt", "theirs\n");
        s.hold("stat", 1);
        s.save_as("/srv/taken.txt");
        s.held();
        s.restart(&[(2, Some("web"))]);
        s.daemon.far().conns.insert(1, "db".into());
        s.moved_to(2);
        s.release();
        s
    }

    #[gpui::test]
    fn a_path_another_server_calls_free_is_not_written_over(cx: &mut TestAppContext) {
        let mut s = save_as_checked_on_another_server("web", cx);
        s.wait("nothing was asked, or it was written over", |s| {
            s.vcx.has_pending_prompt() || !s.writes().is_empty()
        });
        assert_eq!(s.writes(), []);
        assert_eq!(s.on_server("web", "/srv/taken.txt"), "theirs\n");
        s.answer("Replace");
        s.settle();
        assert_eq!(s.writes(), [(2, "mine\n".to_string())]);
        assert_eq!(s.toasts(), 0);
    }

    #[gpui::test]
    fn a_path_only_another_server_has_a_file_at_is_free(cx: &mut TestAppContext) {
        let mut s = save_as_checked_on_another_server("db", cx);
        s.wait("nothing came of it", |s| {
            s.vcx.has_pending_prompt() || !s.dirty()
        });
        assert!(!s.vcx.has_pending_prompt(), "about a file on db");
        assert_eq!(s.writes(), [(2, "mine\n".to_string())]);
        assert_eq!(s.on_server("db", "/srv/taken.txt"), "theirs\n");
    }

    #[gpui::test]
    fn save_as_without_a_connection_leaves_the_path_to_try_again(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.drop_connection(1);
        s.save_as("/srv/copy.txt");
        s.wait("the bar never came back", |s| s.bar().is_some());
        assert_eq!(s.bar().as_deref(), Some("/srv/copy.txt"));
        assert_eq!(s.toasts(), 1);
        let id = s.id;
        let path = s.update(|app, _, _| app.buffer(id).unwrap().path.clone());
        assert_eq!(path, Path::new(FILE), "it is still the file it was");
    }

    /// Something else has been brought up since, and the path is let go: with
    /// it goes the close that waited for the file to be saved there.
    #[gpui::test]
    fn a_path_that_was_not_checked_does_not_come_back_over_anything(cx: &mut TestAppContext) {
        type Leave = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>);
        let mut s = Open::new(cx);
        s.open_another();
        let id = s.id;
        let ways: [(Option<&str>, Leave); 3] = [
            (Some(""), |app, window, cx| {
                app.editor_go_to_line(window, cx)
            }),
            (None, |app, window, cx| app.editor_activate(1, window, cx)),
            (None, |app, window, cx| app.toggle_code_panel(window, cx)),
        ];
        for (n, (bar, leave)) in ways.into_iter().enumerate() {
            s.daemon.far().conns.insert(1, "web".into());
            s.update(|app, window, cx| app.editor_activate(0, window, cx));
            s.hold("stat", 1);
            s.save_as("/srv/copy.txt");
            s.held();
            s.update(|app, window, cx| {
                app.editor.waiters.push(SaveWaiter {
                    ids: vec![id],
                    then: AfterUnsaved::CloseFiles(app.tabs[0].tree_id.get(), vec![id]),
                });
                leave(app, window, cx)
            });
            s.drop_connection(1);
            s.release_and_drain();
            assert_eq!(s.bar().as_deref(), bar);
            assert!(s.update(|app, _, _| app.editor.waiters.is_empty()));
            assert_eq!(s.toasts(), n + 1, "and says so");
        }
    }

    /// With the last save still out on a connection that does not answer.
    #[gpui::test]
    fn a_file_is_saved_on_this_computer_without_its_server(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("notes.txt");
        s.hold("write", 1);
        s.save();
        s.held();
        s.save_here(&here);
        assert_eq!(std::fs::read_to_string(&here).unwrap(), "mine\n");
        assert_eq!(s.bar(), None);
        assert!(s.host().is_local());

        // What the server says in the end is no longer about this file.
        s.edit("mine, later\n");
        s.release_and_drain();
        assert_eq!(s.writes(), [(1, "mine\n".to_string())]);
        s.save();
        s.settle();
        assert!(!s.vcx.has_pending_prompt());
        assert_eq!(std::fs::read_to_string(&here).unwrap(), "mine, later\n");
        assert_eq!(s.toasts(), 0);
    }

    #[gpui::test]
    fn a_reload_from_the_server_does_not_reach_a_file_saved_here(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let id = s.id;
        let dir = tempfile::tempdir().unwrap();
        s.hold("read", 1);
        s.update(|app, window, cx| app.editor_reload_from_disk(id, true, window, cx));
        s.held();
        s.save_here(&dir.path().join("notes.txt"));
        s.release_and_drain();
        assert_eq!(s.text(), "mine\n");
    }

    /// It could not even be written here, so nothing but the machine tells the
    /// two apart.
    #[gpui::test]
    fn a_reload_from_the_server_does_not_reach_the_same_path_here(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let id = s.id;
        let path = PathBuf::from(format!("{NOT_HERE}/notes.txt"));
        s.update(|app, _, _| app.buffer_mut(id).unwrap().path = path.clone());
        s.hold("stat", 1);
        s.update(|app, window, cx| app.editor_reload_from_disk(id, true, window, cx));
        s.held();
        s.update(|app, window, cx| app.editor_save_as(id, false, window, cx));
        s.update(|app, window, cx| app.editor_save_as_here(window, cx));
        s.vcx.simulate_new_path_selection(move |_| Some(path));
        s.wait("the save never failed", |s| s.toasts() == 1);
        assert!(s.host().is_local());
        s.release_and_drain();
        // And whatever that has asked for in turn.
        s.release_and_drain();
        let conflict = s.update(|app, _, _| app.buffer(id).unwrap().conflict);
        assert_eq!(conflict, None, "it was looked for here");
        assert_eq!(s.text(), "mine\n");
    }

    #[gpui::test]
    fn a_path_checked_too_late_is_not_saved_to_on_this_computer(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("notes.txt");
        s.hold("stat", 1);
        s.save_as(&format!("{NOT_HERE}/late.txt"));
        s.held();
        s.save_here(&here);
        s.release_and_drain();
        s.edit("mine, later\n");
        s.save();
        s.settle();
        assert_eq!(std::fs::read_to_string(&here).unwrap(), "mine, later\n");
        assert_eq!(s.bar(), None);
        assert_eq!(s.toasts(), 0);
    }

    /// The question is about the file on the server, and by the time it is
    /// answered this is a file on this computer.
    #[gpui::test]
    fn replace_answered_too_late_replaces_nothing_on_this_computer(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().join("notes.txt");
        let taken = format!("{NOT_HERE}/taken.txt");
        s.someone_writes("web", &taken, "theirs\n");
        let id = s.id;
        s.update(|app, window, cx| app.editor_save_as(id, false, window, cx));
        // The native panel is up, and the bar behind it still answers.
        s.update(|app, window, cx| app.editor_save_as_here(window, cx));
        s.save_as(&taken);
        s.wait("nothing was asked", |s| s.vcx.has_pending_prompt());
        let to = here.clone();
        s.vcx.simulate_new_path_selection(move |_| Some(to));
        s.wait("the file never got here", |s| !s.dirty());
        s.answer("Replace");
        s.settle();
        let path = s.update(|app, _, _| app.buffer(id).unwrap().path.clone());
        assert_eq!(path, here);
        assert_eq!(s.toasts(), 0, "nothing was tried at the other path");
        assert_eq!(s.writes(), []);
    }

    #[gpui::test]
    fn closing_the_only_pane_a_file_is_reached_through_asks(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.split_with_a_shell();
        let ssh = s.ssh_pane(0);
        s.close(&ssh);
        assert!(s.vcx.has_pending_prompt(), "the edit would be stranded");
        assert_eq!(s.panes(), 2);
        s.answer("Cancel");
        assert_eq!(s.panes(), 2);

        s.close(&ssh);
        s.answer("Save");
        s.wait("the pane never closed", |s| s.panes() == 1);
        assert_eq!(s.writes(), [(1, "mine\n".to_string())]);
        assert!(!s.dirty(), "the file stays open");
    }

    /// It can be reconnected, and closed it cannot.
    #[gpui::test]
    fn a_pane_that_lost_its_connection_is_asked_about_too(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.split_with_a_shell();
        let ssh = s.ssh_pane(0);
        s.lose(&ssh);
        s.close(&ssh);
        assert!(s.vcx.has_pending_prompt());
        s.answer("Discard");
        assert_eq!(s.panes(), 1);
    }

    #[gpui::test]
    fn a_pane_the_file_can_do_without_closes_unasked(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.split_with_a_shell();
        s.ssh_tab(2, "web");
        let ssh = s.ssh_pane(0);
        s.close(&ssh);
        assert!(!s.vcx.has_pending_prompt(), "pane 2 leads there as well");
        assert_eq!(s.panes(), 2);
        s.moved_to(2);
        s.save();
        s.settle();
        assert_eq!(s.writes(), [(2, "mine\n".to_string())]);

        s.edit("mine, later\n");
        s.split_with_a_shell();
        let shell = s.update(|app, _, _| app.tabs[0].pane.terminals()[1].clone());
        s.close(&shell);
        assert!(!s.vcx.has_pending_prompt(), "a shell is no way to it");
        assert_eq!(s.panes(), 2);
    }

    /// As in the window of a remote workspace. The pane the file was opened
    /// through is all there is to go by.
    #[gpui::test]
    fn a_file_whose_server_cannot_be_told_goes_by_its_pane(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        let id = s.id;
        s.update(|app, _, _| {
            let sftp = &mut app.buffer_mut(id).unwrap().sftp;
            sftp.as_mut().unwrap().server = None;
        });
        s.split_with_a_shell();
        s.ssh_tab(2, "web");
        let ssh = s.ssh_pane(0);
        s.close(&ssh);
        assert!(s.vcx.has_pending_prompt());
        s.answer("Cancel");
        let old = s.host();
        s.lose(&ssh);
        assert!(s.host() == old, "nor is it moved");
    }

    /// The tab that shows the file is not the one its pane is in.
    #[gpui::test]
    fn closing_the_tab_a_file_is_reached_through_asks(cx: &mut TestAppContext) {
        let mut s = Open::new(cx);
        s.split_with_a_shell();
        s.drag_the_ssh_pane_out();
        s.update(|app, window, cx| app.close_other_tabs(0, window, cx));
        assert!(!s.vcx.has_pending_prompt());
        assert_eq!(s.panes(), 2, "a bulk close leaves the tab alone");
        s.update(|app, window, cx| app.close_tab(1, window, cx));
        assert!(s.vcx.has_pending_prompt());
        s.answer("Save");
        s.wait("the tab never closed", |s| s.panes() == 1);
        assert_eq!(s.writes(), [(1, "mine\n".to_string())]);
    }
}
