//! The real [`Backend`]: this machine's tty7 server, over its local sockets —
//! and through it, every machine it holds an SSH link to.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tty7_core::client::{ControlClient, PaneClient, PaneInput, PaneOutput};
use tty7_core::core::machine::{Machine, TabId};
use tty7_core::daemon::control::{
    ControlHello, ControlRequest, PaneAgentState, PaneSeed, ReplyOk, RouteInfo, WireError,
    WorkspaceId,
};
use tty7_core::daemon::protocol::{DaemonMsg, FEATURE_SIZE_LEASE, LeaseRequest, WinSize};
use tty7_core::daemon::router::RouteTarget;
use tty7_mobile_proto::{GridSize, TabCreated};

use crate::poller::Poller;
use crate::serve::{Backend, PaneFeed, PaneLeases, Remote};

/// How long a tree read waits on linked machines before reporting the slow
/// ones as they last were. A healthy link answers well inside it.
const REMOTE_BUDGET: Duration = Duration::from_millis(250);

type Snapshot = (Machine, Vec<PaneAgentState>);
/// One linked machine's routed control connection. Each has its own lock, so
/// a request stuck on one link never queues work for another.
type RoutedSlot = Arc<Mutex<Option<ControlClient>>>;

/// The size the gateway claims when it observes a pane. The daemon ignores it
/// for an observer — the pane keeps the size its window gave it — but the
/// message carries one.
const OBSERVE_SIZE: WinSize = WinSize {
    cols: 80,
    rows: 24,
    cell_w: 8,
    cell_h: 16,
};

/// The grid a tab started from the phone gets when the phone did not say. The
/// same the `tty7` CLI starts its shells at.
const NEW_TAB_SIZE: WinSize = WinSize {
    cols: 120,
    rows: 30,
    cell_w: 8,
    cell_h: 16,
};

pub struct Daemon {
    host: String,
    control: Mutex<Option<ControlClient>>,
    /// A control connection per linked machine, routed through the local
    /// server, by link key.
    remote: Mutex<HashMap<String, RoutedSlot>>,
    trees: Poller<Snapshot>,
}

impl Default for Daemon {
    fn default() -> Daemon {
        Daemon {
            host: crate::identity::name(),
            control: Mutex::new(None),
            remote: Mutex::new(HashMap::new()),
            trees: Poller::default(),
        }
    }
}

impl Daemon {
    fn hello(&self) -> ControlHello {
        let mut hello = ControlHello::host_rpc(
            format!("tty7-gateway-{}", std::process::id()),
            self.host.clone(),
        );
        // The gateway reads neither summaries nor logs, and the phone protocol
        // has no fields for them. Leave agent sessions, decision replies, and
        // the local input channel unnegotiated so a new daemon keeps sending
        // only baseline events on this control link.
        hello.features.retain(|f| {
            f != tty7_core::daemon::control::feature::AGENT_SESSIONS
                && f != tty7_core::daemon::control::feature::AGENT_SESSION_DECISIONS
                && f != tty7_core::daemon::control::feature::AGENT_SESSION_INPUT
        });
        hello
    }

    fn request(&self, req: ControlRequest) -> io::Result<ReplyOk> {
        let mut slot = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.as_ref().is_some_and(ControlClient::is_connected) {
            *slot = Some(ControlClient::connect(&self.hello())?);
        }
        let client = slot.as_ref().expect("connected just above");
        let reply = client.request(req);
        if reply.is_err() {
            *slot = None;
        }
        reply
    }

    fn routes(&self) -> io::Result<Vec<RouteInfo>> {
        match self.request(ControlRequest::Routes)? {
            ReplyOk::Routes(routes) => Ok(routes),
            other => Err(unexpected("Routes", &other)),
        }
    }

