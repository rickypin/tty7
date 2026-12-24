use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::{App, Global};
use tty7_core::daemon::control::{ControlClient, ControlRequest, ReplyOk};

use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::ui::remote_workspace::{Backoff, RemoteStatus};

#[derive(Default)]
pub struct LocalLink {
    client: Option<Arc<ControlClient>>,
    /// The daemon process the current link is talking to, by its hello
    /// instance — empty until the first connect records one. Survives
    /// `invalidate` on purpose: forgetting it there would make every
    /// reconnect a first sighting, and a daemon that came back as a
    /// *different* process would never be noticed (#553).
    instance: String,
    /// When `instance` was first seen: the moment this process learned it was
    /// talking to the daemon it talks to now. A pane link that died before it
    /// died with an earlier daemon, whose pane ids name nothing here.
    instance_since: Option<std::time::Instant>,
    /// The daemon process serving panes, by the instance its pane socket last
    /// answered with: asked when the control link comes up, and learned again
    /// when a relink finds another process there. Normally the same process as
    /// the control link's; `TTY7_CONTROL_SOCK` can point the two at different
    /// daemons, and then only this says the pane daemon was replaced. A
    /// question that went unanswered leaves it as it was.
    pane_instance: Option<String>,
    backoff: Backoff,
    next_attempt: Option<std::time::Instant>,
    attempting: bool,
    pumping: bool,
    /// Which of this computer's workspaces the windows here are driving, as far
    /// as the daemon is concerned — see [`Claims`].
    claims: Claims,
    /// Local panes whose link to the daemon dropped — see [`DeadPanes`].
    dead_panes: DeadPanes<gpui::EntityId>,
}

impl Global for LocalLink {}

impl LocalLink {
    pub fn install(cx: &mut App) {
        crate::ui::remote_workspace::install_event_observer();
        let link = cx.default_global::<LocalLink>();
        if link.pumping {
            return;
        }
        link.pumping = true;
        cx.spawn(async move |cx| {
            loop {
                cx.update(|cx| {
                    Self::tick(cx);
                    crate::ui::remote_workspace::drain_events(cx);
                    pump_claims(cx);
                    pump_local_relinks(cx);
                });
                cx.background_executor()
                    .timer(crate::ui::remote_workspace::PUMP_TICK)
                    .await;
            }
        })
        .detach();
    }

    pub fn client(cx: &mut App) -> Option<Arc<ControlClient>> {
        let link = cx.default_global::<LocalLink>();
        link.client.as_ref().filter(|c| c.is_connected()).cloned()
    }

    /// Install a live control link in tests without touching the local socket.
    #[cfg(test)]
    pub(crate) fn set_client_for_test(cx: &mut App, client: Arc<ControlClient>) {
        let link = cx.default_global::<LocalLink>();
        link.client = Some(client);
        link.instance_since = Some(std::time::Instant::now());
    }

    /// Have another client drive `ws`, as far as this window's own books go.
    #[cfg(test)]
    pub(crate) fn preempt_for_test(cx: &mut App, ws: WorkspaceId, by: &str) {
        cx.default_global::<LocalLink>()
            .claims
            .preempt(ws, by.into());
    }

    /// Whether the local daemon advertised `feature` on its control hello —
    /// [`HostLinks::peer_supports`](crate::ui::remote_connect::HostLinks::peer_supports)
    /// for this machine. `false` while the link is down, for the same reason.
    pub fn supports(cx: &App, feature: &str) -> bool {
        cx.try_global::<LocalLink>()
            .and_then(|link| link.client.as_ref())
            .is_some_and(|c| c.is_connected() && c.hello().has_feature(feature))
    }

    /// Drops the cached client without waiting for its reader to notice.
    ///
    /// `ControlClient::is_connected` only flips once the reader sees EOF, so
    /// for a moment after we kill the daemon ourselves the dead link still
    /// hands itself out and every call on it fails. Callers that know the far
    /// end is gone say so here, and the next tick reconnects.
    ///
    /// The remembered hello `instance` deliberately survives: the reconnect
    /// compares against it to tell "same daemon, link hiccuped" from "new
    /// daemon process" (#553), and forgetting it here — the restart path's
    /// own first move — would blind exactly that comparison.
    pub fn invalidate(cx: &mut App) {
        let link = cx.default_global::<LocalLink>();
        if link.client.take().is_some() {
            log::info!("dropped the control link to the local daemon; it was restarted");
        }
        link.backoff.reset();
        link.next_attempt = None;
    }

    fn tick(cx: &mut App) {
        let now = std::time::Instant::now();
        let link = cx.default_global::<LocalLink>();
        if link.attempting {
            return;
        }
        if let Some(client) = &link.client {
            if client.is_connected() {
                return;
            }
            log::info!("lost the control link to the local daemon; reconnecting");
            link.client = None;
        }
        match due(
            link.next_attempt,
            link.backoff.attempt(),
            link.backoff.delay(),
            now,
        ) {
            Due::Now => {}
            Due::Wait => return,
            Due::ScheduleAt(at) => {
                link.next_attempt = Some(at);
                return;
            }
        }
        link.next_attempt = None;
        link.attempting = true;
        let _ = link.backoff.advance();

        cx.spawn(async move |cx| {
            let connected = cx
                .background_executor()
                .spawn(async move {
                    connect_blocking().map(|client| {
                        let panes = crate::terminal::RemoteTerminal::local_pane_daemon_instance();
                        (client, panes)
                    })
                })
                .await;
            cx.update(|cx| {
                let link = cx.default_global::<LocalLink>();
                link.attempting = false;
                match connected {
                    Ok((client, pane_instance)) => {
                        log::info!("control link to the local daemon is up");
                        // A daemon that died and came back is a *new process*
                        // whose registry knows nothing about the panes this
                        // window is showing — and from the client's side a
                        // killed daemon is indistinguishable from one whose
                        // shells all exited at once (its DeathReporter says
                        // nothing while it shuts down, and a kill says nothing
                        // ever), so the panes on screen are probably lying
                        // about being alive. The instance id in the hello is
                        // the only way to tell "same daemon, link hiccuped"
                        // from "new daemon": compare before syncing, or
                        // `on_link_up` would push the window of dead panes up
                        // as the new daemon's truth (#553).
                        let restarted = cx.default_global::<LocalLink>().note_daemons(
                            &client.hello().instance,
                            pane_instance,
                            std::time::Instant::now(),
                        );
                        let link = cx.default_global::<LocalLink>();
                        link.client = Some(client);
                        link.backoff.reset();
                        link.next_attempt = None;
                        // Whatever this process held went down with the old
                        // connection: the daemon releases a connection's
                        // workspaces when it ends. The pump claims the ones
                        // still legitimately ours again over this link, and
                        // leaves the ones someone took from us alone.
                        link.claims.new_link();
                        crate::ui::machine_mirror::MachineMirrors::refresh(
                            cx,
                            tty7_core::host::HostId::LOCAL,
                        );
                        if restarted {
                            // The link installed just above is this new
                            // daemon's own and answers right now, so the pull
                            // goes out on it. Dropping it first — which is what
                            // a caller that killed the daemon itself has to do —
                            // would leave every window waiting out another
                            // connect, and a pull that runs out its fifteen
                            // seconds waiting owes a `Replace` a window with
                            // tabs on screen never claims back.
                            crate::ui::tree_sync::resync_local_windows_from_tree(cx);
                        } else {
                            crate::ui::tree_sync::on_link_up(cx, tty7_core::host::HostId::LOCAL);
                        }
                    }
                    Err(e) => match dialect_refusal(&e) {
                        // Retrying will not talk this server round, and the
                        // window already on screen has no tabs to show. Arm the
                        // prompt so the next window built offers the restart.
                        Some(refusal) => {
                            log::warn!(
                                "the local server refused this build's control dialect: {e}"
                            );
                            crate::daemon::spawn::note_daemon_mismatch(
                                crate::daemon::spawn::DaemonMismatch::Dialect(refusal),
                            );
                        }
                        None => log::debug!("local control link attempt failed: {e}"),
                    },
                }
            });
        })
        .detach();
    }
}

#[cfg(all(test, unix))]
impl LocalLink {
    /// Install a live in-process control link that negotiated virtual agent
    /// sessions, without starting the reconnect pump or touching a daemon.
    pub(crate) fn install_test_agent_sessions_link(cx: &mut App) -> tempfile::TempDir {
        use tty7_core::daemon::control::ControlHello;
        use tty7_core::host::local::LocalHost;
        use tty7_core::host::server::{Services, serve_with};

        let dir = tempfile::tempdir().expect("temp machine store");
        let store = tty7_core::core::machine::MachineStore::open(dir.path());
        let (server, client) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        std::thread::spawn(move || {
            let _ = serve_with(server, LocalHost::new(), Services::with_machine(store));
        });
        let hello = ControlHello::gui("agent-session-test", "agent-session-test-host");
        let client = Arc::new(
            ControlClient::over_unix(client, &hello, Box::new(|_| {})).expect("control hello"),
        );
        Self::set_client_for_test(cx, client);
        dir
    }
}

// ---------------------------------------------------------------------------
// Workspace claims
//
// One workspace is driven by one window at a time, wherever that window runs.
// Remote clients have always told the daemon which workspaces they hold
// (`WorkspaceAttach`), and the daemon has always told the displaced holder
// (`ControlEvent::Preempted`). The windows on the daemon's own machine used to
// skip both halves, so a remote client and a local window could drive the same
// panes at once — each resizing them to its own grid, the last resize winning.
//
// The rules the code below keeps:
//
// - A local window that shows a workspace claims it. Opened on purpose
//   (switcher, `tty7 open`, a new window onto it) the claim takes the workspace
//   over from whoever holds it. Arrived at any other way — session restore, a
//   relaunch, a reconnect — it only claims a workspace nobody else is holding,
//   and otherwise starts out taken over. Nothing but an explicit act ever takes
//   a workspace back, so two clients never trade it back and forth.
// - Taken over, the window lets go of its panes (detaching, never killing) and
//   says who has it, with a Take Back button: the remote strip, reused.
// ---------------------------------------------------------------------------

