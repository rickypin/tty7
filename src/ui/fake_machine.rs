//! A machine for tests to connect to.
//!
//! tty7's local daemon is played by a thread on this process's own scratch
//! endpoint, which takes every route to the one machine behind it. A control
//! connection there is served for real, out of a machine tree of its own; its
//! panes are numbers that can be started, listed, attached to and killed.

#![cfg(test)]

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gpui::TestAppContext;
use tty7_core::core::machine::{MACHINE_FILE, MachineStore, PaneSeed, TabId};
use tty7_core::daemon::control::{ControlClient, ControlClientMsg, ControlHello, ControlRequest};
use tty7_core::host::local::LocalHost;
use tty7_core::host::server::{AttachRegistry, Services, serve_halves_with, serve_with};

use crate::core::session::{
    RemoteRef, RemoteTarget, WindowView, WindowViews, WorkspaceId, WorkspaceStore,
};
use crate::daemon::protocol::{
    ClientMsg, DaemonMsg, DaemonVersion, PaneInfo, RemoteContext, RemoteKind, WinSize, read_frame,
    write_frame,
};
use crate::daemon::router::{ROUTE_KIND, RouteAck, RouteChannel, RouteHeader, RouteTarget};
use crate::daemon::transport::{self, Stream};
use crate::terminal::view::quiet_test_pane;
use crate::ui::app::Tab;
use crate::ui::app::quit_gpui_tests::{Win, open_window};
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::remote_workspace::{pane_workspace_for, panes_of};
use crate::ui::windows::WindowRegistry;

/// The first pane it is asked to start.
pub(crate) const STARTED: u64 = 9000;

pub(crate) struct FakeMachine {
    tree: Arc<MachineStore>,
    attachments: Arc<AttachRegistry>,
    state: Arc<Mutex<State>>,
    dir: tempfile::TempDir,
}