    /// Where to route for a linked machine — only over a link the desktop
    /// already holds. Routing to a down one would have the server dial it
    /// afresh, guessing at credentials the phone does not have.
    fn target(&self, key: &str) -> io::Result<RouteTarget> {
        let routes = self.routes()?;
        let route = routes
            .iter()
            .find(|r| r.key == key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no machine {key}")))?;
        if !route.connected {
            return Err(link_down(key));
        }
        route.target().map_err(io::Error::other)
    }

    fn slot(&self, key: &str) -> RoutedSlot {
        self.remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    fn request_on(&self, machine: Option<&str>, req: ControlRequest) -> io::Result<ReplyOk> {
        match machine {
            None => self.request(req),
            Some(key) => routed_request(&self.slot(key), || self.target(key), &self.hello(), req),
        }
    }

    fn panes_on(&self, machine: Option<&str>) -> io::Result<PaneClient> {
        match machine {
            None => Ok(PaneClient::local()),
            Some(key) => Ok(PaneClient::routed(self.target(key)?)),
        }
    }
}

/// A request over one linked machine's routed connection, dialing the route
/// (never the machine: the link is the desktop's) when there is none yet.
fn routed_request(
    slot: &Mutex<Option<ControlClient>>,
    target: impl FnOnce() -> io::Result<RouteTarget>,
    hello: &ControlHello,
    req: ControlRequest,
) -> io::Result<ReplyOk> {
    let mut client = slot.lock().unwrap_or_else(|e| e.into_inner());
    if !client.as_ref().is_some_and(ControlClient::is_connected) {
        *client = Some(ControlClient::routed(target()?, hello)?);
    }
    let reply = client.as_ref().expect("connected just above").request(req);
    if reply.is_err() {
        *client = None;
    }
    reply
}

fn read_tree(
    mut request: impl FnMut(ControlRequest) -> io::Result<ReplyOk>,
) -> io::Result<Snapshot> {
    let tree = match request(ControlRequest::MachineGet)? {
        ReplyOk::MachineTree(tree) => *tree,
        other => return Err(unexpected("MachineGet", &other)),
    };
    let agents = match request(ControlRequest::AgentStates)? {
        ReplyOk::AgentStates(agents) => agents,
        other => return Err(unexpected("AgentStates", &other)),
    };
    Ok((tree, agents))
}

fn has_pane(tree: &Machine, pane: u64) -> bool {
    let mut tabs = tree.workspaces.iter().flat_map(|ws| &ws.tabs);
    tabs.any(|tab| tab.root.contains(pane))
}

/// The two steps `tty7 tab new` takes: `spawn` a shell for the workspace, then
/// hang a tab on it. A shell that gets no tab shows up on neither the phone nor
/// the desktop, so it is told to `end`, or named when it may still be running.
fn tab_with_a_shell(
    workspace: WorkspaceId,
    cwd: Option<String>,
    mut request: impl FnMut(ControlRequest) -> io::Result<ReplyOk>,
    spawn: impl FnOnce() -> io::Result<u64>,
    end: impl FnOnce(u64) -> io::Result<()>,
) -> io::Result<TabCreated> {
    match request(ControlRequest::MachineGet)? {
        ReplyOk::MachineTree(tree) if tree.workspaces.iter().any(|ws| ws.id == workspace) => {}
        ReplyOk::MachineTree(_) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "that workspace is not there any more",
            ));
        }
        other => return Err(unexpected("MachineGet", &other)),
    }
    let pane = spawn()?;
    let create = ControlRequest::TabCreate {
        workspace,
        at: None,
        pane: PaneSeed {
            pane,
            cwd,
            ssh_spec: None,
            agent: None,
            shell: None,
        },
        tab: None,
    };
    let error = match request(create) {
        Ok(ReplyOk::TabTree(tab)) => {
            return Ok(TabCreated {
                tab_id: tab.id.to_string(),
                pane_id: pane,
            });
        }
        Ok(other) => unexpected("TabCreate", &other),
        Err(e) => e,
    };
    // Without an answer the tab may be there, and its shell in use. So may a
    // tab that somebody else put around the shell first, for which this one
    // was then refused.
    let nobodys = WireError::refused(&error)
        && matches!(
            request(ControlRequest::MachineGet),
            Ok(ReplyOk::MachineTree(tree)) if !has_pane(&tree, pane)
        );
    if nobodys && end(pane).is_ok() {
        return Err(error);
    }
    Err(io::Error::new(
        error.kind(),
        format!("{error} (the shell started for it may still be running, as pane %{pane})"),
    ))
}

fn link_down(key: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        format!("the desktop's link to {key} is down — reconnect it from tty7 on the computer"),
    )
}

impl Backend for Daemon {
    fn hostname(&self) -> String {
        self.host.clone()
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        read_tree(|req| self.request(req))
    }

    /// Every linked machine is read on its own thread; see [`Poller`].
    fn remotes(&self) -> Vec<Remote> {
        let Ok(routes) = self.routes() else {
            return Vec::new();
        };
        // Links that went away take their routed connections with them.
        self.remote
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| routes.iter().any(|r| &r.key == key && r.connected));