/// How a claim asks for a workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    /// Take it, whoever holds it now. Only for something the user did.
    Take,
    /// Claim it only if nobody else is holding it; otherwise yield.
    IfFree,
}

/// What a claim came back with.
#[derive(Debug)]
enum ClaimOutcome {
    Attached {
        took_over_from: Option<String>,
    },
    /// An `IfFree` claim found another client holding the workspace.
    HeldBy(String),
    Failed(String),
}

/// What [`Claims::finish`] made of a claim that came back.
#[derive(Debug, PartialEq, Eq)]
enum Settled {
    /// This window holds the workspace now.
    Held,
    /// ...and it was a Take Back, so the window is rebuilt from the tree.
    Reclaimed,
    /// Someone else has it; the window has to let go of its panes.
    Preempted,
    /// The daemon refused. A Take Back that failed goes back to taken over.
    Refused,
    /// The answer came over a link that is gone; the claim died with it.
    Stale,
}

/// What a hydration that just pulled a local workspace's layout should do.
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Proceed,
    /// Leave the panes alone. `newly` when this is what found out that the
    /// workspace is somebody else's.
    Yield {
        newly: bool,
    },
}

/// The local window's side of workspace attachment, the same bookkeeping
/// `RemoteLinks` keeps for a remote machine. Kept apart from it because the
/// remote supervisor forgets everything the moment no remote workspace is open,
/// and it keys its state by machine, of which this is the one it never serves.
///
/// Pure state: nothing here touches a window or the wire, which is what lets
/// the rules be tested on their own.
#[derive(Default)]
struct Claims {
    /// Bumped per link. A claim carries the generation it went out on, so an
    /// answer arriving over a dead link is not taken as a claim on the new one.
    generation: u64,
    /// Workspaces a claim has gone out for over the current link, answered or
    /// refused. Refusals count, or a refused claim would be resent every tick.
    sent: HashSet<WorkspaceId>,
    /// Claims on the wire right now.
    attaching: HashSet<WorkspaceId>,
    /// Taken over, with the name of the client that has them.
    preempted: HashMap<WorkspaceId, String>,
    /// A Take Back on the wire, still carrying who it is being taken from so a
    /// refusal can put the takeover back.
    reclaiming: HashMap<WorkspaceId, String>,
    /// Opened on purpose: the first claim takes it over from anyone.
    explicit: HashSet<WorkspaceId>,
}

impl Claims {
    fn new_link(&mut self) {
        self.generation += 1;
        self.sent.clear();
    }

    /// Drops everything about workspaces no window here shows any more, and
    /// returns the ones this process had claimed so the daemon can be told to
    /// let them go.
    fn prune(&mut self, open: &HashSet<WorkspaceId>) -> Vec<WorkspaceId> {
        let released: Vec<WorkspaceId> = self
            .sent
            .iter()
            .filter(|ws| !open.contains(ws) && !self.preempted.contains_key(ws))
            .copied()
            .collect();
        self.sent.retain(|ws| open.contains(ws));
        self.preempted.retain(|ws, _| open.contains(ws));
        self.reclaiming.retain(|ws, _| open.contains(ws));
        self.explicit.retain(|ws| open.contains(ws));
        released
    }

    /// The claims to send now, each marked in flight on the way out.
    ///
    /// A workspace someone else holds is left out: taking it back is the
    /// user's call, never the pump's.
    fn due(&mut self, open: &HashSet<WorkspaceId>) -> Vec<(WorkspaceId, Claim)> {
        let mut due = Vec::new();
        for &ws in open {
            if self.attaching.contains(&ws) || self.preempted.contains_key(&ws) {
                continue;
            }
            let claim = if self.reclaiming.contains_key(&ws) {
                Claim::Take
            } else if self.sent.contains(&ws) {
                continue;
            } else if self.explicit.contains(&ws) {
                Claim::Take
            } else {
                Claim::IfFree
            };
            due.push((ws, claim));
        }
        for (ws, _) in &due {
            self.attaching.insert(*ws);
        }
        due
    }

    fn finish(&mut self, ws: WorkspaceId, generation: u64, outcome: ClaimOutcome) -> Settled {
        self.attaching.remove(&ws);
        if generation != self.generation {
            return Settled::Stale;
        }
        self.sent.insert(ws);
        match outcome {
            ClaimOutcome::Attached { .. } => {
                self.explicit.remove(&ws);
                match self.reclaiming.remove(&ws) {
                    Some(_) => Settled::Reclaimed,
                    None => Settled::Held,
                }
            }
            ClaimOutcome::HeldBy(by) => {
                self.preempt(ws, by);
                Settled::Preempted
            }
            ClaimOutcome::Failed(_) => {
                if let Some(by) = self.reclaiming.remove(&ws) {
                    self.preempted.insert(ws, by);
                }
                Settled::Refused
            }
        }
    }

    fn preempt(&mut self, ws: WorkspaceId, by: String) {
        self.reclaiming.remove(&ws);
        self.explicit.remove(&ws);
        self.preempted.insert(ws, by);
    }

    fn take_back(&mut self, ws: WorkspaceId) -> bool {
        match self.preempted.remove(&ws) {
            Some(by) => {
                self.reclaiming.insert(ws, by);
                true
            }
            None => false,
        }
    }

    fn status(&self, ws: WorkspaceId) -> Option<RemoteStatus> {
        // Same reading as `RemoteLinks::status_of`: a Take Back on the wire is
        // neither taken over nor attached, and Connecting is the state with no
        // button, so the same reclaim cannot be started twice.
        if self.reclaiming.contains_key(&ws) {
            return Some(RemoteStatus::Connecting);
        }
        self.preempted
            .get(&ws)
            .map(|by| RemoteStatus::Preempted { by: by.clone() })
    }

    /// Whether a hydration may put `ws`'s panes up, given who the daemon says
    /// holds it. `me` is this machine's name, which is also what a connection
    /// of ours the daemon has not noticed is gone yet would be holding it as.
    fn gate(&mut self, ws: WorkspaceId, holder: Option<&str>, me: &str) -> Gate {
        if self.preempted.contains_key(&ws) {
            return Gate::Yield { newly: false };
        }
        if self.reclaiming.contains_key(&ws) || self.explicit.contains(&ws) {
            return Gate::Proceed;
        }
        match holder {
            Some(by) if !by.is_empty() && by != me => {
                self.preempt(ws, by.to_string());
                Gate::Yield { newly: true }
            }
            _ => Gate::Proceed,
        }
    }
}

/// The local workspaces some window in this process is showing.
fn open_local_workspaces(cx: &mut App) -> HashSet<WorkspaceId> {
    if !cx.has_global::<crate::ui::windows::WindowRegistry>() || !cx.has_global::<WorkspaceStore>()
    {
        return HashSet::new();
    }
    crate::ui::windows::WindowRegistry::open_windows(cx)
        .into_iter()
        .map(|(ws, _)| ws)
        .filter(|ws| WorkspaceStore::host_of(cx, *ws).is_local())
        .collect()
}

/// The local link, if it is up and its daemon keeps attachments at all. One
/// that serves no machine tree refuses every attach, so there is nothing to
/// claim and nobody to be taken over by.
fn claim_client(cx: &mut App) -> Option<Arc<ControlClient>> {
    LocalLink::client(cx).filter(|c| {
        c.hello()
            .has_feature(tty7_core::daemon::control::feature::MACHINE_TREE)
    })
}

fn pump_claims(cx: &mut App) {
    let open = open_local_workspaces(cx);
    let client = claim_client(cx);
    let (released, due, generation) = {
        let claims = &mut cx.default_global::<LocalLink>().claims;
        let released = claims.prune(&open);
        let due = match client {
            Some(_) => claims.due(&open),
            None => Vec::new(),
        };
        (released, due, claims.generation)
    };
    let Some(client) = client else {
        return;
    };
    for ws in released {
        let client = Arc::clone(&client);
        cx.background_executor()
            .spawn(async move {
                if let Err(e) = client.call(ControlRequest::WorkspaceDetach { id: ws.to_string() })
                {
                    log::debug!("could not let go of workspace {ws}: {e}");
                }
            })
            .detach();
    }
    for (ws, claim) in due {
        let client = Arc::clone(&client);
        // Never on the UI thread: the request's deadline is ten seconds.
        cx.spawn(async move |cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { claim_blocking(&client, ws, claim) })
                .await;
            cx.update(|cx| finish_claim(cx, ws, generation, outcome));
        })
        .detach();
    }
}

fn claim_blocking(client: &ControlClient, ws: WorkspaceId, claim: Claim) -> ClaimOutcome {
    if claim == Claim::IfFree {
        // The daemon answers a workspace's holder by name. A race with another
        // client claiming it between this read and the attach below is possible
        // and harmless: that client is told it was taken over, and keeps its
        // Take Back.
        let me = crate::ui::remote_connect::client_hostname();
        if let Ok(ReplyOk::WorkspaceTree(tree)) =
            client.call(ControlRequest::WorkspaceTree { workspace: ws })
            && let Some(holder) = tree.attachment
            && !holder.hostname.is_empty()
            && holder.hostname != me
        {
            return ClaimOutcome::HeldBy(holder.hostname);
        }
    }
    match client.call(ControlRequest::WorkspaceAttach { id: ws.to_string() }) {
        Ok(ReplyOk::Attached { took_over_from }) => ClaimOutcome::Attached { took_over_from },
        Ok(other) => ClaimOutcome::Failed(format!("WorkspaceAttach answered {other:?}")),
        Err(e) => ClaimOutcome::Failed(e.to_string()),
    }
}