#[derive(Default)]
struct State {
    /// The control connections that are up, to be cut.
    links: HashMap<usize, Stream>,
    /// Control connections there have been.
    linked: usize,
    /// Routes asked for so far, panes' included.
    routes: usize,
    /// The SSH ports they were asked for with.
    ports: Vec<u16>,
    /// What the next routes are refused with.
    refusals: Vec<String>,
    /// No route leads to it.
    away: bool,
    /// How many more lead to its panes, if there is an end to them.
    pane_routes: Option<usize>,
    running: BTreeSet<u64>,
    /// How many it was asked to start.
    started: u64,
    /// The ones it says it does not run.
    refused: BTreeSet<u64>,
    /// The ones of them that are SSH connections of its own, and to where.
    ssh: HashMap<u64, String>,
    /// Panes a client is attached to right now.
    attached: Vec<u64>,
    /// What was typed into which of them.
    typed: Vec<(u64, String)>,
    /// The far ends of panes not connected to anything yet.
    unconnected: Vec<Stream>,
    /// What it was asked for, in that order.
    asked: Vec<String>,
    /// What comes in between, before it answers the next request of that name.
    interruption: Option<(&'static str, Interruption)>,
}

type Interruption = Box<dyn FnOnce() + Send>;

impl FakeMachine {
    pub(crate) fn new() -> Self {
        crate::core::config::pin_test_config_dir();
        // gpui's test executor runs background work on the test's own thread,
        // which a window would register as the UI thread; the first one
        // registered stays, so let it be one that is gone.
        let _ = std::thread::spawn(tty7_core::host::register_ui_thread).join();
        transport::remove_stale_endpoint();
        let listener = transport::bind().expect("the scratch endpoint");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tree")).unwrap();
        let machine = Self {
            tree: MachineStore::open(dir.path().join("tree").join(MACHINE_FILE)),
            attachments: Arc::default(),
            state: Arc::default(),
            dir,
        };
        let (state, services) = (machine.state.clone(), machine.services());
        let services = Mutex::new(services);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = state.clone();
                let services = services.lock().unwrap().again();
                std::thread::spawn(move || serve(stream, &state, services));
            }
        });
        machine
    }

    fn services(&self) -> Shared {
        Shared {
            tree: self.tree.clone(),
            attachments: self.attachments.clone(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Its name to this client. Not an ssh alias: those resolve only where the
    /// ssh config of whoever runs the tests has them.
    pub(crate) fn target() -> RemoteTarget {
        RemoteTarget::Wsl {
            distro: "build-box".into(),
        }
    }

    /// A workspace there with one tab for each of `panes`, all of them running.
    pub(crate) fn workspace(&self, panes: &[u64]) -> WorkspaceId {
        let id = self.tree.workspace_create(None, None, None).unwrap().id;
        for pane in panes {
            open_pane(&self.tree, &self.state, id, *pane);
        }
        id
    }

    /// Another client opens a tab with `pane` in `workspace`.
    pub(crate) fn open(&self, workspace: WorkspaceId, pane: u64) {
        open_pane(&self.tree, &self.state, workspace, pane);
    }

    /// The tab `pane` is in there. A tab of a window has to go by that id, or it
    /// is one more with the same pane to the machine.
    pub(crate) fn tab_of(&self, pane: u64) -> Option<TabId> {
        let workspaces = self.tree.machine().workspaces;
        let mut tabs = workspaces.iter().flat_map(|w| &w.tabs);
        tabs.find(|tab| tab.root.contains(pane)).map(|tab| tab.id)
    }

    /// `pane` runs on this computer: its daemon is played here as well, and
    /// tells the panes of both apart by nothing but their numbers.
    pub(crate) fn run_locally(&self, pane: u64) {
        self.state().running.insert(pane);
    }

    /// The connections to its panes go by `pane_route`, an attach by `attach` and
    /// the pane's number or, turned down, by `refuse`, the start of a new one by
    /// `spawn`, and control requests by the names they have on the wire.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.state().asked.clone()
    }

    /// Does `then` while whoever asks for `what` next waits for the answer.
    pub(crate) fn before_answering(
        &self,
        what: &'static str,
        then: impl FnOnce() + Send + 'static,
    ) {
        self.state().interruption = Some((what, Box::new(then)));
    }

    /// Another client opens `pane` while whoever asks for `what` next waits for
    /// the answer.
    pub(crate) fn open_before_answering(
        &self,
        what: &'static str,
        workspace: WorkspaceId,
        pane: u64,
    ) {
        let (tree, state) = (self.tree.clone(), self.state.clone());
        self.before_answering(what, move || open_pane(&tree, &state, workspace, pane));
    }

    pub(crate) fn has(&self, workspace: WorkspaceId) -> bool {
        self.tree.workspace(workspace).is_ok()
    }

    /// What `workspace` is called there.
    pub(crate) fn name(&self, workspace: WorkspaceId) -> Option<String> {
        self.tree.workspace(workspace).ok()?.name
    }

    pub(crate) fn delete(&self, workspace: WorkspaceId) {
        self.tree.workspace_delete(workspace, None).unwrap();
    }

    /// Nothing can be changed in its tree from here on: it has nowhere to
    /// store it.
    pub(crate) fn lose_its_disk(&self) {
        let tree = self.dir.path().join("tree");
        let _ = std::fs::remove_dir_all(&tree);
        std::fs::write(&tree, "").unwrap();
    }

    pub(crate) fn running(&self) -> Vec<u64> {
        self.state().running.iter().copied().collect()
    }

    /// `pane` is an SSH connection that tty7 there made to `host`.
    pub(crate) fn connects(&self, pane: u64, host: &str) {
        self.state().ssh.insert(pane, host.into());
    }

    /// Whoever attaches to `pane` is told that it does not run.
    pub(crate) fn refuse_attaches_to(&self, pane: u64) {
        self.state().refused.insert(pane);
    }

    pub(crate) fn attached(&self) -> Vec<u64> {
        self.state().attached.clone()
    }

    /// What has been typed into `pane` so far.
    pub(crate) fn typed_into(&self, pane: u64) -> String {
        let typed = &self.state().typed;
        let here = typed.iter().filter(|(id, _)| *id == pane);
        here.map(|(_, typed)| typed.as_str()).collect()
    }

    pub(crate) fn routes(&self) -> usize {
        self.state().routes
    }

    /// The SSH port of every route so far that leads there over SSH.
    pub(crate) fn dialled_ports(&self) -> Vec<u16> {
        self.state().ports.clone()
    }

    pub(crate) fn refuse_the_next(&self, why: &str) {
        self.state().refusals.insert(0, why.into());
    }

    /// The network between here and the machine goes down, or is up again.
    pub(crate) fn set_away(&self, away: bool) {
        self.state().away = away;
        if away {
            self.cut_links();
        }
    }

    /// Its panes cannot be reached, though the machine answers.
    pub(crate) fn lose_its_panes(&self) {
        self.lose_its_panes_after(0);
    }

    /// The same once `routes` more connections have been made to them.
    pub(crate) fn lose_its_panes_after(&self, routes: usize) {
        self.state().pane_routes = Some(routes);
    }

    /// The control connections are lost while whoever asks for `what` next
    /// waits for the answer.
    pub(crate) fn cut_before_answering(&self, what: &'static str) {
        let state = self.state.clone();
        self.before_answering(what, move || cut(&state.lock().unwrap()));
    }

    /// How many control connections are up.
    pub(crate) fn links(&self) -> usize {
        self.state().links.len()
    }

    pub(crate) fn cut_links(&self) {
        cut(&self.state());
    }

    /// A window here on `workspace`, with a tab for each of `panes`, and the id
    /// the workspace has here. Nobody has connected to the machine yet.
    pub(crate) fn window_on(
        &self,
        cx: &mut TestAppContext,
        workspace: WorkspaceId,
        panes: &[u64],
    ) -> (Win, WorkspaceId) {
        let mut win = open_window(cx);
        win.vcx.update(|window, cx| {
            win.app.update(cx, |app, _| app.tabs.clear());
            for pane in panes {
                let (view, quiet) = quiet_test_pane(*pane, window, cx);
                self.state().unconnected.push(quiet);
                let tab = Tab::new(Pane::leaf(PaneSlot::Ready(view)));
                win.app.update(cx, |app, _| app.tabs.push(tab));
            }
        });
        let mut view = WindowView::on_remote(RemoteRef::new(Self::target(), workspace));
        view.open = true;
        let here = view.id;
        cx.update(|cx| {
            let views = WindowViews {
                views: vec![view],
                active: None,
            };
            WorkspaceStore::install_for_test(cx, views);
            let was = win.app.read(cx).workspace;
            WindowRegistry::rebind(cx, was, here);
            win.app.update(cx, |app, _| app.workspace = here);
            let route = pane_workspace_for(cx, here);
            for pane in panes_of(cx, here) {
                pane.update(cx, |pane, _| pane.set_workspace(route.clone()));
            }
        });
        (win, here)
    }

    /// Another client takes `workspace`, and holds it until it is let go of.
    pub(crate) fn taken_by(&self, name: &str, workspace: WorkspaceId) -> ControlClient {
        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let services = self.services().again().services();
        std::thread::spawn(move || serve_with(server, LocalHost::new(), services));
        let hello = ControlHello::gui(name, name);
        let client = ControlClient::over_unix(client, &hello, Box::new(|_| {})).unwrap();
        client
            .call(ControlRequest::WorkspaceAttach {
                id: workspace.to_string(),
            })
            .unwrap();
        client
    }

    /// Who holds `workspace`.
    pub(crate) fn holder(&self, workspace: WorkspaceId) -> Option<String> {
        let held = self.attachments.holder(&workspace.to_string());
        held.map(|(_, name)| name)
    }

    #[track_caller]
    pub(crate) fn wait_for(
        &self,
        cx: &mut TestAppContext,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(cx) {
            assert!(
                Instant::now() < deadline,
                "{what}: {} links, panes {:?}, {} routes",
                self.links(),
                self.attached(),
                self.routes()
            );
            cx.background_executor.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for FakeMachine {
    fn drop(&mut self) {
        transport::remove_stale_endpoint();
    }
}

struct Shared {
    tree: Arc<MachineStore>,
    attachments: Arc<AttachRegistry>,
}

impl Shared {
    fn again(&self) -> Self {
        Self {
            tree: self.tree.clone(),
            attachments: self.attachments.clone(),
        }
    }

    fn services(self) -> Services {
        let mut services = Services::with_machine(self.tree);
        services.attachments = self.attachments;
        services
    }
}

fn open_pane(tree: &MachineStore, state: &Mutex<State>, workspace: WorkspaceId, pane: u64) {
    let seed = PaneSeed::bare(pane);
    tree.tab_create(workspace, None, seed, None, None).unwrap();
    state.lock().unwrap().running.insert(pane);
}

fn cut(state: &State) {
    for link in state.links.values() {
        let _ = link.shutdown(std::net::Shutdown::Both);
    }
}

/// Before anything is done about it, so that a client that waits for one
/// answer before it asks for the next thing is on record in its own order.
fn note(state: &Mutex<State>, what: String) {
    let mut state = state.lock().unwrap();
    let interruption = state.interruption.take_if(|(at, _)| *at == what);
    state.asked.push(what);
    drop(state);
    if let Some((_, then)) = interruption {
        then();
    }
}

fn serve(mut stream: Stream, state: &Arc<Mutex<State>>, shared: Shared) -> io::Result<()> {
    let (mut kind, mut payload) = read_frame(&mut stream)?;
    if kind == ROUTE_KIND {
        let route: RouteHeader = serde_json::from_slice(&payload)?;
        let pane = route.channel == RouteChannel::Pane;
        if pane {
            note(state, "pane_route".into());
        }
        let error = {
            let mut state = state.lock().unwrap();
            state.routes += 1;
            if let RouteTarget::Ssh(spec) = &route.target {
                state.ports.push(spec.port);
            }
            let lost = match &mut state.pane_routes {
                Some(left) if pane => {
                    let none = *left == 0;
                    *left = left.saturating_sub(1);
                    none
                }
                _ => false,
            };
            let away = state.away || lost;
            let refusal = state.refusals.pop();
            refusal.or_else(|| away.then(|| "no route to host".into()))
        };
        let ack = serde_json::to_vec(&RouteAck {
            ok: error.is_none(),
            link: None,
            action: Some(route.action),
            error,
        })?;
        write_frame(&mut stream, ROUTE_KIND, &ack)?;
        (kind, payload) = read_frame(&mut stream)?;
    }
    if kind == tty7_core::daemon::control::kind::HELLO {
        return serve_control(stream, state, shared, (kind, payload));
    }
    match ClientMsg::from_frame(kind, payload)? {
        ClientMsg::Version => DaemonMsg::Version(DaemonVersion::current()).encode(&mut stream),
        ClientMsg::List => {
            let running = state.lock().unwrap().running.clone();
            let listed = running.into_iter().map(|pane_id| PaneInfo {
                pane_id,
                cwd: None,
                title: String::new(),
                osc_title: None,
                alive: true,
                owner: None,
            });
            DaemonMsg::PaneList(listed.collect()).encode(&mut stream)
        }
        ClientMsg::Kill { pane_id } => {
            state.lock().unwrap().running.remove(&pane_id);
            Ok(())
        }
        ClientMsg::Attach { pane_id, .. } if state.lock().unwrap().refused.contains(&pane_id) => {
            note(state, "refuse".into());
            DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut stream)
        }
        ClientMsg::Attach { pane_id, .. } => {
            note(state, format!("attach {pane_id}"));
            state.lock().unwrap().attached.push(pane_id);
            serve_pane(stream, state, pane_id);
            Ok(())
        }
        ClientMsg::Spawn { .. } => {
            note(state, "spawn".into());
            let pane_id = {
                let mut state = state.lock().unwrap();
                let pane_id = STARTED + state.started;
                state.started += 1;
                state.running.insert(pane_id);
                state.attached.push(pane_id);
                pane_id
            };
            let _ = DaemonMsg::Spawned { pane_id }.encode(&mut stream);
            serve_pane(stream, state, pane_id);
            Ok(())
        }
        other => Err(io::Error::other(format!("not played: {other:?}"))),
    }
}

/// Has a client on `pane_id` until it lets go. It is on record as attached from
/// before it had any answer, so that a test can stop right there.
fn serve_pane(mut stream: Stream, state: &Mutex<State>, pane_id: u64) {
    let size = WinSize {
        rows: 24,
        cols: 80,
        cell_w: 8,
        cell_h: 17,
    };
    // Past the replay with the second one, for whoever waits for the end of it.
    // The client can have hung up by then.
    let _ = DaemonMsg::Size(size).encode(&mut stream);
    let ssh = state.lock().unwrap().ssh.get(&pane_id).cloned();
    if let Some(host) = ssh {
        let far = RemoteContext {
            kind: RemoteKind::NativeSsh,
            argv: Vec::new(),
            target: host,
        };
        let _ = DaemonMsg::RemoteContext(Some(far)).encode(&mut stream);
    }
    let _ = DaemonMsg::Output(Vec::new()).encode(&mut stream);
    loop {
        match ClientMsg::read(&mut stream) {
            Err(_) | Ok(ClientMsg::Detach) => break,
            Ok(ClientMsg::Input(typed)) => {
                let typed = String::from_utf8_lossy(&typed).into_owned();
                state.lock().unwrap().typed.push((pane_id, typed));
            }
            Ok(_) => {}
        }
    }
    let attached = &mut state.lock().unwrap().attached;
    let ours = attached.iter().position(|id| *id == pane_id);
    attached.swap_remove(ours.unwrap());
}

fn serve_control(
    stream: Stream,
    state: &Arc<Mutex<State>>,
    shared: Shared,
    (kind, payload): (u8, Vec<u8>),
) -> io::Result<()> {
    let (read, mut noted) = Stream::pair()?;
    write_frame(&mut noted, kind, &payload)?;
    let id = {
        let mut state = state.lock().unwrap();
        state.linked += 1;
        let id = state.linked;
        state.links.insert(id, stream.try_clone()?);
        id
    };
    let (mut from, on_record) = (stream.try_clone()?, state.clone());
    std::thread::spawn(move || {
        while let Ok((kind, payload)) = read_frame(&mut from) {
            if let Ok(ControlClientMsg::Request { req, .. }) =
                ControlClientMsg::from_frame(kind, payload.clone())
            {
                note(&on_record, name_of(&req));
            }
            if write_frame(&mut noted, kind, &payload).is_err() {
                return;
            }
        }
    });
    let shutdown = Arc::new(stream.try_clone()?);
    let services = shared.services();
    let served = serve_halves_with(read, stream, shutdown, LocalHost::new(), services, "test");
    state.lock().unwrap().links.remove(&id);
    served
}

fn name_of(request: &ControlRequest) -> String {
    match serde_json::to_value(request).unwrap() {
        serde_json::Value::Object(named) => named.keys().next().cloned().unwrap(),
        named => named.as_str().unwrap_or_default().to_string(),
    }
}