        let hello = self.hello();
        let reads = routes
            .iter()
            .filter(|route| route.connected)
            .map(|route| {
                let key = route.key.clone();
                let (slot, route, hello) = (self.slot(&key), route.clone(), hello.clone());
                let read: Box<dyn FnOnce() -> Result<Snapshot, String> + Send> =
                    Box::new(move || {
                        let target = || route.target().map_err(io::Error::other);
                        read_tree(|req| routed_request(&slot, target, &hello, req))
                            .map_err(|e| e.to_string())
                    });
                (key, read)
            })
            .collect();
        let mut trees = self.trees.poll(reads, REMOTE_BUDGET);
        routes
            .into_iter()
            .map(|route| Remote {
                name: route.host().unwrap_or(&route.key).to_string(),
                snapshot: trees
                    .remove(&route.key)
                    .flatten()
                    .map(|read| read.map_err(io::Error::other)),
                connected: route.connected,
                key: route.key,
            })
            .collect()
    }

    fn observe(&self, machine: Option<&str>, pane_id: u64) -> io::Result<Box<dyn PaneFeed>> {
        let client = self.panes_on(machine)?;
        let (input, output) = client.observe(pane_id, OBSERVE_SIZE)?.split();
        Ok(Box::new(Observed {
            output,
            leases: Some(Box::new(Leases {
                input,
                client,
                supported: None,
            })),
        }))
    }

    fn send_input(&self, machine: Option<&str>, pane_id: u64, bytes: &[u8]) -> io::Result<()> {
        self.panes_on(machine)?.send_input(pane_id, bytes)
    }

    /// [`tab_with_a_shell`], on whichever machine the workspace lives on.
    fn new_tab(
        &self,
        machine: Option<&str>,
        workspace_id: &str,
        cwd: Option<String>,
        size: Option<GridSize>,
    ) -> io::Result<TabCreated> {
        let workspace: WorkspaceId = workspace_id.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("no workspace {workspace_id}"),
            )
        })?;
        let for_phone = size.is_some();
        let size = size.map_or(NEW_TAB_SIZE, |s| WinSize {
            cols: s.cols.clamp(20, 500),
            rows: s.rows.clamp(5, 300),
            ..NEW_TAB_SIZE
        });
        let owner = workspace.to_string();
        // A tab asked for with nowhere in mind starts at home, as a new
        // window's does — not in whatever directory the server started in.
        // A remote's own server knows its home; this one only knows this.
        let start = match (cwd.as_deref(), machine) {
            (Some(dir), _) => Some(PathBuf::from(dir)),
            (None, None) => std::env::home_dir(),
            (None, Some(_)) => None,
        };
        tab_with_a_shell(
            workspace,
            cwd,
            |req| self.request_on(machine, req),
            || {
                let session = self.panes_on(machine)?.spawn(
                    start,
                    size,
                    None,
                    Some(owner.clone()),
                    Some(owner.clone()),
                )?;
                let pane = session.pane_id();
                // The shell is there either way, and gets its tab.
                let _ = session.detach();
                // The tab is about to reach the desktop, which lays every tab
                // out at its window's size; the shell's first screen — a
                // banner, a prompt — would be drawn that wide and then squeezed
                // onto the phone. Held at the phone's size from before the
                // desktop hears of it, until the phone's own view of it takes
                // over.
                if for_phone {
                    match self.observe(machine, pane) {
                        Ok(feed) => hold_for_phone(feed, size),
                        Err(e) => log::debug!("mobile gateway: holding new pane {pane}: {e}"),
                    }
                }
                Ok(pane)
            },
            |pane| self.panes_on(machine)?.end(pane, &owner),
        )
    }

    /// What `tty7 pane close` does: take the pane out of its workspace's tree
    /// on the machine it lives on, then hang up every pane that removal left
    /// with no tab — the pane itself, normally.
    fn close_pane(&self, machine: Option<&str>, pane_id: u64) -> io::Result<()> {
        let tree = match self.request_on(machine, ControlRequest::MachineGet)? {
            ReplyOk::MachineTree(tree) => *tree,
            other => return Err(unexpected("MachineGet", &other)),
        };
        let workspace = tree
            .workspaces
            .iter()
            .find(|ws| ws.tabs.iter().any(|tab| tab.root.contains(pane_id)))
            .map(|ws| ws.id)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "that pane is not open any more")
            })?;
        let removed = match self.request_on(
            machine,
            ControlRequest::PaneClose {
                workspace,
                pane: pane_id,
            },
        )? {
            ReplyOk::Panes(panes) => panes,
            other => return Err(unexpected("PaneClose", &other)),
        };
        let panes = self.panes_on(machine)?;
        for pane in removed {
            panes.kill(pane)?;
        }
        Ok(())
    }

    fn running_panes(&self) -> Option<std::collections::HashSet<u64>> {
        let panes = PaneClient::local().list().ok()?;
        Some(
            panes
                .into_iter()
                .filter(|p| p.alive)
                .map(|p| p.pane_id)
                .collect(),
        )
    }

    /// As the desktop closes a tab: onto the workspace's recently-closed
    /// list, its panes stopped with their screens kept, so it can be put
    /// back. A machine that keeps no such list closes it for good, and its
    /// panes are ended from here, as `tty7 tab close` does.
    fn close_tab(&self, machine: Option<&str>, workspace_id: &str, tab_id: &str) -> io::Result<()> {
        let invalid =
            |what: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("no {what}"));
        let workspace: WorkspaceId = workspace_id
            .parse()
            .map_err(|_| invalid(&format!("workspace {workspace_id}")))?;
        // A tab id is a UUID on the wire; it has no `FromStr` of its own.
        let tab: TabId = serde_json::from_value(serde_json::Value::String(tab_id.to_string()))
            .map_err(|_| invalid(&format!("tab {tab_id}")))?;
        let remembered = ControlRequest::TabCloseRemembered {
            workspace,
            tab,
            panes: Vec::new(),
        };
        let ended = match self.request_on(machine, remembered) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                match self.request_on(machine, ControlRequest::TabClose { workspace, tab })? {
                    ReplyOk::Panes(panes) => panes,
                    other => return Err(unexpected("TabClose", &other)),
                }
            }
            Err(e) => return Err(e),
        };
        let panes = self.panes_on(machine)?;
        for pane in ended {
            panes.kill(pane)?;
        }
        Ok(())
    }
}