fn finish_claim(cx: &mut App, ws: WorkspaceId, generation: u64, outcome: ClaimOutcome) {
    match &outcome {
        ClaimOutcome::Attached {
            took_over_from: Some(who),
        } => log::info!("workspace {ws} taken over from {who}"),
        ClaimOutcome::Attached { .. } => log::debug!("workspace {ws} claimed"),
        ClaimOutcome::HeldBy(who) => {
            log::info!("workspace {ws} is being driven by {who}; leaving it to them")
        }
        ClaimOutcome::Failed(e) => log::warn!("could not claim workspace {ws}: {e}"),
    }
    let settled = cx
        .default_global::<LocalLink>()
        .claims
        .finish(ws, generation, outcome);
    match settled {
        // The other client had this workspace for a while and may have moved
        // every pane in it. Only the tree knows what it looks like now.
        Settled::Reclaimed => crate::ui::tree_sync::resync_window_from_tree(cx, ws),
        Settled::Preempted => let_go(cx, ws),
        Settled::Held | Settled::Refused | Settled::Stale => {}
    }
    cx.refresh_windows();
}

/// The window on `ws` stops driving it: its panes detach — the processes in
/// them run on, untouched — and its layout sync stands down until a Take Back.
fn let_go(cx: &mut App, ws: WorkspaceId) {
    crate::ui::remote_workspace::release_panes(cx, ws);
    crate::ui::tree_sync::on_preempted(cx, ws);
    cx.refresh_windows();
}

impl LocalLink {
    /// The daemon says another client took `key` from this process.
    pub(crate) fn on_preempted(cx: &mut App, key: &str, by: String) {
        let Ok(ws) = key.parse::<WorkspaceId>() else {
            log::warn!("preempted on this computer for a workspace key {key:?} that is not one");
            return;
        };
        if !open_local_workspaces(cx).contains(&ws) {
            log::debug!("preempted on this computer for workspace {ws}, which no window shows");
            return;
        }
        log::info!("workspace {ws} was taken over by {by}");
        cx.default_global::<LocalLink>().claims.preempt(ws, by);
        let_go(cx, ws);
    }

    /// The user opened `ws` on purpose, so the claim that follows takes it
    /// over from whoever has it. Only for a window that is about to *start*
    /// showing it: focusing a window already on it is not taking anything.
    pub(crate) fn open_explicitly(cx: &mut App, ws: WorkspaceId) {
        if !cx.has_global::<WorkspaceStore>() || !WorkspaceStore::host_of(cx, ws).is_local() {
            return;
        }
        let claims = &mut cx.default_global::<LocalLink>().claims;
        // Left and came straight back before the pump forgot the takeover:
        // coming back on purpose is a Take Back.
        if !claims.take_back(ws) {
            claims.explicit.insert(ws);
        }
    }

    /// Take Back: the one thing that reclaims a workspace someone took over.
    pub(crate) fn take_back(cx: &mut App, ws: WorkspaceId) {
        if cx.default_global::<LocalLink>().claims.take_back(ws) {
            log::info!("taking workspace {ws} back");
        }
        cx.refresh_windows();
    }

    /// The strip's account of a local workspace, `None` while this window is
    /// the one driving it.
    pub(crate) fn status_of(cx: &App, ws: WorkspaceId) -> Option<RemoteStatus> {
        cx.try_global::<LocalLink>()?.claims.status(ws)
    }

    pub(crate) fn is_preempted(cx: &App, ws: WorkspaceId) -> bool {
        cx.try_global::<LocalLink>()
            .is_some_and(|link| link.claims.preempted.contains_key(&ws))
    }

    /// The local workspaces another client is driving, for the switcher.
    pub(crate) fn preempted(cx: &App) -> Vec<WorkspaceId> {
        cx.try_global::<LocalLink>()
            .map(|link| link.claims.preempted.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Called by a hydration of a local workspace with the holder the pulled
    /// tree names. `false` means the window must not put the panes up: the
    /// workspace is somebody else's, and attaching to its panes — even for the
    /// moment before being told — would resize them under the client driving
    /// them.
    pub(crate) fn hydration_may_proceed(
        cx: &mut App,
        ws: WorkspaceId,
        holder: Option<&str>,
    ) -> bool {
        let me = crate::ui::remote_connect::client_hostname();
        let gate = cx
            .default_global::<LocalLink>()
            .claims
            .gate(ws, holder, &me);
        match gate {
            Gate::Proceed => true,
            Gate::Yield { newly } => {
                if newly {
                    log::info!(
                        "workspace {ws} is being driven by {}; opening it taken over",
                        holder.unwrap_or_default()
                    );
                    let_go(cx, ws);
                }
                false
            }
        }
    }
}

/// What a tick should do about reconnecting.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    /// Try now.
    Now,
    /// Something is already scheduled and is not due yet.
    Wait,
    /// Nothing was scheduled; put the next attempt here and come back.
    ScheduleAt(std::time::Instant),
}

/// The reconnect schedule, with the clock and the link's state passed in.
///
/// The very first attempt goes out immediately — at startup the daemon is
/// usually seconds from being up, and making the window wait a backoff for the
/// first try would be a visible stall — and only from the second does the
/// backoff get a say.
///
/// Nothing here reads a global or the wall clock, which is what lets it be
/// tested. The structurally identical scheduler in `remote_workspace` is
/// covered through a `TestAppContext`; this one, which every user depends on at
/// launch, was covered not at all.
fn due(
    scheduled: Option<std::time::Instant>,
    attempts_so_far: u32,
    delay: std::time::Duration,
    now: std::time::Instant,
) -> Due {
    match scheduled {
        None if attempts_so_far == 0 => Due::Now,
        None => Due::ScheduleAt(now + delay),
        Some(at) if at > now => Due::Wait,
        Some(_) => Due::Now,
    }
}

fn connect_blocking() -> std::io::Result<Arc<ControlClient>> {
    use tty7_core::daemon::control::ControlHello;

    crate::daemon::spawn::ensure_running().map_err(std::io::Error::other)?;
    // The machine's real name, not "this computer": it is what a remote client
    // this window takes a workspace from is told ("opened on …"), and from over
    // there "this computer" names the wrong machine.
    let hello = ControlHello::gui(
        uuid::Uuid::new_v4().to_string(),
        crate::ui::remote_connect::client_hostname(),
    );
    let sink: tty7_core::daemon::control::EventSink = Box::new(local_event_sink);
    #[cfg(unix)]
    let client = {
        let stream = std::os::unix::net::UnixStream::connect(
            tty7_core::host::server::control_socket_path()?,
        )?;
        // Every other client socket goes through `tune` on its way up — 256 KiB
        // buffers on Unix, nodelay on Windows — because it is `connect_endpoint`
        // that calls it, and this is the one connect that does not go through
        // there. It is also the busiest: the control link carries every event
        // the window redraws from.
        tty7_core::daemon::transport::tune(&stream);
        ControlClient::over_unix(stream, &hello, sink)?
    };
    #[cfg(windows)]
    let client =
        ControlClient::over_tcp(tty7_core::host::server::connect_control()?, &hello, sink)?;
    Ok(Arc::new(client))
}

/// The dialect mismatch behind a failed connect, if that is what it was.
///
/// It arrives as the handshake's own wording rather than a typed error, so this
/// is where the string becomes the fact again.
fn dialect_refusal(e: &std::io::Error) -> Option<tty7_core::daemon::control::DialectRefusal> {
    tty7_core::daemon::control::parse_dialect_refusal(&e.to_string())
}

fn local_event_sink(event: tty7_core::daemon::control::ControlEvent) {
    tty7_core::daemon::control::observe_event(tty7_core::host::HostId::LOCAL, event);
}

// ---------------------------------------------------------------------------
// Local pane relinks
//
// A local pane's link to the daemon can drop while the shell in it runs on:
// the daemon closes it, or a read or a write on it fails. A remote
// workspace's panes have
// always asked for their pane back when that happens
// (`remote_workspace::pump_pane_relinks`); a local pane sat there reading
// "process exited" over a shell that was still alive. The rules here follow
// those — a grace, one ask at a time, a backoff, a refusal is final — except
// that every dead pane is asked for in the same tick rather than the one on
// screen first: a replay comes over a local socket. And one rule only this
// machine needs: a pane id is only good on the daemon process that gave it
// out — a daemon that replaced it may have given the id to another pane — so
// a pane is only asked for on the daemon it came from.
// ---------------------------------------------------------------------------

/// How long a dropped link waits before its first ask. The other ways a local
/// pane's link ends on purpose — another client taking the workspace over,
/// the daemon being replaced — are announced on the control link, and this is
/// the time that announcement has to land before the pump acts on the drop.
const RELINK_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a pane that came back has to keep its link before a drop counts
/// as a new one. A pane whose link the daemon keeps dropping right after it
/// comes back would otherwise be asked for, and have its whole ring replayed,
/// once a second for ever; inside this window each drop waits out the next
/// step of the backoff instead.
const RELINK_STEADY: std::time::Duration = std::time::Duration::from_secs(30);

/// The control link as a relink needs to know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LinkNow {
    /// [`Claims::generation`]: which connection this is.
    generation: u64,
    /// [`LocalLink::instance_since`].
    since: std::time::Instant,
}

/// What the pump should do about one dead pane this tick.
#[derive(Debug, PartialEq, Eq)]
enum Sighting {
    Wait,
    /// Ask for it now. The pane is marked in flight until [`DeadPanes::finish`].
    Dial,
    /// Its link died with an earlier daemon: its id names nothing on this one.
    /// Stop asking; the resync after a restart rebuilds the window.
    Abandon,
}

/// How one ask for a pane came back.
#[derive(Debug, PartialEq, Eq)]
enum RelinkOutcome {
    /// The pane has its link again.
    Back,
    /// The daemon said the pane is gone. Final, like a remote refusal.
    Refused,
    /// Anything else that failed: try again after the backoff.
    Missed,
    /// The answer came back after the daemon it was asked of stopped being
    /// the one this process talks to, and was dropped unused.
    Stale,
}

struct DeadPane {
    next_attempt: std::time::Instant,
    backoff: Backoff,
    inflight: bool,
    /// When the pane last came back, while it has not held for
    /// [`RELINK_STEADY`] yet.
    back_since: Option<std::time::Instant>,
}

/// The local panes whose link dropped, and when each may be asked for next.
///
/// Pure state, keyed by anything — the app keys it by the pane's view — so
/// the rules are testable without a window, a daemon or a clock.
struct DeadPanes<K> {
    panes: HashMap<K, DeadPane>,
}

impl<K> Default for DeadPanes<K> {
    fn default() -> Self {
        DeadPanes {
            panes: HashMap::new(),
        }
    }
}

impl<K: std::hash::Hash + Eq + Copy> DeadPanes<K> {
    /// One look at a pane whose link is down, which died at `died_at`. `link`
    /// is the control link, `None` while it is down — and while it is down
    /// nothing is asked: the daemon may be on its way out, or out already,
    /// and only the link coming back says which.
    fn sight(
        &mut self,
        pane: K,
        died_at: std::time::Instant,
        link: Option<LinkNow>,
        now: std::time::Instant,
    ) -> Sighting {
        let Some(link) = link else {
            return Sighting::Wait;
        };
        if self.panes.get(&pane).is_some_and(|p| p.inflight) {
            return Sighting::Wait;
        }
        if died_at < link.since {
            self.panes.remove(&pane);
            return Sighting::Abandon;
        }
        let entry = self.panes.entry(pane).or_insert_with(|| DeadPane {
            next_attempt: died_at + RELINK_GRACE,
            backoff: Backoff::default(),
            inflight: false,
            back_since: None,
        });
        if entry.back_since.take().is_some() {
            entry.next_attempt = died_at + RELINK_GRACE.max(entry.backoff.advance());
        }
        if entry.next_attempt > now {
            return Sighting::Wait;
        }
        entry.inflight = true;
        Sighting::Dial
    }

    /// How many asks for `pane` have missed, or come back only to drop again,
    /// so far.
    fn misses(&self, pane: K) -> u32 {
        self.panes.get(&pane).map_or(0, |p| p.backoff.attempt())
    }

    fn finish(&mut self, pane: K, outcome: RelinkOutcome, now: std::time::Instant) {
        match outcome {
            RelinkOutcome::Back => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.inflight = false;
                    p.back_since = Some(now);
                }
            }
            RelinkOutcome::Refused => {
                self.panes.remove(&pane);
            }
            RelinkOutcome::Missed => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.inflight = false;
                    p.next_attempt = now + p.backoff.advance();
                }
            }
            // The next sighting compares the pane against the daemon this
            // process talks to by then, which is the question to ask again.
            RelinkOutcome::Stale => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.inflight = false;
                }
            }
        }
    }

    /// Forgets the panes that are no longer dead and not being asked for —
    /// they came back some other way, were closed, or were let go of — except
    /// one that came back and has not held for [`RELINK_STEADY`] yet.
    fn prune(&mut self, dead: &HashSet<K>, now: std::time::Instant) {
        self.panes.retain(|k, p| {
            p.inflight
                || dead.contains(k)
                || p.back_since
                    .is_some_and(|t| now.saturating_duration_since(t) < RELINK_STEADY)
        });
    }
}

fn link_now(cx: &mut App) -> Option<LinkNow> {
    LocalLink::client(cx)?;
    let link = cx.default_global::<LocalLink>();
    Some(LinkNow {
        generation: link.claims.generation,
        since: link.instance_since?,
    })
}

/// How a relink reaches the daemon: dials it and sends the `Attach`, handing
/// back the link and whatever came in behind the answer. A seam so a test can
/// answer in the daemon's place.
type RelinkDialer = std::sync::Arc<
    dyn Fn(
            u64,
            crate::terminal::TermSize,
            u16,
            u16,
        ) -> anyhow::Result<(crate::daemon::transport::Stream, Vec<u8>)>
        + Send
        + Sync,
>;

/// A relink found another daemon process serving panes than the one this
/// process last saw: the pane id names nothing, or another pane, there.
#[derive(Debug)]
struct PaneDaemonReplaced {
    was: String,
    now: String,
}

impl std::fmt::Display for PaneDaemonReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the local pane daemon is another process now ({} → {})",
            self.was, self.now
        )
    }
}

impl std::error::Error for PaneDaemonReplaced {}

fn pane_daemon_replaced(err: &anyhow::Error) -> Option<&PaneDaemonReplaced> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<PaneDaemonReplaced>())
}

impl LocalLink {
    /// Record which daemon processes a control link that just came up talks
    /// to: the control link's own, by its hello `control`, and the pane
    /// socket's, by what it `answered`. Whether the control daemon is a new
    /// process. Either one being new starts the clock
    /// [`Self::instance_since`] again, as does a daemon too old to name itself,
    /// which could be a new process on every connect. The panes can live on
    /// another daemon than the control link's (`TTY7_CONTROL_SOCK`), replaced
    /// while that one was not.
    ///
    /// A restart whose pane socket did not answer forgets the pane daemon
    /// instead of keeping it: the usual pane daemon is the control link's
    /// own, so the record is most likely of the process that just went away,
    /// and keeping it would give up on the first pane of the new one to drop.
    fn note_daemons(
        &mut self,
        control: &str,
        answered: Option<String>,
        now: std::time::Instant,
    ) -> bool {
        let restarted = crate::ui::tree_sync::note_instance(&mut self.instance, control);
        let panes_replaced = if restarted && answered.is_none() {
            self.pane_instance = None;
            false
        } else {
            note_pane_instance(&mut self.pane_instance, answered)
        };
        if restarted || panes_replaced || self.instance_since.is_none() || control.is_empty() {
            self.instance_since = Some(now);
        }
        restarted
    }
}

/// Record the instance the pane socket answered with as the control link came
/// up; whether it names another process than the one recorded. No answer
/// keeps the record: forgetting a known daemon would let the next relink ask
/// whichever one is there.
fn note_pane_instance(recorded: &mut Option<String>, answered: Option<String>) -> bool {
    let Some(now) = answered else {
        return false;
    };
    let replaced = recorded.as_deref().is_some_and(|was| was != now);
    *recorded = Some(now);
    replaced
}

/// Ask the pane daemon which process it is, then `open` the relink only if
/// that is the one `expected` names. A daemon that does not answer is asked
/// again later rather than trusted: an `Attach` on a replaced daemon does not
/// fail by itself when that daemon has given the id to another pane. Knowing
/// nothing to expect — a daemon too old to name itself, or one that did not
/// answer when the control link came up — leaves the `Attach` to stand or
/// fail on its own, with [`LocalLink::instance_since`] as the guard.
///
/// The question and the `Attach` go out on two connections, so a daemon
/// replaced in the moment between them is not caught here.
fn dial_on_pane_daemon<T>(
    expected: Option<&str>,
    ask: impl FnOnce() -> Option<String>,
    open: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match (expected, ask()) {
        (Some(was), Some(now)) if was != now => Err(anyhow::Error::new(PaneDaemonReplaced {
            was: was.to_owned(),
            now,
        })),
        (Some(_), None) => Err(anyhow::anyhow!(
            "the local pane daemon did not say which process it is"
        )),
        _ => open(),
    }
}

/// A relink found the pane daemon replaced: learn the new process, or every
/// later drop would be given up on the same way, the panes it gave out
/// included. A pane that died before now may have died with the old one, so
/// the clock starts again, as it does for a restart. A record that moved on
/// while the ask was out is left alone.
fn learn_pane_daemon(cx: &mut App, replaced: &PaneDaemonReplaced) {
    let link = cx.default_global::<LocalLink>();
    if link.pane_instance.as_deref() == Some(replaced.was.as_str()) {
        link.pane_instance = Some(replaced.now.clone());
        link.instance_since = Some(std::time::Instant::now());
    }
}

fn dial_local_daemon(expected: Option<String>) -> RelinkDialer {
    std::sync::Arc::new(move |pane_id, size, cell_w, cell_h| {
        dial_on_pane_daemon(
            expected.as_deref(),
            crate::terminal::RemoteTerminal::local_pane_daemon_instance,
            || {
                crate::terminal::RemoteTerminal::open_relink(
                    &crate::terminal::PaneRoute::Local,
                    pane_id,
                    size,
                    cell_w,
                    cell_h,
                    || true,
                )
            },
        )
    })
}

fn pump_local_relinks(cx: &mut App) {
    let expected = cx.default_global::<LocalLink>().pane_instance.clone();
    pump_local_relinks_with(cx, &dial_local_daemon(expected));
}

/// Whether the pump leaves `ws`'s panes alone for now. Taken over: the panes
/// are someone else's, and asking for them back would take them. A claim on
/// the wire settles that first. And a window whose layout is being pulled may
/// be rebuilt from the tree, panes and all; a rebuild attaches what it puts up.
fn relinks_paused(cx: &mut App, ws: WorkspaceId) -> bool {
    let claimed_elsewhere = {
        let claims = &cx.default_global::<LocalLink>().claims;
        claims.preempted.contains_key(&ws)
            || claims.reclaiming.contains_key(&ws)
            || claims.attaching.contains(&ws)
    };
    claimed_elsewhere || crate::ui::tree_sync::layout_is_pending(cx, ws)
}

/// Whether `view` is still a pane of a local workspace some window here shows
/// and the pump is not leaving alone: what an answer to a relink is checked
/// against before it is adopted, since the workspace can be taken over, or the
/// pane closed, put to sleep or rebuilt, while the ask is out.
fn relink_still_wanted(
    cx: &mut App,
    view: &gpui::Entity<crate::terminal::view::TerminalView>,
) -> bool {
    let id = view.entity_id();
    open_local_workspaces(cx).into_iter().any(|ws| {
        !relinks_paused(cx, ws)
            && crate::ui::remote_workspace::panes_of(cx, ws)
                .iter()
                .any(|v| v.entity_id() == id)
    })
}