struct Observed {
    output: PaneOutput,
    leases: Option<Box<dyn PaneLeases>>,
}

impl PaneFeed for Observed {
    fn leases(&mut self) -> Option<Box<dyn PaneLeases>> {
        self.leases.take()
    }

    fn partial(&self) -> usize {
        self.output.partial()
    }

    fn recv(&mut self, wait: Duration) -> io::Result<Option<DaemonMsg>> {
        self.output.set_recv_timeout(Some(wait))?;
        match self.output.recv() {
            Ok(msg) => Ok(Some(msg)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

/// How long a new tab is held at the phone's size for the phone to open it.
const PHONE_HOLD: Duration = Duration::from_secs(10);

/// Takes the pane at `size` over `feed` and keeps it so on a thread of its
/// own, until the phone's stream takes the lease from it (the daemon tells
/// the one displaced), the pane ends, or [`PHONE_HOLD`] passes.
fn hold_for_phone(mut feed: Box<dyn PaneFeed>, size: WinSize) {
    let Some(mut leases) = feed.leases() else {
        return;
    };
    let take = LeaseRequest::Take {
        size,
        by: "a phone".to_string(),
    };
    if leases.send(take).is_err() {
        return;
    }
    std::thread::spawn(move || {
        let until = std::time::Instant::now() + PHONE_HOLD;
        let mut held = false;
        while std::time::Instant::now() < until {
            match feed.recv(Duration::from_millis(250)) {
                Ok(Some(DaemonMsg::Lease(Some(_)))) => held = true,
                Ok(Some(DaemonMsg::Lease(None))) if held => return,
                Ok(Some(DaemonMsg::Exited { .. })) | Err(_) => return,
                _ => {}
            }
        }
        drop(leases);
    });
}

/// The observer connection's writing half, for leases.
struct Leases {
    input: PaneInput,
    client: PaneClient,
    /// Whether the pane's daemon knows leases, asked on the first one. A
    /// daemon that does not would drop the observer on reading one.
    supported: Option<bool>,
}

impl PaneLeases for Leases {
    fn send(&mut self, request: LeaseRequest) -> io::Result<()> {
        let supported = match self.supported {
            Some(known) => known,
            None => {
                let known = self
                    .client
                    .version()?
                    .features
                    .iter()
                    .any(|f| f == FEATURE_SIZE_LEASE);
                *self.supported.insert(known)
            }
        };
        if !supported {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the tty7 running this pane is too old to take over; update it",
            ));
        }
        self.input.lease(request)
    }
}

fn unexpected(req: &str, reply: &ReplyOk) -> io::Error {
    io::Error::other(format!("unexpected answer to {req}: {reply:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_control_hello_does_not_opt_into_agent_sessions() {
        let hello = Daemon::default().hello();
        assert!(
            !hello
                .features
                .iter()
                .any(|f| f == tty7_core::daemon::control::feature::AGENT_SESSIONS),
            "the gateway does not consume summaries or forward logs: {:?}",
            hello.features
        );
        let json = serde_json::to_value(&hello).unwrap();
        assert!(json.get("features").is_none(), "{json}");
    }

    #[test]
    fn mobile_gateway_hello_does_not_request_decision_forwarding() {
        let hello = Daemon::default().hello();
        assert!(
            !hello
                .features
                .iter()
                .any(|f| f == tty7_core::daemon::control::feature::AGENT_SESSION_DECISIONS),
            "the phone gateway must not opt into remote decision replies"
        );
        assert!(
            !hello
                .features
                .iter()
                .any(|f| f == tty7_core::daemon::control::feature::AGENT_SESSIONS),
            "the gateway also keeps agent sessions unnegotiated: {:?}",
            hello.features
        );
    }
}

#[cfg(test)]
mod new_tab_tests {
    use super::*;
    use tty7_core::core::machine::Tab;
    use tty7_core::daemon::control::WireErrorKind;

    /// What came of a new tab in a workspace: the answer, whether a shell was
    /// started, and which pane was ended.
    fn new_tab(
        there: bool,
        answer: io::Result<ReplyOk>,
        ends: bool,
    ) -> (io::Result<TabCreated>, bool, Option<u64>) {
        new_tab_beside(there, None, answer, ends)
    }

    /// The same, with a pane somebody else gives a tab in the meantime.
    fn new_tab_beside(
        there: bool,
        adopted: Option<u64>,
        answer: io::Result<ReplyOk>,
        ends: bool,
    ) -> (io::Result<TabCreated>, bool, Option<u64>) {
        let id = WorkspaceId::new();
        let mut machine = Machine::default();
        if there {
            let workspace = serde_json::json!({ "id": id });
            machine.workspaces = vec![serde_json::from_value(workspace).unwrap()];
        }
        let (mut started, mut ended) = (false, None);
        let mut answer = Some(answer);
        let made = tab_with_a_shell(
            id,
            None,
            |req| match req {
                ControlRequest::MachineGet => Ok(ReplyOk::MachineTree(Box::new(machine.clone()))),
                ControlRequest::TabCreate { pane, .. } => {
                    assert_eq!(pane.pane, 6);
                    let tabs = &mut machine.workspaces[0].tabs;
                    tabs.extend(adopted.map(Tab::leaf));
                    answer.take().expect("asked for one tab")
                }
                other => panic!("unexpected {other:?}"),
            },
            || {
                started = true;
                Ok(6)
            },
            |pane| {
                ended = Some(pane);
                if ends {
                    Ok(())
                } else {
                    Err(io::Error::other("the daemon does not answer"))
                }
            },
        );
        (made, started, ended)
    }

    fn wire(kind: WireErrorKind) -> io::Result<ReplyOk> {
        Err(WireError::new(kind, "no").into_io())
    }

    #[test]
    fn no_shell_is_started_for_a_workspace_that_is_gone() {
        let (made, started, _) = new_tab(false, wire(WireErrorKind::NotFound), true);
        assert_eq!(made.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!started);
    }

    #[test]
    fn a_shell_that_is_refused_a_tab_is_ended_or_named() {
        let (made, _, ended) = new_tab(true, wire(WireErrorKind::NotFound), true);
        let said = made.unwrap_err().to_string();
        assert_eq!(ended, Some(6));
        assert!(!said.contains("%6"), "nothing is left to name: {said}");

        let (made, _, ended) = new_tab(true, wire(WireErrorKind::NotFound), false);
        let error = made.unwrap_err();
        assert_eq!(ended, Some(6));
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("%6"), "{error}");
    }

    #[test]
    fn a_shell_somebody_else_gave_a_tab_first_is_left_there() {
        let refused = || wire(WireErrorKind::InvalidInput);
        let (made, _, ended) = new_tab_beside(true, Some(6), refused(), true);
        assert!(made.unwrap_err().to_string().contains("%6"));
        assert_eq!(ended, None);

        let (_, _, ended) = new_tab_beside(true, Some(5), refused(), true);
        assert_eq!(ended, Some(6), "another pane's tab is no reason");
    }

    #[test]
    fn a_shell_whose_tab_nobody_answered_for_is_named_and_left_alone() {
        for answer in [wire(WireErrorKind::ConnectionReset), Ok(ReplyOk::Unit)] {
            let (made, _, ended) = new_tab(true, answer, true);
            let said = made.unwrap_err().to_string();
            assert!(said.contains("%6"), "{said}");
            assert_eq!(ended, None);
        }
    }

    #[test]
    fn a_shell_with_its_tab_is_the_phones() {
        let tab = ReplyOk::TabTree(Box::new(Tab::leaf(6)));
        let (made, _, ended) = new_tab(true, Ok(tab), true);
        assert_eq!(made.unwrap().pane_id, 6);
        assert_eq!(ended, None);
    }
}