fn pump_local_relinks_with(cx: &mut App, dial: &RelinkDialer) {
    let open = open_local_workspaces(cx);
    let link = link_now(cx);
    let now = std::time::Instant::now();
    let mut dead = HashSet::new();
    let mut due = Vec::new();
    for ws in open {
        let paused = relinks_paused(cx, ws);
        for view in crate::ui::remote_workspace::panes_of(cx, ws) {
            let died_at = {
                let v = view.read(cx);
                if !v.wants_local_relink() {
                    continue;
                }
                match v.link_death() {
                    Some((at, _)) => at,
                    None => continue,
                }
            };
            let key = view.entity_id();
            dead.insert(key);
            // Kept on the books while paused, so a pause does not reset the
            // backoff of a pane that keeps dropping.
            if paused {
                continue;
            }
            let sighting = cx
                .default_global::<LocalLink>()
                .dead_panes
                .sight(key, died_at, link, now);
            match sighting {
                Sighting::Wait => {}
                Sighting::Dial => due.push(view),
                Sighting::Abandon => {
                    let pane_id = view.update(cx, |view, _| {
                        view.abandon_relink();
                        view.relink_plan().0
                    });
                    log::info!(
                        "pane {pane_id}'s link died with an earlier local daemon; \
                         not asking this one for it"
                    );
                }
            }
        }
    }
    cx.default_global::<LocalLink>()
        .dead_panes
        .prune(&dead, now);
    if let Some(link) = link {
        for view in due {
            relink_local_pane(cx, view, link, dial.clone());
        }
    }
}

fn relink_local_pane(
    cx: &mut App,
    view: gpui::Entity<crate::terminal::view::TerminalView>,
    asked_on: LinkNow,
    dial: RelinkDialer,
) {
    let key = view.entity_id();
    let (plan, death) = view.update(cx, |view, _| {
        view.mark_relinking();
        (view.relink_plan(), view.link_death())
    });
    let (pane_id, size, cell_w, cell_h) = plan;
    let misses = cx.default_global::<LocalLink>().dead_panes.misses(key);
    let why = death.map(|(_, why)| why).unwrap_or_default();
    log::info!(
        "asking the local daemon for pane {pane_id} back (attempt {}); its link died: {why}",
        misses + 1
    );
    cx.spawn(async move |cx| {
        let opened = cx
            .background_executor()
            .spawn(async move { dial(pane_id, size, cell_w, cell_h) })
            .await;
        cx.update(|cx| {
            // The pane id is only good on the daemon it was asked of. A link
            // that came back on another connection may be talking to another
            // daemon by now, so an answer from before that is not adopted.
            let still =
                link_now(cx).is_some_and(|now| now == asked_on) && relink_still_wanted(cx, &view);
            let outcome = match opened {
                Ok((stream, buffered)) if still => {
                    let adopted = view.update(cx, |view, cx| {
                        view.adopt_relink(
                            stream,
                            buffered,
                            &crate::terminal::PaneRoute::Local,
                            size,
                            cell_w,
                            cell_h,
                            cx,
                        )
                    });
                    match adopted {
                        Ok(()) => {
                            log::info!("pane {pane_id} came back on its own");
                            RelinkOutcome::Back
                        }
                        Err(e) => {
                            view.update(cx, |view, _| view.relink_settled());
                            log::warn!("pane {pane_id} re-attached but could not be adopted: {e}");
                            RelinkOutcome::Missed
                        }
                    }
                }
                Ok(_) => {
                    view.update(cx, |view, _| view.relink_settled());
                    log::info!(
                        "pane {pane_id} answered after the control link changed, or after \
                         its workspace stopped wanting it here; dropping the answer"
                    );
                    RelinkOutcome::Stale
                }
                Err(e) if pane_daemon_replaced(&e).is_some() => {
                    view.update(cx, |view, _| view.abandon_relink());
                    log::warn!("not asking for pane {pane_id} back: {e}");
                    if let Some(replaced) = pane_daemon_replaced(&e) {
                        learn_pane_daemon(cx, replaced);
                    }
                    RelinkOutcome::Refused
                }
                Err(e) if crate::terminal::attach_refused(&e) => {
                    view.update(cx, |view, _| view.abandon_relink());
                    log::warn!(
                        "pane {pane_id} was refused by the local daemon ({e}); not asking again"
                    );
                    RelinkOutcome::Refused
                }
                Err(e) => {
                    view.update(cx, |view, _| view.relink_settled());
                    log::warn!("could not relink pane {pane_id}: {e}");
                    RelinkOutcome::Missed
                }
            };
            cx.default_global::<LocalLink>().dead_panes.finish(
                key,
                outcome,
                std::time::Instant::now(),
            );
        });
    })
    .detach();
}

#[cfg(test)]
mod schedule_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const D: Duration = Duration::from_secs(2);

    #[test]
    fn the_very_first_attempt_goes_out_immediately() {
        // No backoff before anything has failed: at launch the daemon is
        // seconds from being up and a delay here is a visible stall.
        assert_eq!(due(None, 0, D, Instant::now()), Due::Now);
    }

    #[test]
    fn a_later_attempt_with_nothing_scheduled_gets_scheduled() {
        let now = Instant::now();
        assert_eq!(due(None, 1, D, now), Due::ScheduleAt(now + D));
        assert_eq!(
            due(None, 7, Duration::from_secs(30), now),
            Due::ScheduleAt(now + Duration::from_secs(30)),
            "the delay is the backoff's to decide, not this function's"
        );
    }

    #[test]
    fn a_scheduled_attempt_in_the_future_waits() {
        let now = Instant::now();
        assert_eq!(due(Some(now + D), 3, D, now), Due::Wait);
    }

    #[test]
    fn a_scheduled_attempt_that_has_come_due_fires() {
        let now = Instant::now();
        assert_eq!(due(Some(now - D), 3, D, now), Due::Now);
        assert_eq!(
            due(Some(now), 3, D, now),
            Due::Now,
            "exactly due counts as due, or a tick landing on the instant waits a whole round"
        );
    }

    /// Scheduling happens once. A tick that arrives while an attempt is
    /// pending must not push the deadline further out, or a busy window would
    /// starve the reconnect forever.
    #[test]
    fn ticking_repeatedly_does_not_move_a_pending_deadline() {
        let start = Instant::now();
        let at = start + D;
        for step in [0u64, 1, 100, 500] {
            let now = start + Duration::from_millis(step);
            assert_eq!(due(Some(at), 3, D, now), Due::Wait, "at +{step}ms");
        }
        assert_eq!(due(Some(at), 3, D, start + D), Due::Now);
    }
}

#[cfg(test)]
mod claims_tests {
    use super::*;

    fn open(ids: &[WorkspaceId]) -> HashSet<WorkspaceId> {
        ids.iter().copied().collect()
    }

    fn attached() -> ClaimOutcome {
        ClaimOutcome::Attached {
            took_over_from: None,
        }
    }

    /// Claims `ws` over the current link the way the pump would, and lands it.
    fn hold(claims: &mut Claims, ws: WorkspaceId) {
        let due = claims.due(&open(&[ws]));
        assert_eq!(due.len(), 1);
        let generation = claims.generation;
        assert_eq!(claims.finish(ws, generation, attached()), Settled::Held);
    }

    #[test]
    fn a_window_showing_a_workspace_claims_it() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();
        assert_eq!(claims.due(&open(&[ws])), vec![(ws, Claim::IfFree)]);
        assert!(
            claims.due(&open(&[ws])).is_empty(),
            "a claim on the wire is not sent again every tick"
        );
        assert_eq!(
            claims.finish(ws, claims.generation, attached()),
            Settled::Held
        );
        assert!(
            claims.due(&open(&[ws])).is_empty(),
            "held is held until the link changes"
        );
        assert_eq!(claims.status(ws), None, "this window drives it: no strip");
    }

    #[test]
    fn opening_a_workspace_on_purpose_takes_it_over() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();
        claims.explicit.insert(ws);
        assert_eq!(claims.due(&open(&[ws])), vec![(ws, Claim::Take)]);
        assert_eq!(
            claims.finish(
                ws,
                claims.generation,
                ClaimOutcome::Attached {
                    took_over_from: Some("laptop".into()),
                },
            ),
            Settled::Held
        );
        assert!(
            !claims.explicit.contains(&ws),
            "the takeover is spent; a later reconnect claims politely"
        );
    }

    #[test]
    fn a_remote_client_taking_the_workspace_puts_the_window_in_taken_over() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();
        hold(&mut claims, ws);

        claims.preempt(ws, "laptop".into());
        assert_eq!(
            claims.status(ws),
            Some(RemoteStatus::Preempted {
                by: "laptop".into()
            })
        );
        assert!(!claims.status(ws).unwrap().accepts_input());
        assert!(
            claims.due(&open(&[ws])).is_empty(),
            "a workspace someone else holds is never reclaimed by the pump"
        );
        assert_eq!(
            claims.gate(ws, Some("laptop"), "studio"),
            Gate::Yield { newly: false },
            "nor rebuilt under the client that has it"
        );
    }

    /// Restore, relaunch, reconnect: a workspace another client holds is not
    /// claimed from under it. The window opens taken over.
    #[test]
    fn a_restored_window_yields_a_workspace_someone_else_holds() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();

        assert_eq!(claims.due(&open(&[ws])), vec![(ws, Claim::IfFree)]);
        assert_eq!(
            claims.finish(ws, claims.generation, ClaimOutcome::HeldBy("laptop".into())),
            Settled::Preempted
        );
        assert_eq!(
            claims.status(ws),
            Some(RemoteStatus::Preempted {
                by: "laptop".into()
            })
        );
        for _ in 0..3 {
            claims.new_link();
            assert!(
                claims.due(&open(&[ws])).is_empty(),
                "no reconnect ever takes it back on its own"
            );
        }
    }

    #[test]
    fn a_hydration_yields_to_another_holder_unless_the_user_asked() {
        let mut claims = Claims::default();
        let (restored, asked, free, stale_self) = (
            WorkspaceId::new(),
            WorkspaceId::new(),
            WorkspaceId::new(),
            WorkspaceId::new(),
        );
        assert_eq!(
            claims.gate(restored, Some("laptop"), "studio"),
            Gate::Yield { newly: true }
        );
        assert!(claims.preempted.contains_key(&restored));

        claims.explicit.insert(asked);
        assert_eq!(claims.gate(asked, Some("laptop"), "studio"), Gate::Proceed);

        assert_eq!(claims.gate(free, None, "studio"), Gate::Proceed);
        assert_eq!(
            claims.gate(stale_self, Some("studio"), "studio"),
            Gate::Proceed,
            "this machine's own name is a connection of ours the daemon has not dropped yet"
        );
    }

    /// A link that comes back re-claims what the window was holding, and only
    /// that: a workspace it had been pushed off stays with whoever pushed.
    #[test]
    fn a_reconnect_reclaims_held_workspaces_and_only_those() {
        let mut claims = Claims::default();
        let (held, taken) = (WorkspaceId::new(), WorkspaceId::new());
        hold(&mut claims, held);
        hold(&mut claims, taken);
        claims.preempt(taken, "laptop".into());

        claims.new_link();
        assert_eq!(
            claims.due(&open(&[held, taken])),
            vec![(held, Claim::IfFree)],
            "held comes back, politely in case someone took it while the link was down"
        );
    }

    #[test]
    fn an_answer_over_a_dead_link_does_not_count_on_the_new_one() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();
        let _ = claims.due(&open(&[ws]));
        let old = claims.generation;
        claims.new_link();
        assert_eq!(
            claims.finish(ws, old, ClaimOutcome::Failed("link closed".into())),
            Settled::Stale
        );
        assert_eq!(
            claims.due(&open(&[ws])),
            vec![(ws, Claim::IfFree)],
            "the new link still owes the claim"
        );
    }

    #[test]
    fn take_back_reclaims_and_a_refusal_puts_the_takeover_back() {
        let mut claims = Claims::default();
        let ws = WorkspaceId::new();
        hold(&mut claims, ws);
        claims.preempt(ws, "laptop".into());

        assert!(claims.take_back(ws));
        assert_eq!(
            claims.status(ws),
            Some(RemoteStatus::Connecting),
            "no second Take Back button while the first is on the wire"
        );
        assert_eq!(claims.due(&open(&[ws])), vec![(ws, Claim::Take)]);
        assert_eq!(
            claims.finish(ws, claims.generation, ClaimOutcome::Failed("busy".into())),
            Settled::Refused
        );
        assert_eq!(
            claims.status(ws),
            Some(RemoteStatus::Preempted {
                by: "laptop".into()
            })
        );
        assert!(claims.due(&open(&[ws])).is_empty(), "and it is not retried");

        assert!(claims.take_back(ws));
        let _ = claims.due(&open(&[ws]));
        assert_eq!(
            claims.finish(ws, claims.generation, attached()),
            Settled::Reclaimed,
            "a landed Take Back rebuilds the window from the tree"
        );
        assert_eq!(claims.status(ws), None);
        assert!(!claims.take_back(ws), "nothing left to take back");
    }

    #[test]
    fn a_closed_window_lets_go_of_what_it_held() {
        let mut claims = Claims::default();
        let (kept, closed, lost) = (WorkspaceId::new(), WorkspaceId::new(), WorkspaceId::new());
        hold(&mut claims, kept);
        hold(&mut claims, closed);
        hold(&mut claims, lost);
        claims.preempt(lost, "laptop".into());

        assert_eq!(
            claims.prune(&open(&[kept])),
            vec![closed],
            "only what this window still held is detached; a taken-over one is not ours"
        );
        assert!(!claims.preempted.contains_key(&lost));
        assert!(claims.due(&open(&[kept])).is_empty());
    }

    #[gpui::test]
    fn a_taken_over_local_workspace_refuses_input(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let ws = WorkspaceId::new();
            assert!(crate::ui::remote_workspace::workspace_accepts_input(cx, ws));
            cx.default_global::<LocalLink>()
                .claims
                .preempt(ws, "laptop".into());
            assert!(crate::ui::remote_workspace::workspace_is_preempted(cx, ws));
            assert!(!crate::ui::remote_workspace::workspace_accepts_input(
                cx, ws
            ));
            assert_eq!(
                crate::ui::remote_workspace::workspace_input_notice(cx, ws),
                Some(crate::ui::i18n::t(
                    crate::ui::i18n::L10nKey::RemoteNoticePreempted
                ))
            );
            assert_eq!(LocalLink::preempted(cx), vec![ws]);

            LocalLink::take_back(cx, ws);
            assert!(
                !crate::ui::remote_workspace::workspace_is_preempted(cx, ws),
                "tree sync may run again once the Take Back is out"
            );
        });
    }
}

#[cfg(test)]
mod relink_tests {
    use super::*;
    use std::time::{Duration, Instant};

    const MS: Duration = Duration::from_millis(1);

    fn link(generation: u64, since: Instant) -> Option<LinkNow> {
        Some(LinkNow { generation, since })
    }

    /// A pane that died at `died`, on a daemon this process has known since
    /// well before then.
    fn setup() -> (DeadPanes<u32>, Instant, Option<LinkNow>) {
        let since = Instant::now();
        let died = since + Duration::from_secs(60);
        (DeadPanes::default(), died, link(1, since))
    }

    #[test]
    fn a_dropped_link_waits_out_the_grace_before_the_first_ask() {
        let (mut dead, died, l) = setup();
        assert_eq!(dead.sight(7, died, l, died), Sighting::Wait);
        assert_eq!(
            dead.sight(7, died, l, died + RELINK_GRACE - MS),
            Sighting::Wait,
            "a takeover announced on the control link gets the grace to land"
        );
        assert_eq!(dead.sight(7, died, l, died + RELINK_GRACE), Sighting::Dial);
        assert_eq!(
            dead.sight(7, died, l, died + RELINK_GRACE * 5),
            Sighting::Wait,
            "one ask at a time: a second Attach would kick the first"
        );
    }

    #[test]
    fn a_pane_first_seen_late_is_asked_for_at_once() {
        let (mut dead, died, l) = setup();
        assert_eq!(
            dead.sight(7, died, l, died + Duration::from_secs(10)),
            Sighting::Dial,
            "the grace runs from the drop, not from when the pump noticed it"
        );
    }

    #[test]
    fn nothing_is_asked_while_the_control_link_is_down() {
        let (mut dead, died, l) = setup();
        let late = died + Duration::from_secs(10);
        assert_eq!(dead.sight(7, died, None, late), Sighting::Wait);
        assert_eq!(dead.sight(7, died, l, late), Sighting::Dial);
    }

    #[test]
    fn a_pane_that_died_with_an_earlier_daemon_is_abandoned() {
        let (mut dead, died, _) = setup();
        let replaced = link(2, died + Duration::from_secs(3));
        assert_eq!(
            dead.sight(7, died, replaced, died + Duration::from_secs(5)),
            Sighting::Abandon,
            "the id was given out by another daemon process; here it may name another pane"
        );
        assert!(dead.panes.is_empty());
    }

    #[test]
    fn a_pane_seen_before_the_daemon_was_replaced_is_abandoned_too() {
        let (mut dead, died, l) = setup();
        assert_eq!(dead.sight(7, died, l, died), Sighting::Wait);
        let replaced = link(2, died + Duration::from_secs(3));
        assert_eq!(
            dead.sight(7, died, replaced, died + Duration::from_secs(5)),
            Sighting::Abandon
        );
    }

    #[test]
    fn a_control_link_that_reconnected_to_the_same_daemon_changes_nothing() {
        let (mut dead, died, l) = setup();
        let since = l.unwrap().since;
        assert_eq!(dead.sight(7, died, l, died), Sighting::Wait);
        assert_eq!(
            dead.sight(7, died, link(2, since), died + RELINK_GRACE),
            Sighting::Dial
        );
    }

    #[test]
    fn misses_back_off() {
        let (mut dead, died, l) = setup();
        let t1 = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, t1), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Missed, t1);
        assert_eq!(dead.misses(7), 1);
        assert_eq!(
            dead.sight(7, died, l, t1 + Duration::from_secs(1) - MS),
            Sighting::Wait
        );
        let t2 = t1 + Duration::from_secs(1);
        assert_eq!(dead.sight(7, died, l, t2), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Missed, t2);
        assert_eq!(
            dead.sight(7, died, l, t2 + Duration::from_secs(2) - MS),
            Sighting::Wait
        );
        assert_eq!(
            dead.sight(7, died, l, t2 + Duration::from_secs(2)),
            Sighting::Dial
        );
    }

    #[test]
    fn a_refusal_forgets_the_pane() {
        let (mut dead, died, l) = setup();
        assert_eq!(dead.sight(7, died, l, died + RELINK_GRACE), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Refused, died + RELINK_GRACE);
        assert!(dead.panes.is_empty());
    }

    #[test]
    fn a_stale_answer_is_asked_again_against_the_link_there_is_now() {
        let (mut dead, died, l) = setup();
        let t = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, t), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Stale, t);
        assert_eq!(dead.misses(7), 0, "a dropped answer is not a miss");
        let since = l.unwrap().since;
        assert_eq!(dead.sight(7, died, link(2, since), t), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Stale, t);
        assert_eq!(
            dead.sight(7, died, link(3, died + MS), t + MS),
            Sighting::Abandon
        );
    }

    /// A daemon that keeps dropping one pane must not be asked for it, and
    /// replay its whole ring, once a second for ever.
    #[test]
    fn a_pane_that_keeps_dropping_right_after_coming_back_backs_off() {
        let (mut dead, mut died, l) = setup();
        let mut now = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, now), Sighting::Dial);
        for wait in [1u64, 2, 4, 8] {
            dead.finish(7, RelinkOutcome::Back, now);
            dead.prune(&HashSet::new(), now + MS);
            died = now + Duration::from_millis(100);
            let due = died + Duration::from_secs(wait);
            assert_eq!(
                dead.sight(7, died, l, due - MS),
                Sighting::Wait,
                "wait {wait}s"
            );
            assert_eq!(dead.sight(7, died, l, due), Sighting::Dial, "wait {wait}s");
            now = due;
        }
    }

    #[test]
    fn a_pane_that_held_starts_over() {
        let (mut dead, died, l) = setup();
        let t = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, t), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Missed, t);
        assert_eq!(
            dead.sight(7, died, l, t + Duration::from_secs(1)),
            Sighting::Dial
        );
        let back = t + Duration::from_secs(1);
        dead.finish(7, RelinkOutcome::Back, back);
        dead.prune(&HashSet::new(), back + RELINK_STEADY - MS);
        assert_eq!(dead.panes.len(), 1, "not steady yet");
        dead.prune(&HashSet::new(), back + RELINK_STEADY);
        assert!(dead.panes.is_empty());

        let again = back + Duration::from_secs(120);
        assert_eq!(dead.sight(7, again, l, again), Sighting::Wait);
        assert_eq!(dead.misses(7), 0);
        assert_eq!(
            dead.sight(7, again, l, again + RELINK_GRACE),
            Sighting::Dial
        );
    }

    #[test]
    fn prune_keeps_a_pane_being_asked_for() {
        let (mut dead, died, l) = setup();
        let t = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, t), Sighting::Dial);
        dead.prune(&HashSet::new(), t);
        assert_eq!(dead.panes.len(), 1, "its answer still has to land");
        dead.finish(7, RelinkOutcome::Missed, t);
        dead.prune(&HashSet::new(), t);
        assert!(dead.panes.is_empty(), "closed while it was dead");
    }

    /// Runs [`dial_on_pane_daemon`] with the pane socket answering `answer`;
    /// what came of it, and whether the `Attach` went out.
    fn dial_checked(expected: Option<&str>, answer: Option<&str>) -> (anyhow::Result<()>, bool) {
        let opened = std::cell::Cell::new(false);
        let result = dial_on_pane_daemon(
            expected,
            || answer.map(str::to_owned),
            || {
                opened.set(true);
                Ok(())
            },
        );
        (result, opened.get())
    }

    #[test]
    fn the_same_pane_daemon_is_asked() {
        let (result, opened) = dial_checked(Some("a"), Some("a"));
        assert!(result.is_ok() && opened);
    }

    #[test]
    fn another_pane_daemon_is_not_asked() {
        let (result, opened) = dial_checked(Some("a"), Some("b"));
        assert!(!opened, "its pane 3 may be someone else's shell");
        let e = result.expect_err("replaced");
        let replaced = pane_daemon_replaced(&e).expect("says it was replaced");
        assert_eq!((replaced.was.as_str(), replaced.now.as_str()), ("a", "b"));
    }

    #[test]
    fn a_pane_daemon_that_does_not_say_who_it_is_is_asked_again_later() {
        let (result, opened) = dial_checked(Some("a"), None);
        assert!(
            !opened,
            "an Attach on a replaced daemon would not fail by itself"
        );
        let e = result.expect_err("no answer");
        assert!(
            pane_daemon_replaced(&e).is_none() && !crate::terminal::attach_refused(&e),
            "a miss, tried again after the backoff, not given up on: {e:#}"
        );
    }

    #[test]
    fn with_nothing_recorded_the_attach_stands_on_its_own() {
        assert!(dial_checked(None, Some("b")).1);
        assert!(
            dial_checked(None, None).1,
            "a daemon too old to name itself"
        );
    }

    #[test]
    fn a_replacement_is_found_in_any_cause() {
        let e = anyhow::Error::new(PaneDaemonReplaced {
            was: "a".into(),
            now: "b".into(),
        })
        .context("relink pane 3");
        assert!(pane_daemon_replaced(&e).is_some());
        assert!(pane_daemon_replaced(&anyhow::anyhow!("connection refused")).is_none());
    }

    #[test]
    fn the_pane_daemon_is_recorded_as_the_control_link_comes_up() {
        let mut recorded = None;
        assert!(
            !note_pane_instance(&mut recorded, Some("a".into())),
            "the first one seen replaced nothing"
        );
        assert_eq!(recorded.as_deref(), Some("a"));
        assert!(!note_pane_instance(&mut recorded, Some("a".into())));
        assert!(
            !note_pane_instance(&mut recorded, None),
            "no answer is no news"
        );
        assert_eq!(recorded.as_deref(), Some("a"), "and forgets nothing");
        assert!(note_pane_instance(&mut recorded, Some("b".into())));
        assert_eq!(recorded.as_deref(), Some("b"));
    }

    #[test]
    fn a_control_link_coming_up_starts_the_clock_only_for_a_new_process() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut link = LocalLink::default();
        assert!(!link.note_daemons("c1", Some("p1".into()), at(0)));
        assert_eq!(link.instance_since, Some(at(0)), "the first one seen");

        assert!(!link.note_daemons("c1", Some("p1".into()), at(1)));
        assert_eq!(link.instance_since, Some(at(0)), "a hiccup changes nothing");

        assert!(!link.note_daemons("c1", None, at(2)));
        assert_eq!(
            link.instance_since,
            Some(at(0)),
            "nor does a question unanswered"
        );
        assert_eq!(link.pane_instance.as_deref(), Some("p1"));

        assert!(!link.note_daemons("c1", Some("p2".into()), at(3)));
        assert_eq!(
            link.instance_since,
            Some(at(3)),
            "the pane daemon was replaced under a control daemon that was not"
        );

        assert!(link.note_daemons("c2", Some("p2".into()), at(4)));
        assert_eq!(link.instance_since, Some(at(4)), "a restart");

        assert!(link.note_daemons("c3", None, at(5)));
        assert_eq!(
            link.pane_instance, None,
            "a restart whose pane socket did not answer: p2 most likely went with c2"
        );

        assert!(!link.note_daemons("", None, at(6)));
        assert_eq!(
            link.instance_since,
            Some(at(6)),
            "a daemon too old to name itself may be new on every connect"
        );
    }

    #[test]
    fn panes_are_kept_apart() {
        let (mut dead, died, l) = setup();
        let t = died + RELINK_GRACE;
        assert_eq!(dead.sight(7, died, l, t), Sighting::Dial);
        assert_eq!(dead.sight(8, died, l, t), Sighting::Dial);
        dead.finish(7, RelinkOutcome::Missed, t);
        assert_eq!(dead.misses(8), 0);
    }
}

#[cfg(all(test, unix))]
mod relink_gpui_tests {
    use super::*;
    use crate::daemon::protocol::{ClientMsg, DaemonMsg};
    use crate::daemon::transport::Stream;
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// A control link that is up, to a server in this process.
    fn connected_control_client() -> Arc<ControlClient> {
        use tty7_core::daemon::control::ControlHello;
        use tty7_core::host::local::LocalHost;
        use tty7_core::host::server::{Services, serve_with};

        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _ = serve_with(server, LocalHost::new(), Services::none());
        });
        let hello = ControlHello::gui("relink-test", "relink-test-host");
        Arc::new(ControlClient::over_unix(client, &hello, Box::new(|_| {})).unwrap())
    }

    /// A window on a local workspace showing one pane, registered and linked
    /// the way a running app has it, with the daemon's end of that pane's link.
    fn window_with_a_local_pane(
        cx: &mut TestAppContext,
    ) -> (
        Entity<crate::ui::app::Tty7App>,
        VisualTestContext,
        Stream,
        Entity<crate::terminal::view::TerminalView>,
    ) {
        let (app, mut vcx, daemon) = crate::ui::app::test_window::harness_with_pane(cx);
        let view = app.update(&mut vcx, |app, _| app.panes()[0].clone());
        let weak = app.downgrade();
        vcx.update(|window, cx| {
            let ws = app.read(cx).workspace;
            let entry = crate::core::session::WindowView {
                id: ws,
                open: true,
                ..Default::default()
            };
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: Some(ws),
                },
            );
            crate::ui::windows::WindowRegistry::init(cx);
            crate::ui::windows::WindowRegistry::register(cx, ws, window.window_handle(), weak);
            let link = cx.default_global::<LocalLink>();
            link.client = Some(connected_control_client());
            link.instance_since = Some(Instant::now());
        });
        (app, vcx, daemon, view)
    }

    fn wait_for(vcx: &mut VisualTestContext, what: &str, mut done: impl FnMut(&mut App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            vcx.run_until_parked();
            if vcx.update(|_, cx| done(cx)) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The daemon's side of a dialer: each dial gets a fresh link whose far
    /// end is kept here, and is counted.
    #[derive(Clone, Default)]
    struct FakeDaemon {
        dials: Arc<Mutex<Vec<(u64, Stream)>>>,
    }

    impl FakeDaemon {
        fn dialer(&self) -> RelinkDialer {
            let dials = self.dials.clone();
            Arc::new(move |pane_id, _size, _w, _h| {
                let (client, daemon) = crate::terminal::view::test_stream_pair();
                dials.lock().unwrap().push((pane_id, daemon));
                Ok((client, Vec::new()))
            })
        }

        fn count(&self) -> usize {
            self.dials.lock().unwrap().len()
        }
    }

    fn row(view: &Entity<crate::terminal::view::TerminalView>, cx: &App, len: usize) -> String {
        use alacritty_terminal::index::{Column, Line};
        let term = view.read(cx).terminal.term.clone();
        let term = term.lock();
        let grid = term.grid();
        (0..len).map(|c| grid[Line(0)][Column(c)].c).collect()
    }

    /// The whole point: the daemon closes a local pane's link while its shell
    /// runs on, and the window asks for the pane back on its own — after the
    /// grace, once — adopts the new link, shows what the daemon replays on it,
    /// and sends the user's typing down it.
    #[gpui::test]
    fn a_local_pane_whose_link_the_daemon_closed_comes_back_by_itself(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();

        DaemonMsg::Error("this client fell behind".into())
            .encode(&mut { daemon })
            .unwrap();
        wait_for(&mut vcx, "the pane to notice its link died", |cx| {
            view.read(cx).wants_local_relink()
        });
        let died = Instant::now();

        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0, "nothing is asked inside the grace");

        while died.elapsed() < RELINK_GRACE + Duration::from_millis(50) {
            std::thread::sleep(Duration::from_millis(20));
        }
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        wait_for(&mut vcx, "the relinked pane to be adopted", |cx| {
            !view.read(cx).terminal.exited
        });
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 1, "one ask, and none once it is back");

        let (pane_id, mut new_daemon) = fake.dials.lock().unwrap().pop().unwrap();
        assert_eq!(pane_id, 1, "the pane is asked for by its own id");
        vcx.update(|_, cx| {
            let view = view.read(cx);
            assert_eq!(view.title, "tty7");
            assert!(view.link_death().is_none());
        });

        DaemonMsg::Output(b"replayed".to_vec())
            .encode(&mut new_daemon)
            .unwrap();
        wait_for(&mut vcx, "the replay to reach the grid", |cx| {
            row(&view, cx, 8) == "replayed"
        });

        vcx.update(|_, cx| {
            view.read(cx).terminal.write(b"ls\r".to_vec());
        });
        new_daemon
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        loop {
            match ClientMsg::read(&mut new_daemon).expect("the pane writes to its new link") {
                ClientMsg::Input(bytes) => {
                    assert_eq!(bytes, b"ls\r".to_vec());
                    break;
                }
                _ => continue,
            }
        }
    }

    /// An answer that lands after the control link changed may come from
    /// another daemon than the one asked: it is dropped, and the pane asked
    /// for again over the link there is now.
    #[gpui::test]
    fn an_answer_over_a_link_that_changed_meanwhile_is_dropped(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));

        vcx.update(|_, cx| {
            pump_local_relinks_with(cx, &dial);
            // The control link reconnects while the ask is out.
            cx.default_global::<LocalLink>().claims.new_link();
        });
        vcx.run_until_parked();
        assert_eq!(fake.count(), 1);
        vcx.update(|_, cx| {
            let view = view.read(cx);
            assert!(view.terminal.exited, "the answer was not adopted");
            assert!(
                view.wants_local_relink(),
                "and the pane is up for asking again"
            );
        });

        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        wait_for(&mut vcx, "the second ask to be adopted", |cx| {
            !view.read(cx).terminal.exited
        });
        assert_eq!(fake.count(), 2);
    }

    /// Taken over while the ask was out: the answer is not adopted, so the
    /// client that took the workspace keeps its panes.
    #[gpui::test]
    fn an_answer_for_a_workspace_taken_over_meanwhile_is_dropped(cx: &mut TestAppContext) {
        let (app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));

        vcx.update(|_, cx| {
            pump_local_relinks_with(cx, &dial);
            let ws = app.read(cx).workspace;
            cx.default_global::<LocalLink>()
                .claims
                .preempt(ws, "another-machine".into());
        });
        vcx.run_until_parked();
        assert_eq!(fake.count(), 1);
        vcx.update(|_, cx| assert!(view.read(cx).terminal.exited, "not adopted"));
    }

    /// A pause leaves a pane's backoff where it was: a window whose layout is
    /// pulled again and again must not hand a flapping pane a fresh clock.
    #[gpui::test]
    fn a_pause_keeps_the_backoff(cx: &mut TestAppContext) {
        let (app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let failing: RelinkDialer =
            Arc::new(|_, _, _, _| Err(anyhow::anyhow!("connect to daemon: refused")));
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &failing));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                cx.default_global::<LocalLink>()
                    .dead_panes
                    .misses(view.entity_id()),
                1
            );
            let ws = app.read(cx).workspace;
            crate::ui::tree_sync::mark_pulling_for_test(cx, ws);
            pump_local_relinks_with(cx, &failing);
            assert_eq!(
                cx.default_global::<LocalLink>()
                    .dead_panes
                    .misses(view.entity_id()),
                1,
                "still on the books while paused"
            );
        });
    }

    /// The daemon says the pane is gone: asked once, never again.
    #[gpui::test]
    fn a_refused_pane_is_not_asked_for_again(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let asked = Arc::new(Mutex::new(0usize));
        let counted = asked.clone();
        let dial: RelinkDialer = Arc::new(move |pane_id, _, _, _| {
            *counted.lock().unwrap() += 1;
            Err(crate::terminal::attach_refusal_for_test(&format!(
                "no such pane {pane_id}"
            )))
        });
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        for _ in 0..3 {
            vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
            vcx.run_until_parked();
        }
        assert_eq!(*asked.lock().unwrap(), 1);
        vcx.update(|_, cx| {
            let view = view.read(cx);
            assert!(!view.wants_local_relink());
            assert_eq!(view.title, "tty7 — disconnected", "it keeps its face");
        });
    }

    /// Any other failure is tried again, after the backoff.
    #[gpui::test]
    fn a_failed_ask_is_tried_again_after_the_backoff(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let asked = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let counted = asked.clone();
        let dial: RelinkDialer = Arc::new(move |_, _, _, _| {
            counted.lock().unwrap().push(Instant::now());
            Err(anyhow::anyhow!("connect to daemon: connection refused"))
        });
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(asked.lock().unwrap().len(), 1, "not before the backoff");
        vcx.update(|_, cx| assert!(view.read(cx).wants_local_relink()));
        std::thread::sleep(Duration::from_millis(1050));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(asked.lock().unwrap().len(), 2);
    }

    /// The pane socket answers for another daemon process than the one this
    /// process saw: the pane is given up on, not asked for by an id that
    /// names nothing — or somebody else's shell — there.
    #[gpui::test]
    fn a_pane_daemon_that_was_replaced_is_not_asked(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let asked = Arc::new(Mutex::new(0usize));
        let counted = asked.clone();
        let dial: RelinkDialer = Arc::new(move |_, _, _, _| {
            *counted.lock().unwrap() += 1;
            Err(anyhow::Error::new(PaneDaemonReplaced {
                was: "a".into(),
                now: "b".into(),
            }))
        });
        let since = vcx.update(|_, cx| {
            let link = cx.default_global::<LocalLink>();
            link.pane_instance = Some("a".into());
            link.instance_since
        });
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        for _ in 0..3 {
            vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
            vcx.run_until_parked();
        }
        assert_eq!(*asked.lock().unwrap(), 1);
        vcx.update(|_, cx| {
            assert!(!view.read(cx).wants_local_relink());
            let link = cx.default_global::<LocalLink>();
            assert_eq!(
                link.pane_instance.as_deref(),
                Some("b"),
                "the new process is learned, so the panes it gives out can come back"
            );
            assert!(
                link.instance_since > since,
                "and what died before now is given up on, as after a restart"
            );
        });
    }

    /// A window whose layout is being pulled may be rebuilt, panes and all;
    /// a rebuild attaches what it puts up.
    #[gpui::test]
    fn a_window_being_rebuilt_is_left_to_the_rebuild(cx: &mut TestAppContext) {
        let (app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        vcx.update(|_, cx| {
            let ws = app.read(cx).workspace;
            crate::ui::tree_sync::mark_pulling_for_test(cx, ws);
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0);
    }

    /// Exited is the end of a pane, not a dropped link: nothing asks for it.
    #[gpui::test]
    fn a_local_pane_whose_child_exited_is_left_alone(cx: &mut TestAppContext) {
        let (_app, mut vcx, mut daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        DaemonMsg::Exited { code: Some(0) }
            .encode(&mut daemon)
            .unwrap();
        wait_for(&mut vcx, "the exit", |cx| view.read(cx).terminal.exited);
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0);
    }

    /// Taken over by another client: the panes are theirs now.
    #[gpui::test]
    fn a_taken_over_workspace_is_not_asked_for(cx: &mut TestAppContext) {
        let (app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        vcx.update(|_, cx| {
            let ws = app.read(cx).workspace;
            cx.default_global::<LocalLink>()
                .claims
                .preempt(ws, "another-machine".into());
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0);
    }

    /// With the control link down, the daemon may be gone or replaced; the
    /// pump waits for the link to say which.
    #[gpui::test]
    fn nothing_is_asked_while_the_control_link_is_down(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        vcx.update(|_, cx| cx.default_global::<LocalLink>().client = None);
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0);
    }

    /// The daemon came back as another process: the pane id names another
    /// pane there, so the pane is given up on rather than asked for.
    #[gpui::test]
    fn a_pane_that_died_with_the_previous_daemon_is_given_up_on(cx: &mut TestAppContext) {
        let (_app, mut vcx, daemon, view) = window_with_a_local_pane(cx);
        let fake = FakeDaemon::default();
        let dial = fake.dialer();
        drop(daemon);
        wait_for(&mut vcx, "the drop", |cx| {
            view.read(cx).wants_local_relink()
        });
        vcx.update(|_, cx| {
            cx.default_global::<LocalLink>().instance_since = Some(Instant::now());
        });
        std::thread::sleep(RELINK_GRACE + Duration::from_millis(50));
        vcx.update(|_, cx| pump_local_relinks_with(cx, &dial));
        vcx.run_until_parked();
        assert_eq!(fake.count(), 0);
        vcx.update(|_, cx| assert!(!view.read(cx).wants_local_relink()));
    }
}
