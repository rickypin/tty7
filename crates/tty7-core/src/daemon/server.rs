use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use crate::daemon::fs_calls;
#[cfg(unix)]
use crate::daemon::held;
use crate::daemon::pane::DaemonPane;
use crate::daemon::protocol::{
    ClientMsg, DaemonMsg, DaemonVersion, LeaseRequest, RemoteKind, write_frame,
};
use crate::daemon::ssh::SshConnection;
use crate::daemon::transport::{self, Stream};

/// The daemon's panes, by id.
///
/// The lock on the map guards the map and nothing else: under it, one
/// `HashMap` call on a `u64` key or an `Arc` value at a time, and never a
/// call into a pane. A pane's own locks can be poisoned, its methods can
/// panic and its `/proc` reads can be slow; none of that runs while every
/// other connection waits for the map, and none of it can leave the map
/// half-changed. So should anything under the lock panic anyway, it has left
/// the map whole, and [`Registry::map`] reads it through the poison rather
/// than passing the panic on to every caller after it.
///
/// Nothing under the lock calls into the scrollback store either: a write or
/// a sweep there that asks the registry asks it in its turn, so the turn is
/// always taken first, and taking it under this lock would deadlock.
struct Registry {
    panes: Mutex<HashMap<u64, Arc<DaemonPane>>>,
    /// How many panes have left the map and are still being closed: one for
    /// each [`Leaving`].
    leaving: Mutex<usize>,
    /// Woken when the last of them is done with.
    none_leaving: Condvar,
    /// How many times a wait for them has looked at that number: for a test
    /// to know how far a wait on another thread has come.
    #[cfg(test)]
    looks: AtomicU64,
    next_id: AtomicU64,
    /// Virtual-session registry attached by the daemon startup once the
    /// machine tree exists; hook child routing writes through it.
    sessions: OnceLock<Arc<crate::daemon::agent_sessions::AgentSessionRegistry>>,
    /// Has the panes hear of what becomes of their subagents.
    subagents_followed: OnceLock<crate::daemon::agent_sessions::AgentSessionActivitySubscription>,
}

impl Registry {
    fn new() -> Self {
        Self {
            panes: Mutex::new(HashMap::new()),
            leaving: Mutex::new(0),
            none_leaving: Condvar::new(),
            #[cfg(test)]
            looks: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            sessions: OnceLock::new(),
            subagents_followed: OnceLock::new(),
        }
    }

    fn set_agent_sessions(
        self: &Arc<Self>,
        sessions: Arc<crate::daemon::agent_sessions::AgentSessionRegistry>,
    ) {
        let registry = Arc::downgrade(self);
        let followed = sessions.subscribe_activity(move |_, _| {
            let Some(registry) = registry.upgrade() else {
                return;
            };
            if let Some(sessions) = registry.agent_sessions() {
                for pane in registry.working() {
                    pane.end_subagent_wait(&sessions);
                }
            }
        });
        let _ = self.subagents_followed.set(followed);
        let _ = self.sessions.set(sessions);
    }

    fn agent_sessions(&self) -> Option<Arc<crate::daemon::agent_sessions::AgentSessionRegistry>> {
        self.sessions.get().cloned()
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Resume naming panes where the previous image left off.
    ///
    /// Reusing a number would be worse than skipping one: a client that
    /// reconnects after a handoff is still holding the old ids, and an `Attach`
    /// for one of them has to find the pane it means or nothing at all.
    #[cfg(unix)]
    fn claim_ids_past(&self, next: u64) {
        self.next_id.fetch_max(next, Ordering::Relaxed);
    }

    fn seed_ids_past(&self, machine: &crate::core::machine::Machine) {
        let max = machine
            .panes
            .iter()
            .map(|p| p.id)
            .chain(
                machine
                    .workspaces
                    .iter()
                    .flat_map(|w| w.tabs.iter())
                    .flat_map(|t| t.root.pane_ids()),
            )
            .max()
            .unwrap_or(0);
        let next = max.saturating_add(1);
        let before = self.next_id.fetch_max(next, Ordering::Relaxed);
        if next > before {
            log::info!("pane ids start at {next} (the tree names panes up to {max})");
        }
    }

    /// The map, whole even if a panic poisoned its lock (see [`Registry`]).
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<DaemonPane>>> {
        self.panes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn insert(&self, pane: Arc<DaemonPane>) {
        // A pane this one replaces is dropped here, after the lock: dropping
        // the last `Arc` of a pane runs its `Drop`, which waits for its shell.
        let replaced = self.map().insert(pane.id, pane);
        drop(replaced);
    }

    fn get(&self, id: u64) -> Option<Arc<DaemonPane>> {
        self.map().get(&id).cloned()
    }

    /// Takes a pane out of the map, to be closed or let go of by the caller.
    fn remove(&self, id: u64) -> Option<Leaving<'_>> {
        // Counted before it is out of the map, so that a stop or a handoff
        // finds it in one place or the other ([`Self::settled`]).
        *self.leaving() += 1;
        let counted = Counted(self);
        let pane = self.map().remove(&id)?;
        Some(Leaving {
            pane,
            _counted: counted,
        })
    }

    fn leaving(&self) -> std::sync::MutexGuard<'_, usize> {
        self.leaving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits, before this process ends or becomes another, for the panes that
    /// have left the map to be closed; until `until` at most.
    ///
    /// A shell is hung up, given a moment, and killed if it is still there
    /// then, and only after that do its commands go back to the history file
    /// they belong in. Nobody would do the rest of it for a pane that is no
    /// longer in the map: a shell that ignores its hangup would outlive its
    /// pane, and what was typed in the pane would be lost.
    fn await_leaving(&self, until: Instant) {
        let limit = until.saturating_duration_since(Instant::now());
        let (left, _) = self
            .none_leaving
            .wait_timeout_while(self.leaving(), limit, |left| {
                #[cfg(test)]
                self.looks.fetch_add(1, Ordering::SeqCst);
                *left > 0
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *left > 0 {
            log::warn!(
                "{} panes are still being closed; not waiting for them",
                *left
            );
        }
    }

    /// The panes in the map at a moment when none that has left it is still
    /// being closed: each pane there was is among these, or closed. That
    /// moment is waited for, for [`LEAVING_LIMIT`] at most.
    #[cfg(unix)]
    fn settled(&self) -> Vec<Arc<DaemonPane>> {
        let until = Instant::now() + LEAVING_LIMIT;
        loop {
            self.await_leaving(until);
            // A close can begin between the wait and this. With the map held
            // it cannot take its pane out, and one that has is counted.
            let map = self.map();
            if *self.leaving() == 0 || Instant::now() >= until {
                return map.values().cloned().collect();
            }
        }
    }

    /// Closes every pane, for a daemon that is stopping.
    ///
    /// Side by side: a shell slow to act on its hangup is given a moment
    /// before it is killed, and whoever asked for the stop waits a few seconds
    /// for all of it before killing the daemon. One after another, those
    /// moments add up with the number of panes.
    fn drain_and_kill(&self) {
        let panes: Vec<Arc<DaemonPane>> = self.map().drain().map(|(_, p)| p).collect();
        let mut closing = Vec::new();
        for pane in panes {
            let closed = pane.clone();
            let started = std::thread::Builder::new()
                .name("tty7-daemon-pane-close".to_string())
                .spawn(move || each_pane(&closed, "kill", |pane| pane.kill()));
            match started {
                Ok(thread) => closing.push(thread),
                Err(e) => {
                    log::warn!("pane {}: no thread to close it on: {e}", pane.id);
                    each_pane(&pane, "kill", |pane| pane.kill());
                }
            }
        }
        for thread in closing {
            let _ = thread.join();
        }
        // And those somebody had begun to close just before.
        self.await_leaving(Instant::now() + LEAVING_LIMIT);
    }

    fn all(&self) -> Vec<Arc<DaemonPane>> {
        self.map().values().cloned().collect()
    }

    fn len(&self) -> usize {
        self.map().len()
    }

    /// [`Self::all`] but the broken panes ([`DaemonPane::is_broken`]): the
    /// ones the loops over every pane do their work on. That work needs what
    /// a broken pane cannot give (its screen, its agent's turn), and asking
    /// for it would only panic again, and write another crash report, on
    /// every pass.
    fn working(&self) -> Vec<Arc<DaemonPane>> {
        let mut panes = self.all();
        panes.retain(|pane| !pane.is_broken());
        panes
    }

    /// What every pane says about itself, asked of each outside the map's
    /// lock: a pane slow to answer holds up this list, but nothing else. A
    /// broken pane says what it last was ([`DaemonPane::info`]).
    fn list(&self) -> Vec<crate::daemon::protocol::PaneInfo> {
        self.all().iter().map(|pane| pane.info()).collect()
    }

    /// The directory a client means by `asked`. For a name that is not UTF-8
    /// a client only has the text it was sent ([`DaemonMsg::Cwd`]), which
    /// names nothing on disk, so the name itself is looked for among the
    /// panes, one of which the client had the text from. Two directories that
    /// share a text cannot be told apart, and neither is taken for the one
    /// meant: the pane then starts where one with a missing directory does.
    fn directory_meant(&self, asked: std::path::PathBuf) -> std::path::PathBuf {
        let is_copy = |text: &str| text.contains(char::REPLACEMENT_CHARACTER);
        if !asked.to_str().is_some_and(is_copy) || fs_calls::is_dir(&asked) {
            return asked;
        }
        let mut meant: Vec<_> = self
            .all()
            .iter()
            .filter_map(|pane| pane.local_cwd())
            .filter(|cwd| cwd.to_str().is_none() && asked.as_os_str() == &*cwd.to_string_lossy())
            .filter(|cwd| fs_calls::is_dir(cwd))
            .collect();
        meant.sort_unstable();
        meant.dedup();
        match meant.len() {
            1 => meant.remove(0),
            found => {
                log::info!(
                    "{} is the text of a name that is not UTF-8; {found} directories of open \
                     panes read like it, so none is taken for it",
                    asked.display()
                );
                asked
            }
        }
    }
}

/// How long a stop or a handoff waits for panes that are being closed. A close
/// takes well under a second, unless something that outlived the shell keeps
/// its terminal open; and a stop that takes too long is made with a SIGKILL.
const LEAVING_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A pane taken out of the [`Registry`], which has it counted until this is
/// dropped. The pane goes first: if nobody else holds it, dropping it is the
/// last part of closing it.
struct Leaving<'a> {
    pane: Arc<DaemonPane>,
    _counted: Counted<'a>,
}

impl std::ops::Deref for Leaving<'_> {
    type Target = Arc<DaemonPane>;

    fn deref(&self) -> &Arc<DaemonPane> {
        &self.pane
    }
}

/// One of [`Registry::leaving`].
struct Counted<'a>(&'a Registry);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let mut left = self.0.leaving();
        *left -= 1;
        if *left == 0 {
            self.0.none_leaving.notify_all();
        }
    }
}

/// `work` on `pane`, with a panic in it kept to that pane: logged, and
/// `None`. For the work done on every pane in turn (snapshots, sweeps, the
/// shutdown's last writes), where one broken pane — a lock poisoned by a
/// panic in a thread of its own — would otherwise end the loop for every
/// pane after it, and the thread running it. (It catches only what unwinds:
/// a build with `panic = "abort"` would end the daemon at the first one.)
fn each_pane<T>(
    pane: &Arc<DaemonPane>,
    what: &str,
    work: impl FnOnce(&Arc<DaemonPane>) -> T,
) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(pane))) {
        Ok(done) => Some(done),
        Err(_) => {
            log::error!(
                "pane {}: {what} panicked{}; skipping it",
                pane.id,
                if pane.is_broken() {
                    " (its state lock is poisoned)"
                } else {
                    ""
                }
            );
            None
        }
    }
}

impl crate::host::server::PaneDirectory for Registry {
    fn pane_count(&self) -> u64 {
        self.len() as u64
    }

    fn panes(&self) -> Vec<crate::daemon::protocol::PaneInfo> {
        self.list()
    }

    fn pane_procs(&self, pane_id: u64) -> crate::daemon::protocol::PaneProcs {
        self.get(pane_id).map(|p| p.procs()).unwrap_or_default()
    }

    fn hibernate_pane(&self, pane_id: u64) {
        hibernate_pane(self, pane_id);
    }

    fn close_pane(&self, pane_id: u64) {
        kill_pane(self, pane_id);
    }

    /// The working panes' ([`Registry::working`]): a broken one cannot read
    /// its agent, and would fail the whole answer.
    fn agent_states(&self) -> Vec<crate::daemon::control::PaneAgentState> {
        let mut states: Vec<_> = self
            .working()
            .iter()
            .filter_map(|p| each_pane(p, "report its agent", |p| p.agent_state()).flatten())
            .collect();
        states.sort_by_key(|s| s.pane_id);
        states
    }
}

/// How often panes are checked for an agent turn that has gone silent past
/// [`crate::daemon::pane::AGENT_STALE_AFTER`]. The threshold is half an hour,
/// so being up to a minute late to notice costs nothing.
const AGENT_STALE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The pane a Codex or jcode hook's report is about, found from the report
/// itself — where a hook runs says nothing for an agent that runs its hooks in
/// a shared server (see [`crate::daemon::pane::codex_report_target`]). `None`
/// for any other agent's report, which goes to the pane the hook named.
///
/// `None` as well for a `codex exec` and its like, which run their hooks
/// themselves: `pid`, the hook, says where that is. Looked for by session and
/// directory, a review that Claude has Codex do in one pane was taken for the
/// Codex of another, which then showed under the review's directory and would
/// have resumed the review's session.
///
/// A broken pane is asked like any other (see
/// [`DaemonPane::codex_candidate`]); a report found to be its own is dropped
/// when it is applied ([`DaemonPane::apply_reported_agent_event`]).
fn codex_report_pane(
    registry: &Registry,
    named: u64,
    pid: u32,
    body: &str,
) -> Option<(Arc<DaemonPane>, crate::core::cli_agent::AgentEvent)> {
    let event = crate::core::cli_agent::parse_agent_event_body(body.as_bytes())?;
    use crate::core::cli_agent::CLIAgent;
    let agent = event
        .agent
        .filter(|a| matches!(a, CLIAgent::Codex | CLIAgent::Jcode))?;
    if agent == CLIAgent::Codex
        && crate::daemon::procinfo::started_by(pid).is_some_and(|argv| {
            crate::core::cli_agent::is_self_contained_codex(
                &argv,
                &crate::core::config::agent_detection_aliases(),
            )
        })
    {
        return None;
    }
    let panes = registry.all();
    let candidates: Vec<_> = panes.iter().map(|p| p.codex_candidate(agent)).collect();
    let target = crate::daemon::pane::codex_report_target(
        &candidates,
        named,
        event.session_id.as_deref(),
        event.cwd.as_deref(),
        event.source.as_deref() == Some("clear"),
    )?;
    // From the same snapshot the candidates were read from, so a target is
    // always found, and a report found to be a broken pane's is never handed
    // to the pane the hook named instead.
    let pane = panes.into_iter().find(|p| p.id == target)?;
    Some((pane, event))
}

fn spawn_agent_stale_sweep(registry: Arc<Registry>) {
    let spawned = std::thread::Builder::new()
        .name("tty7-agent-stale".into())
        .spawn(move || {
            loop {
                std::thread::sleep(AGENT_STALE_SWEEP_INTERVAL);
                expire_stale_agents(&registry);
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the agent status sweep: {e}");
    }
}

/// One pass of the agent status sweep, over the working panes
/// ([`Registry::working`]).
fn expire_stale_agents(registry: &Registry) {
    let sessions = registry.agent_sessions();
    for pane in registry.working() {
        each_pane(&pane, "expire its agent's turn", |p| {
            p.expire_stale_agent(sessions.as_deref())
        });
    }
}

const ORPHAN_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);

fn spawn_orphan_sweep(registry: Arc<Registry>) {
    let spawned = std::thread::Builder::new()
        .name("tty7-orphan-sweep".into())
        .spawn(move || {
            let mut previous: std::collections::HashSet<u64> = std::collections::HashSet::new();
            loop {
                std::thread::sleep(ORPHAN_SWEEP_INTERVAL);
                let Some(store) = crate::core::machine::observed_store() else {
                    continue;
                };
                let machine = store.machine();
                let referenced: std::collections::HashSet<u64> = machine
                    .workspaces
                    .iter()
                    .flat_map(|w| w.tabs.iter())
                    .flat_map(|t| t.root.pane_ids())
                    .collect();
                let orphans: std::collections::HashSet<u64> = running_pane_ids(&registry)
                    .into_iter()
                    .filter(|id| !referenced.contains(id))
                    .collect();
                for id in orphans.intersection(&previous) {
                    log::info!(
                        "pane {id} is running but no workspace tree references it \
                         (kept; the sweep only reports — see spawn_orphan_sweep)"
                    );
                }
                previous = orphans;
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the orphan-pane sweep: {e}");
    }
}

/// The ids of the panes whose shell is running, a broken pane's included
/// ([`DaemonPane::alive`]).
fn running_pane_ids(registry: &Registry) -> std::collections::HashSet<u64> {
    registry
        .all()
        .iter()
        .filter(|pane| pane.alive())
        .map(|pane| pane.id)
        .collect()
}

/// Pane ids that something can still ask to see again: every pane a workspace
/// tree names, plus every pane this daemon is running.
///
/// The registry half matters for a pane spawned since the tree was last
/// written — without it a sweep landing in that window would delete the
/// snapshot of a pane that is very much alive, and the writer would put it
/// back seconds later.
fn restorable_pane_ids(registry: &Registry) -> std::collections::HashSet<u64> {
    // The registry's ids, without asking any pane: a broken pane's last
    // stored screen is still the one to restore it from.
    let mut ids: std::collections::HashSet<u64> = registry.all().iter().map(|p| p.id).collect();
    if let Some(store) = crate::core::machine::observed_store() {
        let machine = store.machine();
        ids.extend(
            machine
                .workspaces
                .iter()
                .flat_map(|w| w.tabs.iter())
                .flat_map(|t| t.root.pane_ids()),
        );
        // And the pane list, not only the panes some tab currently stands on.
        // The two disagree while a window is between layouts — a pane whose
        // tab has been taken down and not yet put back is still a pane the
        // tree knows about — and the cost of being wrong is asymmetric: an
        // extra file is swept a tick later, a missing one is somebody's
        // terminal.
        ids.extend(machine.panes.iter().map(|p| p.id));
    }
    ids
}

/// Keep each pane's stored screen roughly current, and collect what no pane
/// can be asked about any more.
///
/// Only panes whose ring has moved are written, so an idle machine does no IO
/// at all, and the busy pane that most needs a fresh copy is the one that gets
/// it.
///
/// The two sweeps ride along here rather than at startup because this is where
/// the question they ask can be answered: by now the registry holds this
/// daemon's panes and the windows have had time to put their trees back. Both
/// take the same set, because a pane whose screen is still worth restoring is
/// exactly a pane whose commands are still worth carrying.
///
/// Neither sweeps while the tree is not the one last written
/// ([`MachineStore::is_whole`](crate::core::machine::MachineStore::is_whole)):
/// it names none of the panes it lost, and their screens and commands are what
/// a tree put back by hand would restore them from.
fn spawn_snapshot_keeper(registry: Arc<Registry>) {
    let spawned = std::thread::Builder::new()
        .name("tty7-scrollback".into())
        .spawn(move || {
            let mut kept = Kept::default();
            loop {
                std::thread::sleep(crate::daemon::scrollback::SNAPSHOT_INTERVAL);
                save_changed_screens(&registry, &mut kept);
                // Before the sweep, so a closed tab that has aged out takes its
                // screens with it on this pass rather than the next.
                if let Some(store) = crate::core::machine::observed_store() {
                    let now = crate::core::machine::unix_now();
                    for pane in store.expire_closed_tabs(now) {
                        kill_pane(&registry, pane);
                    }
                }
                sweep_what_no_pane_wants(&registry);
                kept.forget_closed(&registry);
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the scrollback writer: {e}");
    }
}

fn sweep_what_no_pane_wants(registry: &Registry) {
    if crate::core::machine::observed_store().is_some_and(|tree| !tree.is_whole()) {
        return;
    }
    let restorable = restorable_pane_ids(registry);
    // The registry asked again in the sweep's turn: a pane started since the
    // list was drawn up may have stored its screen already, and a restored one
    // is about to be what its window's tree names.
    crate::daemon::scrollback::sweep(|id| restorable.contains(&id) || registry.get(id).is_some());
    crate::daemon::history::sweep(&restorable);
}

/// Store `pane`'s screen as it is now, if `wanted` still says so once it is
/// this writer's turn ([`scrollback::store`](crate::daemon::scrollback::store)).
///
/// `None` when nothing was written: the pane's state cannot be read, or
/// storing it panicked (see [`each_pane`]), or `wanted` said no, and whatever
/// it stored before stays. Otherwise the mark the screen was taken at, and
/// whether it, or a screen taken after it, is what is stored now.
fn store_screen(
    pane: &Arc<DaemonPane>,
    wanted: impl FnOnce() -> bool,
) -> Option<(u64, io::Result<()>)> {
    each_pane(pane, "save its screen", |pane| {
        let (segments, title, mark) = pane.scrollback_snapshot();
        let stored =
            crate::daemon::scrollback::store(pane.id, mark, &segments, title.as_deref(), wanted)?;
        Some((mark, stored))
    })
    .flatten()
}

/// Write every pane's screen one last time, on the way out of a shutdown this
/// process was told about.
///
/// The periodic writer covers the deaths nobody gets to prepare for; this
/// covers the ones we do, and makes the copy exact rather than up to
/// [`SNAPSHOT_INTERVAL`](crate::daemon::scrollback::SNAPSHOT_INTERVAL) stale.
/// Nothing is tried twice on the way out; the log says which panes are left
/// with the copy they stored before, if any.
///
/// A broken pane is left out: its state cannot be read, and the screen it
/// last stored stays on disk to be restored from.
fn store_scrollback_now(registry: &Registry) {
    let (mut stored, mut failed) = (0, Vec::new());
    for pane in registry.working() {
        match store_screen(&pane, || true) {
            Some((_, Ok(()))) => stored += 1,
            Some((_, Err(e))) => {
                log::warn!("pane {}'s last screen is not stored: {e}", pane.id);
                failed.push(pane.id);
            }
            None => {}
        }
    }
    if failed.is_empty() {
        log::info!("stored {stored} panes' last screens");
    } else {
        log::warn!(
            "stored {stored} panes' last screens; not panes {failed:?}, which keep the copy they stored before, if any"
        );
    }
}

/// What the snapshot keeper knows between its passes.
#[derive(Default)]
struct Kept {
    /// Per pane, the mark of the screen it last stored. A pane is written
    /// again only once its ring has moved past it.
    marks: HashMap<u64, u64>,
    /// The panes whose last write failed: each is warned about once, not on
    /// every pass, and said again when a write goes through.
    failing: HashSet<u64>,
}

impl Kept {
    fn forget_closed(&mut self, registry: &Registry) {
        self.marks.retain(|id, _| registry.get(*id).is_some());
        self.failing.retain(|id| registry.get(*id).is_some());
    }
}

/// One pass of the snapshot keeper: the screen of every working pane
/// ([`Registry::working`]) whose ring has moved since it was last stored.
///
/// A pane whose write fails keeps its old mark, so the next pass tries it
/// again rather than waiting for its ring to move.
fn save_changed_screens(registry: &Registry, kept: &mut Kept) {
    save_changed_screens_with(registry, kept, |pane| store_if_open(registry, pane));
}

/// The keeper's write. A pane closed since the list was taken is not
/// written: closing it dropped its file, and a write now would only put it
/// back.
fn store_if_open(registry: &Registry, pane: &Arc<DaemonPane>) -> Option<(u64, io::Result<()>)> {
    store_screen(pane, || registry.get(pane.id).is_some())
}

fn save_changed_screens_with(
    registry: &Registry,
    kept: &mut Kept,
    mut store: impl FnMut(&Arc<DaemonPane>) -> Option<(u64, io::Result<()>)>,
) {
    for pane in registry.working() {
        let moved = each_pane(&pane, "read its screen's mark", |pane| {
            kept.marks.get(&pane.id) != Some(&pane.scrollback_mark())
        });
        if moved != Some(true) {
            continue;
        }
        match store(&pane) {
            Some((mark, Ok(()))) => {
                kept.marks.insert(pane.id, mark);
                if kept.failing.remove(&pane.id) {
                    log::info!("pane {}'s screen is stored again", pane.id);
                }
            }
            Some((_, Err(e))) => {
                if kept.failing.insert(pane.id) {
                    log::warn!(
                        "pane {}'s screen is not stored ({e}); trying again every {}s",
                        pane.id,
                        crate::daemon::scrollback::SNAPSHOT_INTERVAL.as_secs()
                    );
                } else {
                    log::debug!("pane {}'s screen is still not stored: {e}", pane.id);
                }
            }
            None => {}
        }
    }
}

/// Turn a client's restore request into the screen its new pane opens with.
///
/// Only read: the file stays for the sweep, which drops it once nothing names
/// the pane it belongs to ([`store_restored_screen`]).
fn restored_screen(
    request: crate::daemon::protocol::RestoreFrom,
) -> Option<crate::daemon::pane::Restore> {
    let (segments, title) = crate::daemon::scrollback::load(request.pane_id)?;
    if segments.is_empty() {
        return None;
    }
    log::info!(
        "pane {}'s last screen is restored into a fresh pane",
        request.pane_id
    );
    Some(crate::daemon::pane::Restore {
        segments,
        banner: request.banner,
        title,
    })
}

/// Store a restored pane's screen at once, rather than waiting for the
/// keeper's next pass (which, not knowing of this write, usually makes it
/// again):
/// once its window has its id, its tree soon names it in place of its
/// predecessor, and a daemon dying before the keeper got to it would leave
/// that name with nothing stored.
///
/// Called once the spawn is answered, so a slow disk does not hold the answer
/// up past the window's wait. The predecessor's file is not dropped here:
/// until the window's tree names the new pane, the old name is the one a
/// restore asks for — after a daemon that died meanwhile, or from a window
/// that gave up waiting and asks again. The sweep drops it once nothing names
/// that pane; until then a second restore of it shows the same screen again.
fn store_restored_screen(registry: &Registry, pane: &Arc<DaemonPane>) {
    if let Some((_, Err(e))) = store_if_open(registry, pane) {
        log::warn!(
            "pane {}'s restored screen is not stored yet ({e}); the keeper tries again",
            pane.id
        );
    }
}

/// Whether a pane restored from `dead` takes its place, taking over its
/// commands: when `dead` has left the registry, or is broken. A broken pane's
/// shell is out of reach (its input is refused and its output no longer read),
/// and its window is asking for the pane that stands in for it. One still in
/// the registry and working only has its screen copied, even if its shell has
/// exited and it is about to be reaped: its commands go back to the shell's
/// own history when it is dropped.
fn takes_the_place_of(registry: &Registry, dead: u64) -> bool {
    registry.get(dead).is_none_or(|pane| pane.is_broken())
}

/// Close a pane for good: stop it, drop it from the registry, and drop the copy
/// of its screen.
///
/// A stored screen exists so a pane can survive a death nobody chose. A pane
/// the user closed is not that; keeping its output on disk afterwards would
/// only be a way for it to turn up in some later restore.
///
/// [`DaemonPane::close`] sees to the clients still on it.
fn kill_pane(registry: &Registry, pane_id: u64) {
    if let Some(pane) = registry.remove(pane_id) {
        pane.close();
    }
    crate::daemon::scrollback::forget(pane_id);
}

/// Stop a pane whose tab is going to sleep, keeping its screen.
///
/// [`kill_pane`] with the other half of the bargain: the screen is written one
/// last time, exactly, and left on disk rather than dropped, so the pane that
/// wakes in this one's place opens showing it — the same restore a daemon that
/// died unannounced gets, asked for the same way. The tree still names this
/// pane, which is what keeps the sweeps off the file until then.
fn hibernate_pane(registry: &Registry, pane_id: u64) {
    let Some(pane) = registry.remove(pane_id) else {
        return;
    };
    // A broken pane's screen cannot be read; the one it last stored is
    // kept. It is closed either way: it has left the registry, and the
    // window is putting its tab to sleep whatever the disk says.
    if !pane.is_broken()
        && let Some((_, Err(e))) = store_screen(&pane, || true)
    {
        log::warn!(
            "pane {pane_id} sleeps without its last screen stored ({e}); it wakes to the one stored before, if any"
        );
    }
    pane.close();
}

fn ssh_connection_for(
    registry: &Registry,
    pane_id: u64,
) -> Result<Arc<crate::daemon::ssh::SshConnection>, String> {
    let pane = registry
        .get(pane_id)
        .ok_or_else(|| format!("no such pane {pane_id}"))?;
    pane.ssh_connection().ok_or_else(|| {
        "pane has no native SSH connection (SFTP needs a native-SSH pane)".to_string()
    })
}

/// `eprintln!` for a process that may have no standard error.
///
/// A daemon started through the Windows clean-parent path (see
/// `daemon::spawn::windows`) has NULL standard handles: naming a logical parent
/// makes handle inheritance follow *that* process, so tty7 cannot hand the
/// child a `NUL` handle the way the ordinary `Stdio::null()` path does. On
/// Windows a failed write to stderr makes `eprintln!` panic, which would kill
/// the daemon before it serves anything. These notes are diagnostics for
/// someone running the daemon in a terminal; dropping them is the right
/// outcome when nobody is there to read them.
macro_rules! startup_note {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub fn run_daemon() -> anyhow::Result<()> {
    // First, before a handoff is adopted: the re-exec keeps every inherited
    // descriptor open, and adopting one marks it close-on-exec again. And
    // before SIGTERM is caught: the re-exec puts a caught SIGTERM back to its
    // default and keeps the mask, so caught first, a SIGTERM could kill the
    // process between the two images with every pane a handoff carried.
    // Uncaught, a handoff's SIGTERM is still blocked, and waits.
    #[cfg(target_os = "macos")]
    crate::daemon::responsibility::disclaim_inherited();
    // Then, before SIGTERM is caught: catching it takes descriptors of its
    // own. A launcher can leave a soft limit with one to spare and room under
    // the hard one; caught first, the catch fails, and SIGTERM stays at its
    // default for good, though the limit is raised right after and the
    // daemon serves.
    #[cfg(unix)]
    raise_open_file_limit();
    // Then: every thread and child the daemon starts from here on takes its
    // signal mask from this thread. See `daemon::sigterm`.
    #[cfg(unix)]
    crate::daemon::sigterm::catch();
    let result = run_daemon_inner();
    if let Err(e) = &result {
        log::error!("daemon exited with error: {e:#}");
    }
    result
}

/// A GUI-launched macOS process commonly inherits a 256-descriptor soft
/// limit. Each pane and desktop/phone connection owns several descriptors;
/// around fifty tabs can leave accept() enough room for a socket but not
/// try_clone(), so existing screens work while new input connections get EOF.
/// Do this before opening services, including when adopting a live handoff.
#[cfg(unix)]
fn raise_open_file_limit() {
    const TARGET: libc::rlim_t = 4096;
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        log::warn!(
            "could not read the open-file limit: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    let before = limits.rlim_cur;
    let target = TARGET.min(limits.rlim_max);
    if before < target {
        // Preserve the hard limit and never lower an already larger soft
        // limit. A finite target also avoids macOS rejecting RLIM_INFINITY.
        limits.rlim_cur = target;
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limits) } != 0 {
            log::warn!(
                "could not raise the open-file limit from {before} to {target}: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        log::info!(
            "open-file soft limit raised from {before} to {target}; hard limit={}",
            limits.rlim_max
        );
    }
    if limits.rlim_cur < TARGET {
        log::warn!(
            "open-file limit is only {}; many panes may exhaust it (hard limit={})",
            limits.rlim_cur,
            limits.rlim_max
        );
    }
}

fn run_daemon_inner() -> anyhow::Result<()> {
    if let Err(e) = crate::core::logfile::capture_stderr() {
        log::warn!("could not capture daemon stderr: {e}");
    }
    log::info!(
        "daemon starting; version={}",
        crate::core::build_info::describe()
    );

    #[cfg(unix)]
    if let Some(inheritance) = crate::daemon::handoff::requested() {
        return run_adopting(inheritance);
    }

    // Before either endpoint, and before the machine tree is opened. Whoever
    // holds this is the server; everyone else stands down while it lives.
    //
    // The endpoints cannot decide this between themselves. They are bound in
    // sequence, so a second server can take one of them in the window before
    // the first takes the other, and the two then serve half a machine each —
    // panes on one socket, an empty pane registry answering the machine tree on
    // the other. That is how a workspace switch came to rebuild live sessions:
    // no error anywhere, just every pane reading as dead. See `singleton`.
    //
    // Patiently: the seat reads as taken for a moment while another process
    // probes it or cleans up under it, and standing down then would leave
    // nobody serving. A server that really holds it keeps this one waiting a
    // second before it stands down.
    let _seat = match crate::daemon::singleton::claim_patiently(std::time::Duration::from_secs(1)) {
        crate::daemon::singleton::Claim::Held(seat) => Some(seat),
        crate::daemon::singleton::Claim::Taken => {
            log::info!("another server already serves this config dir; exiting");
            startup_note!("tty7-server: another server already serves this config dir; exiting");
            return Ok(());
        }
        crate::daemon::singleton::Claim::Unavailable(why) => {
            log::warn!("starting without the single-server lock: {why}");
            startup_note!("tty7-server: starting without the single-server lock ({why})");
            None
        }
    };

    let registry = Arc::new(Registry::new());

    #[cfg(any(unix, windows))]
    {
        let mut services = control_services();
        services.panes = Some(registry.clone());
        if let Some(sessions) = services.agent_sessions.clone() {
            registry.set_agent_sessions(sessions);
        }
        match crate::host::server::spawn_control_listener_with(
            crate::host::local::LocalHost::shared(),
            services,
        ) {
            Ok(path) => startup_note!("tty7-server: control socket at {}", path.display()),
            // Someone else already answers there. That is the ordinary local
            // shape: the GUI hosts the control listener and this process was
            // started only to own the panes. Carry on.
            //
            // Ask rather than read the errno. `bind_control_socket` clears an
            // ordinary leftover socket itself, but a path it cannot clear — a
            // directory in the way, a file owned by someone else — comes back
            // `AddrInUse` in the same words a live server does.
            Err(e) if crate::host::server::control_endpoint_answers() => {
                startup_note!(
                    "tty7-server: control listener unavailable ({e}); \
                     another server is answering there, so serving panes only"
                );
            }
            // Nothing is answering, and this process cannot answer either. Do
            // not stay alive: a running daemon holds the single-server lock, so
            // every later `--daemon` stands down at once and every client probe
            // of the control socket fails, forever. That pair is exactly the
            // "started but nothing was answering after 15s" a remote install
            // reports — with the reason, right here, thrown away. Exiting
            // releases the lock and hands the reason to whoever launched us.
            Err(e) => {
                startup_note!("tty7-server: control listener unavailable: {e}");
                return Err(e.into());
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    log::info!("no control listener on this platform; serving panes only");

    run_with(registry, _seat.is_some())
}

/// Come up as the far side of a handoff: the panes are already running, and
/// this image only has to recognise them.
///
/// The seat is adopted rather than claimed — the lock is held by this process,
/// which is the process that held it before the exec. Claiming would ask the
/// kernel for a lock our own descriptor already has, be refused, and take the
/// "another server is already serving" exit, which would leave the machine with
/// no daemon and a set of orphaned shells nobody can reach.
#[cfg(unix)]
fn run_adopting(inheritance: crate::daemon::handoff::Inheritance) -> anyhow::Result<()> {
    let _seat = inheritance
        .seat_fd
        .map(|fd| unsafe { crate::daemon::singleton::adopt(fd) });
    if _seat.is_none() {
        startup_note!("tty7-server: handed over without a seat descriptor; serving unprotected");
    }

    let registry = Arc::new(Registry::new());

    match crate::daemon::handoff::adopt(inheritance.blob_fd) {
        Some(adopted) => {
            registry.claim_ids_past(adopted.next_pane_id);
            let mut kept = 0usize;
            for carried in adopted.panes {
                let id = carried.id;
                let on_dead = reaper(registry.clone(), id);
                match crate::daemon::pane::DaemonPane::adopt(carried, on_dead) {
                    Ok(pane) => {
                        registry.insert(pane);
                        kept += 1;
                    }
                    // The shell is alive and this image cannot speak to its pty.
                    // Saying so is all that can be done: the descriptor closes
                    // when this process eventually exits, and the shell gets the
                    // hangup it would have got from an ordinary restart.
                    Err(e) => log::error!("pane {id} could not be adopted: {e}"),
                }
            }
            startup_note!("tty7-server: adopted {kept} pane(s) from the previous build");
        }
        // The blob is a file this process wrote and unlinked moments ago, so
        // this is a bug rather than an accident. The shells are the cost: their
        // ptys are still open here, held by descriptors nothing can now name,
        // which leaves them running with no reader — #42's stranded sessions,
        // arrived at from the other direction. They are released when this
        // daemon exits, so a restart clears it; there is nothing safe to close
        // in the meantime, because which descriptors they were is exactly what
        // was lost.
        None => startup_note!(
            "tty7-server: the handoff blob was unreadable; the previous build's panes are lost"
        ),
    }

    {
        let mut services = control_services();
        services.panes = Some(registry.clone());
        if let Some(sessions) = services.agent_sessions.clone() {
            registry.set_agent_sessions(sessions);
        }
        match crate::host::server::spawn_control_listener_with(
            crate::host::local::LocalHost::shared(),
            services,
        ) {
            Ok(path) => startup_note!("tty7-server: control socket at {}", path.display()),
            Err(e) => startup_note!("tty7-server: control listener unavailable: {e}"),
        }
    }

    run_with(registry, _seat.is_some())
}

/// Become `exe` in place, keeping every pane that can survive the crossing.
///
/// Returns the reason it did not happen; on success there is no return, because
/// by then this program has been replaced by the one it was asked to become.
#[cfg(unix)]
fn hand_over(registry: &Registry, exe: &std::path::Path) -> anyhow::Error {
    // Before anything is given up: the native-SSH panes below are hung up on
    // the promise that this process is about to stop existing, and an exec
    // that was never going to work must not collect on it. `execve` can still
    // fail after this — a wrong architecture, a permission the metadata does
    // not show — but the everyday failures, a path that is not there or not a
    // program, are caught while everything is still intact.
    match std::fs::metadata(exe) {
        Err(e) => return anyhow::anyhow!("cannot become {}: {e}", exe.display()),
        Ok(meta) => {
            use std::os::unix::fs::PermissionsExt as _;
            if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
                return anyhow::anyhow!("cannot become {}: not an executable file", exe.display());
            }
        }
    }

    // A pane somebody is closing right now is in neither image's hands: this
    // one stops at the exec, and the new one is not told of it. So its close
    // is waited for, and the panes to carry are those open when the wait is
    // over, one opened during it included. All that while this is not a
    // handoff yet, since the wait can take seconds: a SIGTERM that comes
    // meanwhile is acted on at once.
    let panes = registry.settled();

    // Before anything is closed: a stop running beside this would leave the
    // new image adopting panes it had already hung up. Held until this
    // returns, which is only when the exec did not happen. From here a
    // SIGTERM's stop waits for the handoff to be over, so nothing below may
    // block for long: a stop that escalates kills a daemon that does not
    // answer its SIGTERM.
    let _handoff = match crate::daemon::ending::begin_handoff() {
        Ok(handoff) => handoff,
        Err(why) => return anyhow::anyhow!("cannot hand off now: {why}"),
    };
    // A SIGTERM already caught wins (`handoff::take_over` looks again at the
    // last moment); finding it here spares the panes closed below. One that
    // comes after this does not: the handoff gives way to it at the last
    // look, and the stop writes down the panes that are left. The ones closed
    // below are gone, as they would have been had the handoff gone through.
    match crate::daemon::sigterm::waiting() {
        Ok(false) => {}
        Ok(true) => {
            return anyhow::anyhow!(
                "cannot hand off now: a SIGTERM came first, and the daemon stops"
            );
        }
        Err(e) => {
            return anyhow::anyhow!(
                "cannot hand off now: could not tell whether a SIGTERM came first: {e}"
            );
        }
    }

    // The new image cannot reap a child it did not start; it starts its own.
    // Before the panes' readers are stopped, since it can take seconds, and no
    // pane shows any output from then on. Started again when this returns.
    let _gateway = crate::daemon::mobile::stop_for_handoff();

    // Held until this returns: see `Standstill`.
    let Crossing {
        staged,
        still: _still,
    } = match ready_crossing(registry, panes) {
        Ok(crossing) => crossing,
        Err(why) => return anyhow::anyhow!("cannot hand off: {why}"),
    };

    // The tree is what the window rebuilds itself from when it reconnects, and
    // the reconnect happens milliseconds from now.
    if let Some(store) = crate::core::machine::observed_store() {
        store.flush();
    }

    // Once more, as late as it can be: a thread that a dead mount has caught
    // since `ready_crossing` looked would hang the exec like any other. It
    // costs the panes closed there, which is less than all of them.
    if let Err(why) = held::none_after(FS_ANSWER_LIMIT) {
        return anyhow::anyhow!("cannot hand off: {}", over_threads(why));
    }

    // Pending decisions are memory-only and cannot cross exec; wake their
    // hook waiters with "no decision" so they fail open instead of hanging.
    if let Some(sessions) = registry.agent_sessions() {
        sessions.cancel_all_pending_decisions();
    }

    crate::daemon::handoff::take_over(
        exe,
        staged,
        registry.alloc_id(),
        crate::daemon::singleton::held_fd(),
    )
}

/// What a handoff carries across: the panes' state, written down, and what
/// must not change from then until the exec.
#[cfg(unix)]
struct Crossing {
    staged: crate::daemon::handoff::Staged,
    still: Standstill,
}

/// What stands still from the moment the panes are written down until the
/// exec, or until this is dropped because there was none. Then all of it goes
/// on as if nothing had happened.
#[cfg(unix)]
struct Standstill {
    /// The panes' readers, by pane. What a reader took off a terminal after
    /// the pane was written down would be in neither image.
    readers: Vec<(u64, crate::daemon::pane::ReaderHold)>,
    /// The exec would never be over with one of these out: see [`fs_calls`].
    #[allow(dead_code)] // Held, not read.
    calls: Option<fs_calls::Stopped<'static>>,
    /// The panes themselves. The blob names a pane's terminal and its shell by
    /// number; a pane closed in between would otherwise give both up, and the
    /// numbers could be handed to another terminal or process before the new
    /// image takes them for the pane's.
    panes: Vec<Arc<DaemonPane>>,
}

#[cfg(unix)]
impl Drop for Standstill {
    fn drop(&mut self) {
        // The panes' output goes on before anything else.
        self.readers.clear();
        self.calls = None;
        // A pane closed meanwhile is let go of by who holds it last. That waits
        // for its reader, and for the filesystem its history goes back to, which
        // may not answer: nothing for whoever is to hear that there is no
        // handoff.
        let panes = std::mem::take(&mut self.panes);
        let _ = std::thread::Builder::new()
            .name("tty7-daemon-let-go".to_string())
            .spawn(move || drop(panes));
    }
}

/// How long a handoff waits for the panes' readers to be done with the read
/// they are busy with. That takes milliseconds, and nothing it does waits for
/// a client or a program; for the rest of the time a SIGTERM waits too.
#[cfg(unix)]
const READ_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// How long a handoff waits for the panes' filesystem calls to come back, and
/// how long another thread has to be held by a filesystem to refuse it. The
/// second is asked twice, and takes twice as long each time at the most
/// ([`held::none_after`]). A filesystem that is there answers in a moment; for
/// the rest of the time a SIGTERM waits too.
#[cfg(unix)]
const FS_ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);

/// Why a handoff is refused while the filesystem has not answered `about`.
#[cfg(unix)]
fn no_answer_about(mut about: Vec<String>) -> String {
    about.sort_unstable();
    about.dedup();
    // A path can be anybody's, and a client can print this to its terminal.
    let mut names = String::new();
    for c in about.join(", ").chars() {
        if c.is_control() {
            names.extend(c.escape_default());
        } else {
            names.push(c);
        }
    }
    format!(
        "the filesystem does not answer about {names}, and {}; \
         try again once it answers, or once its mount is gone (umount -f)",
        crate::daemon::protocol::HANDOFF_WOULD_HANG
    )
}

/// Why a handoff is refused over the daemon's own threads.
#[cfg(unix)]
fn over_threads(why: held::Unready) -> String {
    match why {
        held::Unready::Held(about) => no_answer_about(about),
        held::Unready::Unseen(why) => format!("could not look at the daemon's threads: {why}"),
    }
}

/// Readies `panes` for a handoff: carries each across, or closes it before
/// the exec ([`DaemonPane::carry`]). Every pane is asked before any is closed,
/// so a broken pane, which a handoff can neither carry nor close unasked,
/// refuses the whole handoff with nothing closed yet; the refusal names every
/// broken pane, and how to close them. Asked and closed pane by pane before, a
/// native-SSH pane listed ahead of a broken one was hung up, and the handoff
/// then panicked on the broken one, leaving the daemon on its old build.
///
/// What crosses is written down before any pane is closed, too, for the same
/// reason: that can fail, on a full disk for one, and a failure after it left
/// the native-SSH panes hung up for a handoff that never happened.
///
/// Every pane's reader is stopped before the first pane is written down, all
/// of them asked before any is waited for. One that does not stop in time does
/// not stop the handoff: what is lost with it is the output it is busy with,
/// some 64 KiB at most, and a daemon that cannot be upgraded because of one
/// pane is worse off.
///
/// Nor does it go ahead with one of the panes' filesystem calls out, or with
/// any thread of the daemon held by a filesystem ([`held`]). The exec would
/// wait for it with nothing served, for good if the filesystem never answers;
/// refused, the daemon and every pane go on.
///
/// `panes` are those that were open a moment ago ([`Registry::settled`]). One
/// opened since is neither carried nor closed, and the exec ends it; one whose
/// close has begun since is carried, and the exec cuts its close short.
#[cfg(unix)]
fn ready_crossing(registry: &Registry, panes: Vec<Arc<DaemonPane>>) -> Result<Crossing, String> {
    // Whichever way this returns, what it has stopped goes on: see `Standstill`.
    let mut still = Standstill {
        readers: Vec::new(),
        calls: None,
        panes,
    };
    for pane in &still.panes {
        if let Some(reader) = pane.hold_reader() {
            still.readers.push((pane.id, reader));
        }
    }
    let deadline = Instant::now() + READ_LIMIT;
    let busy: Vec<String> = still
        .readers
        .iter()
        .filter(|(_, reader)| !reader.at_rest_by(deadline))
        .map(|(id, _)| format!("%{id}"))
        .collect();
    if !busy.is_empty() {
        log::warn!(
            "still reading after {READ_LIMIT:?}: {}; a handoff loses the output being read",
            busy.join(" ")
        );
    }
    let stopped = fs_calls::CALLS.stop(FS_ANSWER_LIMIT).map_err(|stuck| {
        let stuck = stuck.iter().map(|p| p.display().to_string());
        no_answer_about(stuck.collect())
    })?;
    still.calls = Some(stopped);
    let mut crossing = Vec::new();
    let mut closing = Vec::new();
    let mut broken = Vec::new();
    for pane in &still.panes {
        match pane.carry() {
            Ok(Some(state)) => crossing.push(state),
            Ok(None) => closing.push(pane.id),
            Err(why) => broken.push((pane.id, why)),
        }
    }
    if !broken.is_empty() {
        broken.sort_unstable_by_key(|(id, _)| *id);
        let them = if broken.len() == 1 { "it" } else { "them" };
        let whys: Vec<&str> = broken.iter().map(|(_, why)| why.as_str()).collect();
        let ids: Vec<String> = broken.iter().map(|(id, _)| format!("%{id}")).collect();
        return Err(format!(
            "{}, so a handoff cannot carry {them}; close {them} (tty7 pane close {}), \
             then try again",
            whys.join("; "),
            ids.join(" ")
        ));
    }
    let staged = crate::daemon::handoff::stage(&crossing)
        .map_err(|e| format!("could not stage the handoff: {e}"))?;
    // Everybody else's calls, after what takes long and before anything is
    // given up.
    held::none_after(FS_ANSWER_LIMIT).map_err(over_threads)?;
    // A native-SSH pane is let go of here, so that its far end sees the close
    // before the exec. One with a reader stopped would wait for it to go on: it
    // is hung up here, and let go of with the others.
    let has_reader = |id| still.readers.iter().any(|(reader, _)| *reader == id);
    still
        .panes
        .retain(|pane| !closing.contains(&pane.id) || has_reader(pane.id));
    for id in closing {
        // A native-SSH pane's session is cipher state in this process's
        // memory; the socket would cross and nothing able to speak on it
        // would. Hanging it up here means the far end sees a close rather
        // than a connection that has stopped answering.
        log::info!("pane {id} cannot cross a handoff; closing it");
        if let Some(pane) = registry.remove(id) {
            pane.leave_behind();
        }
        crate::daemon::scrollback::forget(id);
    }
    Ok(Crossing { staged, still })
}

#[cfg(not(unix))]
fn hand_over(_registry: &Registry, _exe: &std::path::Path) -> anyhow::Error {
    anyhow::anyhow!(
        "this platform has no way to replace a running program while keeping its \
         open consoles, so the daemon has to be stopped and started"
    )
}

/// What a pane does to the registry when its shell dies.
#[cfg(unix)]
fn reaper(registry: Arc<Registry>, id: u64) -> impl FnOnce() + Send + 'static {
    move || {
        std::thread::Builder::new()
            .name("tty7-daemon-pane-reap".to_string())
            .spawn(move || {
                registry.remove(id);
            })
            .ok();
    }
}

pub fn control_services() -> crate::host::server::Services {
    use crate::core::machine::MachineStore;
    crate::core::machine::adopt_legacy_data_dir();
    match MachineStore::shared() {
        Ok(machine) => {
            startup_note!("machine tree at {}", machine.path().display());
            crate::core::machine::publish_observations(&machine);
            let services = crate::host::server::Services::with_machine(machine);
            if let Some(registry) = services.agent_sessions.as_ref() {
                registry.spawn_background_sweeper();
            }
            services
        }
        Err(e) => {
            startup_note!("no machine tree ({e}); serving files and panes only");
            crate::host::server::Services::none()
        }
    }
}

/// Say which pseudoconsole this daemon's panes will run on.
///
/// `portable-pty` loads a sideloaded `conpty.dll` if one sits beside the
/// running executable and silently uses `kernel32`'s otherwise. The difference
/// is invisible until someone asks why a pane swallowed an OSC 11 query (#345),
/// so the choice belongs in the log rather than in a bug report.
#[cfg(windows)]
fn report_conpty_host() {
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("conpty.dll")));
    match bundled {
        Some(path) if path.is_file() => {
            log::info!("panes use the bundled ConPTY at {}", path.display())
        }
        _ => log::warn!(
            "no conpty.dll beside this executable; panes fall back to the in-box conhost, \
             which does not answer terminal color queries"
        ),
    }
}

/// `alone` says this process holds the single-server seat. It decides how the
/// endpoint left by whoever was here before may be dealt with — see
/// [`transport::clear_endpoint_before_bind`].
fn run_with(registry: Arc<Registry>, alone: bool) -> anyhow::Result<()> {
    crate::daemon::control::server_started();

    transport::clear_endpoint_before_bind(alone)?;

    let listener = transport::bind()?;
    log::info!("daemon listening on {}", transport::endpoint_display());

    #[cfg(windows)]
    report_conpty_host();

    crate::daemon::pidfile::write_current();

    // Phone access, when it is switched on: see `daemon::mobile`.
    crate::daemon::mobile::supervise();

    #[cfg(unix)]
    crate::daemon::sigterm::serve({
        let registry = registry.clone();
        move || {
            // Ahead of the kill: `drain_and_kill` hangs up every pty, and a
            // pane whose shell has already been reaped has nothing left to
            // photograph.
            store_scrollback_now(&registry);
            registry.drain_and_kill();
            on_shutdown();
            exit_now();
        }
    });

    if let Some(store) = crate::core::machine::observed_store() {
        registry.seed_ids_past(&store.machine());
        let probe = registry.clone();
        store.set_liveness_probe(Arc::new(move |id| {
            probe.get(id).is_some_and(|pane| pane.info().alive)
        }));
        let panes = registry.clone();
        store.set_registered_hook(Arc::new(move |id| {
            if let Some(pane) = panes.get(id) {
                pane.publish_registered();
            }
        }));
    }

    spawn_orphan_sweep(registry.clone());
    spawn_agent_stale_sweep(registry.clone());
    // No sweeping here, deliberately — of either kind. Startup is the one
    // moment this process knows least: it owns no panes yet, and the windows
    // that know which of a dead daemon's files are still wanted cannot say so
    // until the endpoint below is listening. Answering "is anyone going to ask
    // for this?" here answers it when nobody can — and the answer deletes. A
    // tree that failed to parse makes it worse, because `read_machine`
    // quarantines it and hands back an empty `Machine`, so one bad file would
    // take every pane's screen and every pane's history with it.
    //
    // History was swept here until it was noticed that a restore carries the
    // dead pane's commands to its successor (`history::carry`, at the top of
    // the `Spawn` handler): sweeping before the window can ask deletes the very
    // file the request is about. Same shape as the scrollback bug, one file
    // over.
    //
    // Both sweeps run on the writer's tick instead, with the registry filled in
    // and the tree caught up. That is soon enough: nothing here is serving a
    // request in the meantime, and a daemon killed outright left its files for
    // exactly this pass to collect.
    spawn_snapshot_keeper(registry.clone());

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                transport::tune(&stream);
                let registry = registry.clone();
                std::thread::Builder::new()
                    .name("tty7-daemon-conn".to_string())
                    .spawn(move || {
                        crate::core::threads::promote_to_user_interactive();
                        if let Err(e) = handle_conn(stream, registry) {
                            log::debug!("connection ended: {e}");
                        }
                    })
                    .ok();
            }
            Err(e) => log::warn!("accept failed: {e}"),
        }
    }

    Ok(())
}

fn on_shutdown() {
    if let Some(store) = crate::core::machine::observed_store() {
        store.flush();
    }
    transport::remove_stale_endpoint();
    #[cfg(windows)]
    crate::host::server::remove_control_endpoint();
    // The pidfile stays. Once the endpoint above is unlinked it is the only
    // name anything has for this process, and the process is not gone yet —
    // a stalled exit after this point used to leave a daemon holding the
    // singleton lock with no pidfile, which `spawn::stop` and
    // `ensure_running` could then never find or reap: every later launch
    // stood down against a server serving nobody (#653). A pidfile that
    // outlives a clean exit is already handled — `recorded_daemon_is_dead`
    // reads a dead pid as stale, and `reap_recorded_daemon` deletes the file
    // once the process is confirmed gone.
}

/// Ends the daemon immediately, skipping libc `exit`'s atexit handlers and
/// static destructors. Those run while this process's other threads — the
/// accept loop, the control listeners — are still live, and a finalizer that
/// blocks on anything one of them holds never returns: the daemon then
/// lingers with its endpoint already unlinked but the singleton lock still
/// held (#653). Everything that must reach disk is flushed explicitly in
/// `on_shutdown`, so nothing is owed to the handlers being skipped.
fn exit_now() -> ! {
    log::info!("daemon exiting; code=0");
    log::logger().flush();
    #[cfg(unix)]
    unsafe {
        libc::_exit(0)
    }
    #[cfg(not(unix))]
    std::process::exit(0)
}

/// [`exit_now`] for a stop that failed partway: the daemon has given up
/// serving ([`crate::daemon::ending::claim_stop`]), so it must still end.
fn exit_failed() -> ! {
    log::logger().flush();
    #[cfg(unix)]
    unsafe {
        libc::_exit(1)
    }
    #[cfg(not(unix))]
    std::process::exit(1)
}

fn handle_conn(stream: Stream, registry: Arc<Registry>) -> anyhow::Result<()> {
    let mut read_stream = stream;

    transport::authenticate(&mut read_stream)?;

    let write_stream = read_stream.try_clone()?;

    let (first_kind, first_payload) = crate::daemon::protocol::read_frame(&mut read_stream)?;
    if first_kind == crate::daemon::router::ROUTE_KIND {
        drop(write_stream);
        let header = crate::daemon::router::RouteHeader::decode(&first_payload)?;
        return Ok(crate::daemon::router::RemoteRouter::route(
            read_stream,
            &header,
        )?);
    }

    let first = ClientMsg::from_frame(first_kind, first_payload)?;
    // Routed connections are left as they are: the router drives them
    // without blocking, where a write timeout has no effect.
    transport::limit_write_waits(
        &write_stream,
        matches!(
            first,
            ClientMsg::Spawn {
                may_stall: true,
                ..
            }
        ),
    );
    match first {
        ClientMsg::Spawn {
            cwd,
            size,
            shell,
            owner,
            workspace,
            restore,
            allow_remote_clipboard_write,
            may_stall,
        } => {
            let cwd = cwd.map(|asked| registry.directory_meant(asked));
            let id = registry.alloc_id();
            let predecessor = restore.as_ref().map(|r| r.pane_id);
            let replaced = predecessor.filter(|dead| takes_the_place_of(&registry, *dead));
            if let Some(dead) = replaced {
                // Before the spawn, because the spawn is what hands the shell
                // the name of its history file — and this is what puts the
                // predecessor's commands behind that name.
                crate::daemon::history::carry(dead, id);
            }
            let restore = restore.and_then(restored_screen);
            let screen_restored = restore.is_some();
            log::info!(
                "pane {id} spawn requested; restore_from={predecessor:?} screen_restored={}",
                screen_restored
            );
            let on_dead = {
                let registry = registry.clone();
                move || {
                    std::thread::Builder::new()
                        .name("tty7-daemon-pane-reap".to_string())
                        .spawn(move || {
                            log::info!("pane {id} ended; removing from registry");
                            registry.remove(id);
                        })
                        .ok();
                }
            };
            let pane = match DaemonPane::spawn(
                id,
                cwd,
                size,
                shell,
                owner,
                workspace,
                restore,
                allow_remote_clipboard_write,
                on_dead,
            ) {
                Ok(p) => p,
                Err(e) => {
                    if let Some(dead) = replaced {
                        // Back where the next restore of the same pane will
                        // look for them, beside its screen, which is still
                        // stored.
                        crate::daemon::history::carry(id, dead);
                    }
                    let mut w = write_stream;
                    log::error!("pane {id} spawn failed: {e}");
                    // The daemon's own error is already a sentence; a second
                    // "spawn failed:" in front of it only pads the one the
                    // window ends up showing.
                    let _ = DaemonMsg::Error(format!("{e}")).encode(&mut w);
                    return Err(e);
                }
            };
            log::info!("pane {id} spawned");
            let seat = Seat::take(&pane, allow_remote_clipboard_write, may_stall);
            registry.insert(pane.clone());
            {
                let mut w = &write_stream;
                if let Err(e) = (DaemonMsg::Spawned { pane_id: id }).encode(&mut w) {
                    // The stream then ends at once, and gives up the seat.
                    log::warn!("pane {id}: whoever asked for it is gone: {e}");
                    let _ = w.shutdown(std::net::Shutdown::Both);
                }
            }
            if screen_restored {
                store_restored_screen(&registry, &pane);
            }
            stream_pane(pane, id, seat, read_stream, write_stream, registry)
        }

        ClientMsg::SpawnNativeSsh { cwd, size, spec } => {
            let allow_remote_clipboard_write = spec.remote_clipboard_write;
            // A far-host path that only travels as a `PathBuf`: taken as the
            // text it was sent as, never resolved against this machine. One
            // that is not UTF-8 could only reach the far shell mangled, so it
            // is dropped and the shell starts where it would have anyway.
            let remote_start_dir = cwd.and_then(|p| p.into_os_string().into_string().ok());
            let id = registry.alloc_id();
            let on_dead = {
                let registry = registry.clone();
                move || {
                    std::thread::Builder::new()
                        .name("tty7-daemon-pane-reap".to_string())
                        .spawn(move || {
                            log::info!("pane {id} ended; removing from registry");
                            registry.remove(id);
                        })
                        .ok();
                }
            };
            let pane = match DaemonPane::spawn_native_ssh(id, size, spec, remote_start_dir, on_dead)
            {
                Ok(p) => p,
                Err(e) => {
                    let mut w = write_stream;
                    log::error!("pane {id} native SSH spawn failed: {e}");
                    let _ =
                        DaemonMsg::Error(format!("native ssh spawn failed: {e}")).encode(&mut w);
                    return Err(e);
                }
            };
            log::info!("pane {id} spawned");
            let seat = Seat::take(&pane, allow_remote_clipboard_write, false);
            registry.insert(pane.clone());
            {
                let mut w = &write_stream;
                if let Err(e) = (DaemonMsg::Spawned { pane_id: id }).encode(&mut w) {
                    // The stream then ends at once, and gives up the seat.
                    log::warn!("pane {id}: whoever asked for it is gone: {e}");
                    let _ = w.shutdown(std::net::Shutdown::Both);
                }
            }
            stream_pane(pane, id, seat, read_stream, write_stream, registry)
        }

        ClientMsg::Attach {
            pane_id,
            size: _,
            allow_remote_clipboard_write,
        } => match registry.get(pane_id) {
            Some(pane) if pane.is_broken() => refuse_broken(write_stream, pane_id),
            Some(pane) => {
                let seat = Seat::take(&pane, allow_remote_clipboard_write, false);
                stream_pane(pane, pane_id, seat, read_stream, write_stream, registry)
            }
            None => refuse_gone(write_stream, pane_id),
        },

        // The size is accepted but deliberately not applied: an observer is
        // read-only, and resizing the pty for it would reflow the grid under
        // the controller. The replay tells the observer the pane's real size;
        // the field stays on the wire so a future observer-side viewport does
        // not need another message kind.
        ClientMsg::Observe { pane_id, size: _ } => match registry.get(pane_id) {
            Some(pane) if pane.is_broken() => refuse_broken(write_stream, pane_id),
            Some(pane) => stream_observer(pane, read_stream, write_stream),
            None => refuse_gone(write_stream, pane_id),
        },

        ClientMsg::List => {
            let mut w = write_stream;
            DaemonMsg::PaneList(registry.list()).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::Version => {
            let mut w = write_stream;
            DaemonMsg::Version(DaemonVersion::current()).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::Shutdown => {
            match crate::daemon::ending::claim_stop() {
                crate::daemon::ending::Claim::Ours => {}
                crate::daemon::ending::Claim::Stopping => return Ok(()),
                // The image the handoff starts answers on the same endpoint,
                // so the client that asked sees a daemon that did not stop,
                // and goes on to its reap: a SIGTERM, which that image takes.
                #[cfg(unix)]
                crate::daemon::ending::Claim::HandingOff => {
                    log::warn!("not shutting down on client request: a handoff is under way");
                    return Ok(());
                }
            }
            log::info!("daemon shutting down on client request");
            crate::daemon::ending::carry_out(|| {
                // This is the path a restart takes, so it is the one that
                // decides whether panes come back showing anything. Ahead of
                // the kill: `drain_and_kill` hangs up every pty, and a pane
                // whose shell has been reaped has nothing left to photograph.
                store_scrollback_now(&registry);
                registry.drain_and_kill();
                // The ConPTY hosts (OpenConsole.exe) are this process's
                // children, not the shells', so the per-pane kill never
                // reaches them — and exiting right away would leave them
                // holding the installed OpenConsole.exe image open while an
                // updater tries to replace it. Reap everything still below us
                // and wait for the images to be released before the endpoint
                // disappears, because the endpoint going away is what tells
                // `spawn::stop` the shutdown is complete.
                #[cfg(windows)]
                crate::daemon::winproc::reap_descendants_of(
                    std::process::id(),
                    std::time::Duration::from_secs(3),
                );
                on_shutdown();
                exit_now();
            });
            exit_failed()
        }

        ClientMsg::Kill { pane_id } => {
            kill_pane(&registry, pane_id);
            Ok(())
        }

        ClientMsg::Handoff { exe } => {
            let mut w = write_stream;
            // Only ever returns having failed: a handoff that works replaces
            // this program mid-call, and there is nobody left to write a reply.
            let failure = hand_over(&registry, &exe);
            log::error!("handoff to {} did not happen: {failure}", exe.display());
            DaemonMsg::Error(failure.to_string()).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::EnsureLoopbackForward(req) => {
            let mut w = write_stream;
            let Some(pane) = registry.get(req.pane_id) else {
                DaemonMsg::Error(format!("no such pane {}", req.pane_id)).encode(&mut w)?;
                return Ok(());
            };
            let Some(remote) = pane.remote_context() else {
                DaemonMsg::Error("pane has no ssh remote context".to_string()).encode(&mut w)?;
                return Ok(());
            };
            let result = if remote.kind == RemoteKind::NativeSsh {
                match pane.ssh_connection() {
                    Some(conn) => crate::daemon::ssh::SshManager::global()
                        .ensure_loopback_forward(
                            req.pane_id,
                            conn,
                            &remote.target,
                            &req.remote_host,
                            req.remote_port,
                        )
                        .map_err(|e| e.to_string()),
                    None => Err("native ssh connection is not ready".to_string()),
                }
            } else {
                Err("pane is not a native ssh session".to_string())
            };
            match result {
                Ok(forward) => DaemonMsg::LoopbackForward(forward).encode(&mut w)?,
                Err(e) => DaemonMsg::Error(format!("forward failed: {e}")).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::ListKnownHosts => {
            let mut w = write_stream;
            let list = crate::daemon::ssh::known_hosts::list();
            DaemonMsg::KnownHostsList(list).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::TestSsh { spec } => {
            let mut w = write_stream;
            let report = crate::daemon::ssh::SshManager::global().test_connection(&spec);
            DaemonMsg::SshTestResult(report).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::DeleteKnownHost(id) => {
            let mut w = write_stream;
            let _ = crate::daemon::ssh::known_hosts::delete(&id);
            let list = crate::daemon::ssh::known_hosts::list();
            DaemonMsg::KnownHostsList(list).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::SftpList { pane_id, path } => {
            let mut w = write_stream;
            match ssh_connection_for(&registry, pane_id) {
                Ok(conn) => {
                    match crate::daemon::ssh::sftp::SftpManager::global().list(&conn, &path) {
                        Ok(entries) => DaemonMsg::SftpEntries(entries).encode(&mut w)?,
                        Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
                    }
                }
                Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::AddForward { pane_id, rule } => {
            let mut w = write_stream;
            match forward_pane_connection(&registry, pane_id) {
                Ok(conn) => {
                    let list =
                        crate::daemon::ssh::SshManager::global().add_forward(pane_id, conn, &rule);
                    DaemonMsg::ForwardList(list).encode(&mut w)?;
                }
                Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::SftpOp { pane_id, op } => {
            let mut w = write_stream;
            match ssh_connection_for(&registry, pane_id) {
                Ok(conn) => {
                    let result = crate::daemon::ssh::sftp::SftpManager::global().op(&conn, &op);
                    DaemonMsg::SftpOpResult(result).encode(&mut w)?;
                }
                Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::SftpTransferStart(spec) => {
            let mut w = write_stream;
            match ssh_connection_for(&registry, spec.pane_id) {
                Ok(conn) => {
                    match crate::daemon::ssh::sftp::SftpManager::global()
                        .start_transfer(&conn, spec)
                    {
                        Ok(job_id) => DaemonMsg::SftpTransferStarted { job_id }.encode(&mut w)?,
                        Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
                    }
                }
                Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::SftpTransferCancel { job_id } => {
            let mut w = write_stream;
            let jobs = crate::daemon::ssh::sftp::SftpManager::global().cancel(job_id);
            DaemonMsg::SftpTransferProgress(jobs).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::SftpTransferList { pane_id } => {
            let mut w = write_stream;
            let jobs = crate::daemon::ssh::sftp::SftpManager::global().list_jobs(pane_id);
            DaemonMsg::SftpTransferProgress(jobs).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::RemoveForward {
            pane_id,
            forward_id,
        } => {
            let mut w = write_stream;
            let list = crate::daemon::ssh::SshManager::global().remove_forward(pane_id, forward_id);
            DaemonMsg::ForwardList(list).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::SetForwardEnabled {
            pane_id,
            forward_id,
            enabled,
        } => {
            let mut w = write_stream;
            // Only switching on needs the connection; switching off has to
            // work on a pane whose connection is already gone.
            let conn = match forward_pane_connection(&registry, pane_id) {
                Ok(conn) => Some(conn),
                Err(e) if enabled => {
                    DaemonMsg::Error(e).encode(&mut w)?;
                    return Ok(());
                }
                Err(_) => None,
            };
            match crate::daemon::ssh::SshManager::global()
                .set_forward_enabled(pane_id, conn, forward_id, enabled)
            {
                Ok(list) => DaemonMsg::ForwardList(list).encode(&mut w)?,
                Err(e) => DaemonMsg::Error(e).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::QueryProcs { pane_id } => {
            let mut w = write_stream;
            let procs = registry.get(pane_id).map(|p| p.procs()).unwrap_or_default();
            DaemonMsg::Procs(procs).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::SendInput { pane_id, bytes } => {
            let mut w = write_stream;
            match registry.get(pane_id) {
                // A broken pane's input is refused by the write itself (as on
                // any running pane, nothing to write is still taken).
                Some(pane) if pane.alive() => match pane.write_input(&bytes) {
                    Ok(()) => DaemonMsg::InputAck { pane_id }.encode(&mut w)?,
                    Err(e) => {
                        DaemonMsg::Error(format!("pane {pane_id}: writing its input failed: {e}"))
                            .encode(&mut w)?
                    }
                },
                Some(_) => {
                    DaemonMsg::Error(format!("pane {pane_id} is not running")).encode(&mut w)?
                }
                None => DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::SendInputToSession {
            pane_id,
            bytes,
            session,
        } => {
            let mut w = write_stream;
            let answer = match registry.get(pane_id) {
                Some(pane) => match pane.write_input_to_session(&bytes, &session) {
                    Ok(()) => DaemonMsg::InputAck { pane_id },
                    Err(e) if e.untouched => {
                        DaemonMsg::InputWithheld(format!("pane {pane_id}: {}", e.error))
                    }
                    Err(e) => DaemonMsg::Error(format!(
                        "pane {pane_id}: writing its input failed: {}",
                        e.error
                    )),
                },
                None => DaemonMsg::InputWithheld(format!("no such pane {pane_id}")),
            };
            answer.encode(&mut w)?;
            Ok(())
        }

        ClientMsg::AgentEvent {
            pane_id,
            pid,
            event,
        } => {
            let mut w = write_stream;
            let sessions = registry.agent_sessions();
            use crate::core::agent_hook_route::{HookParseError, parse_hook_payload_checked};
            use crate::core::agent_session::ParentRef;
            let payload = parse_hook_payload_checked(event.as_bytes());
            // An id too long to be kept: some subagent's, and not the pane's own.
            let nobody = matches!(payload, Err(HookParseError::InvalidIdentity));
            let payload = payload.ok();
            let codex_subagent = payload.as_ref().filter(|payload| {
                payload.agent == Some(crate::core::cli_agent::CLIAgent::Codex)
                    && payload.agent_id.is_some()
            });
            let parsed_decision = payload.clone().filter(|payload| payload.decision_via_hook);
            let wants_decision = parsed_decision.is_some();
            let applied = match codex_report_pane(&registry, pane_id, pid, &event) {
                _ if nobody => Ok(None),
                target if codex_subagent.is_some() => {
                    let row = codex_subagent
                        .zip(sessions.as_ref())
                        .and_then(|(payload, sessions)| sessions.find_subagent(payload));
                    // The pane of its row comes first: that one may run another
                    // session by now.
                    let pane = row
                        .as_ref()
                        .and_then(|row| match row.parent {
                            Some(ParentRef::Pane { pane }) => registry.get(pane),
                            _ => None,
                        })
                        .or_else(|| target.map(|(pane, _)| pane))
                        .or_else(|| registry.get(pane_id));
                    let taken = match pane {
                        Some(pane) => pane
                            .report_shared_subagent_event(pid, &event, sessions.as_ref())
                            .map(|_| ()),
                        None => Err(format!("no such pane {pane_id}")),
                    };
                    // Codex's server goes on when a pane is closed, and so does a
                    // subagent that has a row there. An error would make the hook
                    // write the report to the terminal, where it passes for one of
                    // the pane's own agent.
                    if let Err(error) = taken {
                        match (row, codex_subagent, sessions.as_ref()) {
                            (Some(row), Some(payload), Some(sessions)) => {
                                let host = crate::host::local::LocalHost::shared();
                                sessions.report_to_row(row, payload, &*host);
                            }
                            _ => log::debug!("dropped a report about a Codex subagent: {error}"),
                        }
                    }
                    Ok(None)
                }
                Some((pane, parsed)) => {
                    let result = pane.apply_reported_agent_event(parsed);
                    let pending = if result.is_ok() && wants_decision {
                        parsed_decision.and_then(|payload| {
                            sessions.as_ref().and_then(|registry| {
                                registry
                                    .apply_pane_hook_decision(pane.id, &payload, pid)
                                    .ok()
                                    .flatten()
                            })
                        })
                    } else {
                        None
                    };
                    result.map(|_| pending)
                }
                None => match registry.get(pane_id) {
                    Some(pane) => {
                        pane.report_agent_event_routed_with_decision(pid, &event, sessions.as_ref())
                    }
                    None => Err(format!("no such pane {pane_id}")),
                },
            };
            match applied {
                Ok(Some(wait)) if wants_decision => {
                    let decision = sessions
                        .as_ref()
                        .and_then(|registry| registry.await_decision(wait));
                    DaemonMsg::AgentDecision { decision }.encode(&mut w)?;
                }
                Ok(_) => DaemonMsg::InputAck { pane_id }.encode(&mut w)?,
                Err(message) => DaemonMsg::Error(message).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::ListForwards { pane_id } => {
            let mut w = write_stream;
            let list = crate::daemon::ssh::SshManager::global().list_forwards(pane_id);
            DaemonMsg::ForwardList(list).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::OnWorkspace(req) => {
            let mut w = write_stream;
            crate::daemon::ssh::workspace::handle(&req).encode(&mut w)?;
            Ok(())
        }

        other => {
            log::debug!("unexpected opening message: {other:?}");
            Ok(())
        }
    }
}

/// The answer to a client that asked to see, or watch, a broken pane
/// ([`DaemonPane::is_broken`]): its screen is what the panic was in the
/// middle of, and replaying it would panic again.
///
/// A window takes this as it takes "no such pane". One rebuilding the pane
/// (at startup, or when it opens the workspace or the tab again) opens a new
/// pane in this one's place, showing the screen last stored for this one if
/// the window is on this machine, and resumes its agent's session there; a
/// window restoring its layout dials a native SSH pane's host again instead.
/// One that had the pane open and lost the connection stops asking for it.
/// This one is not ended, and stays listed as running until it is closed. Its
/// output is no longer read, though (its reader stops at the poisoned lock
/// too), so a program in it that writes to the terminal stalls once the pty's
/// buffer is full: an agent resumed in the new pane can be running beside its
/// stalled original until this one is closed.
fn refuse_broken(write_stream: Stream, pane_id: u64) -> anyhow::Result<()> {
    log::warn!("pane {pane_id} is broken; refusing to show it");
    let mut w = write_stream;
    DaemonMsg::Error(format!(
        "pane {pane_id} is broken: a panic in one of its threads poisoned its state, \
         so it cannot be shown; closing it still works"
    ))
    .encode(&mut w)?;
    Ok(())
}

fn refuse_gone(write_stream: Stream, pane_id: u64) -> anyhow::Result<()> {
    let mut w = write_stream;
    DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut w)?;
    Ok(())
}

fn forward_pane_connection(
    registry: &Registry,
    pane_id: u64,
) -> Result<Arc<SshConnection>, String> {
    let pane = registry
        .get(pane_id)
        .ok_or_else(|| format!("no such pane {pane_id}"))?;
    pane.ssh_connection()
        .ok_or_else(|| "pane is not a ready native-ssh session".to_string())
}

/// The controller's place on a pane, and what the pane has for it.
///
/// Whoever spawned the pane takes it before the pane is in the registry, where
/// others find it: somebody can close it as soon as they do, and the one who
/// spawned it is told that it exited, not that there is no such pane.
struct Seat {
    epoch: u64,
    gate: Arc<crate::daemon::pane::OutputGate>,
    rx: Receiver<DaemonMsg>,
}

impl Seat {
    /// `None` on a pane that was stopped.
    fn take(
        pane: &DaemonPane,
        allow_remote_clipboard_write: bool,
        may_stall: bool,
    ) -> Option<Self> {
        let (tx, rx) = mpsc::channel::<DaemonMsg>();
        let (epoch, gate) =
            pane.attach_with_permissions(tx, allow_remote_clipboard_write, may_stall)?;
        Some(Self { epoch, gate, rx })
    }
}

fn stream_pane(
    pane: Arc<DaemonPane>,
    id: u64,
    seat: Option<Seat>,
    read_stream: Stream,
    write_stream: Stream,
    registry: Arc<Registry>,
) -> anyhow::Result<()> {
    let Some(seat) = seat else {
        return refuse_gone(write_stream, id);
    };
    run_stream(pane, id, seat, read_stream, write_stream, registry)
}

fn stream_observer(
    pane: Arc<DaemonPane>,
    mut read_stream: Stream,
    write_stream: Stream,
) -> anyhow::Result<()> {
    // The pane holds the channel's only sender, and refusals go through it,
    // so an observer the pane drops at its budget loses its stream: the writer
    // runs dry and shuts the read below down, rather than the client sitting
    // on a connection nothing will ever be sent down again.
    let (tx, rx) = mpsc::channel::<DaemonMsg>();
    let gate = Arc::new(crate::daemon::pane::OutputGate::new());
    let Some(observer_id) = pane.observe(tx, gate.clone()) else {
        return refuse_gone(write_stream, pane.id);
    };
    let writer = spawn_writer(pane.id, rx, write_stream, gate);

    observe_loop(
        &mut read_stream,
        || pane.is_broken(),
        |msg| pane.tell_observer(observer_id, msg),
        |request| pane.observer_lease(observer_id, request),
    );

    // On a broken pane too: letting go of the observer's sender is what ends
    // its writer, and the writer's end is what closes the connection.
    pane.unobserve(observer_id);
    let _ = writer.join();
    Ok(())
}

/// Serves an observer's connection until it hangs up, detaches, or is let
/// go of, or until its pane breaks (`broken`): what it sends after that is
/// not done, and the connection ends, which the client reads as the pane
/// gone.
fn observe_loop<R: std::io::Read>(
    read_stream: &mut R,
    broken: impl Fn() -> bool,
    mut refuse: impl FnMut(DaemonMsg) -> bool,
    mut lease: impl FnMut(LeaseRequest),
) {
    loop {
        let msg = ClientMsg::read(read_stream);
        if msg.is_ok() && broken() {
            log::warn!("an observed pane is broken; ending the observer's connection");
            break;
        }
        match msg {
            Ok(ClientMsg::Lease(request)) => lease(request),
            Ok(ClientMsg::Input(_)) | Ok(ClientMsg::Resize(_)) => {
                if !refuse(DaemonMsg::Error(
                    "this connection is a read-only observer; attach to write".to_string(),
                )) {
                    break;
                }
            }
            Ok(ClientMsg::Detach) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

fn run_stream(
    pane: Arc<DaemonPane>,
    id: u64,
    seat: Seat,
    mut read_stream: Stream,
    write_stream: Stream,
    registry: Arc<Registry>,
) -> anyhow::Result<()> {
    use std::io::Read as _;

    let Seat { epoch, gate, rx } = seat;
    // Blocking reads: when this controller is displaced its writer's channel
    // closes, and the writer shuts our read side down on its way out (see
    // spawn_writer), so the read below returns instead of hanging.
    let writer = spawn_writer(id, rx, write_stream, gate);

    let mut killed = false;
    // Set while the pane refuses this controller's input, so the log says so
    // once per run of refusals rather than once per keystroke.
    let mut refused = false;
    let mut pending: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 65536];
    'conn: loop {
        loop {
            let (kind, payload) = match crate::daemon::protocol::take_frame(&mut pending) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(_) => break 'conn,
            };
            let Ok(msg) = ClientMsg::from_frame(kind, payload) else {
                break 'conn;
            };
            // A broken pane takes nothing more from its controller: its input
            // is refused, and a resize or a lease would panic on its state.
            // The connection ends, which the client reads as the pane gone.
            // A kill, a detach, or the answer to an SSH prompt (which goes to
            // the pane's broker, not its state) is still done.
            if pane.is_broken()
                && !matches!(
                    msg,
                    ClientMsg::Kill { .. } | ClientMsg::Detach | ClientMsg::AuthResponse { .. }
                )
            {
                log::warn!(
                    "pane {} is broken; ending its controller's connection",
                    pane.id
                );
                break 'conn;
            }
            match msg {
                ClientMsg::Input(bytes) => {
                    if !pane.controls(epoch) {
                        break 'conn;
                    }
                    // Queued, not written here: a program that is not
                    // reading would otherwise hold this loop, and with it the
                    // resizes and the kill that come after the input.
                    match pane.queue_input(&bytes) {
                        Ok(()) => refused = false,
                        // A pane that has ended shows up through the reader;
                        // input refused because too much is waiting is lost,
                        // and only this says so.
                        Err(e) if !refused => {
                            refused = true;
                            log::warn!("pane {}: its input was refused: {e}", pane.id);
                        }
                        Err(e) => log::debug!("pane {}: its input was refused: {e}", pane.id),
                    }
                }
                ClientMsg::Resize(size) => {
                    if !pane.controls(epoch) {
                        break 'conn;
                    }
                    pane.resize(size);
                }
                ClientMsg::Lease(request) => {
                    if !pane.controls(epoch) {
                        break 'conn;
                    }
                    pane.controller_lease(request);
                }
                ClientMsg::AuthResponse {
                    request_id,
                    response,
                } => pane.deliver_auth_response(request_id, response),
                ClientMsg::Detach => break 'conn,
                ClientMsg::Kill { pane_id } => {
                    if pane_id == id {
                        killed = true;
                        break 'conn;
                    }
                    kill_pane(&registry, pane_id);
                }
                _ => {}
            }
        }
        match read_stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    // Asked after the loop, before detach clears the seat: whoever no longer
    // holds the epoch was preempted rather than having hung up on their own.
    // Both are answered on a broken pane too, and the detach is what lets go
    // of this connection's sender, so the writer ends and the join returns.
    let displaced = !pane.controls(epoch);
    let reclaimable = pane.detach(epoch);
    if displaced {
        let _ = read_stream.shutdown(std::net::Shutdown::Both);
    }
    let _ = writer.join();

    if killed {
        // Whoever else has stopped the pane meanwhile has seen to its stored
        // screen. A tab put to sleep keeps that to wake with, and `tty7 run`,
        // told that the pane exited, still ends with a kill.
        if !pane.was_stopped() {
            kill_pane(&registry, id);
        }
    } else if reclaimable {
        registry.remove(id);
    }
    Ok(())
}

const OUTPUT_COALESCE_CAP: usize = 256 * 1024;

pub(crate) fn spawn_writer(
    pane_id: u64,
    rx: Receiver<DaemonMsg>,
    mut write_stream: Stream,
    gate: Arc<crate::daemon::pane::OutputGate>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("tty7-daemon-writer".to_string())
        .spawn(move || {
            crate::core::threads::promote_to_user_interactive();
            let mut carried: Option<DaemonMsg> = None;
            loop {
                let msg = match carried.take() {
                    Some(m) => m,
                    None => match rx.recv() {
                        Ok(m) => m,
                        Err(_) => break,
                    },
                };
                let msg = if let DaemonMsg::Output(mut buf) = msg {
                    while buf.len() < OUTPUT_COALESCE_CAP {
                        match rx.try_recv() {
                            Ok(DaemonMsg::Output(more)) => buf.extend_from_slice(&more),
                            Ok(other) => {
                                carried = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    DaemonMsg::Output(buf)
                } else {
                    msg
                };
                let drained = crate::daemon::pane::gated_len(&msg);
                let (kind, payload) = match msg.to_frame() {
                    Ok(frame) => frame,
                    Err(e) => {
                        // Nothing of it went out, so the next one can.
                        log::warn!("pane {pane_id}: left out a message to a client: {e}");
                        gate.sub(drained);
                        continue;
                    }
                };
                let written = write_frame(&mut write_stream, kind, &payload);
                gate.sub(drained);
                if let Err(e) = written {
                    // Part of a frame may have gone out, so nothing more can
                    // follow it on this stream.
                    if transport::write_timed_out(&e) {
                        log::warn!(
                            "pane {pane_id}: a client took nothing written to it for {}s; \
                             letting it go",
                            transport::CLIENT_WRITE_TIMEOUT.as_secs()
                        );
                    } else {
                        log::debug!("pane {pane_id}: a write to a client failed: {e}");
                    }
                    break;
                }
                let _ = write_stream.flush();
            }
            // This half and the connection's read half are try_clone'd views of
            // one socket, so shutting the read side down here unblocks whoever
            // is parked in read() on the other handle. The writer's channel
            // closing IS the handover signal — a new controller replaces the
            // subscriber, the old Sender drops, rx.recv() fails, and we land
            // here — so the displaced reader wakes at once and nobody has to
            // poll for it.
            let _ = write_stream.shutdown(std::net::Shutdown::Read);
        })
        .expect("spawn daemon writer thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_id_is_monotonic_from_one() {
        let reg = Registry::new();
        assert_eq!(reg.alloc_id(), 1);
        assert_eq!(reg.alloc_id(), 2);
        assert_eq!(reg.alloc_id(), 3);
    }

    #[test]
    fn pane_ids_never_alias_what_the_persisted_tree_references() {
        use crate::core::machine::{MachineStore, PaneSeed};
        let dir = tempfile::TempDir::new().unwrap();
        let store = MachineStore::open(dir.path().join("machine.json"));
        let ws = store.workspace_create(None, None, None).unwrap();
        store
            .tab_create(ws.id, None, PaneSeed::bare(7), None, None)
            .unwrap();

        let reg = Registry::new();
        reg.seed_ids_past(&store.machine());
        assert_eq!(reg.alloc_id(), 8, "past the highest id the tree names");

        reg.seed_ids_past(&store.machine());
        assert_eq!(reg.alloc_id(), 9);
    }

    #[test]
    fn a_tree_naming_the_maximum_pane_id_does_not_panic_the_seed() {
        use crate::core::machine::{Machine, PaneRecord};
        let reg = Registry::new();
        reg.seed_ids_past(&Machine {
            workspaces: Vec::new(),
            panes: vec![PaneRecord::new(u64::MAX)],
        });
        assert_eq!(reg.alloc_id(), u64::MAX);
    }

    #[test]
    fn empty_registry_get_remove_list_are_empty() {
        let reg = Registry::new();
        assert!(reg.get(1).is_none());
        assert!(reg.remove(1).is_none());
        assert!(reg.list().is_empty());
    }

    /// A panic with the map's lock held poisons the lock and nothing else:
    /// the map is still whole, and every call after it is answered. Before,
    /// each of them panicked in turn, and with them every connection the
    /// daemon took from then on.
    #[test]
    fn the_registry_reads_its_map_through_a_poisoned_lock() {
        use crate::host::server::PaneDirectory as _;
        let reg = Registry::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = reg.panes.lock().unwrap();
            panic!("a panic with the registry's lock held");
        }));
        assert!(reg.panes.is_poisoned());

        assert_eq!(reg.len(), 0);
        assert_eq!(reg.pane_count(), 0);
        assert!(reg.get(1).is_none());
        assert!(reg.remove(1).is_none());
        assert!(reg.all().is_empty());
        assert!(reg.working().is_empty());
        assert!(reg.list().is_empty());
        assert!(reg.agent_states().is_empty());
        reg.drain_and_kill();
    }

    /// A `cat` pane for the tests of panes that break, in the shared
    /// directory the scrollback tests pin.
    #[cfg(unix)]
    fn cat_pane(id: u64) -> Arc<DaemonPane> {
        script_pane(id, "exec cat")
    }

    /// [`cat_pane`], running `script` instead.
    #[cfg(unix)]
    fn script_pane(id: u64, script: &str) -> Arc<DaemonPane> {
        script_pane_in(id, script, std::path::PathBuf::from("/"))
    }

    /// Has this process keep its files, stored screens among them, in the
    /// directory the scrollback tests pin, rather than in the user's own.
    #[cfg(unix)]
    fn pin_test_dir() {
        let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::core::config::set_config_dir(dir);
    }

    #[cfg(unix)]
    fn script_pane_in(id: u64, script: &str, cwd: std::path::PathBuf) -> Arc<DaemonPane> {
        pin_test_dir();
        DaemonPane::spawn(
            id,
            Some(cwd),
            crate::daemon::protocol::WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 17,
            },
            Some(crate::daemon::protocol::ShellSpec {
                program: "sh".into(),
                args: vec!["-c".into(), script.into()],
                args_are_tty7_defaults: false,
            }),
            None,
            None,
            None,
            false,
            || {},
        )
        .expect("spawn pane")
    }

    /// Whether `pid` is running, or a zombie nobody has reaped yet.
    #[cfg(unix)]
    fn process_running(pid: u32) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    /// Waits up to five seconds for `pid` to be gone, or a zombie nobody has
    /// reaped yet: either way not running.
    #[cfg(unix)]
    fn await_not_running(pid: u32) {
        // An empty answer reads as gone: `ps` must give one for a process
        // that is running, or the wait below proves nothing.
        assert!(
            process_running(std::process::id()),
            "ps -o stat= -p does not see this process"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} outlived the close"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// `request` over the wire, one connection for it as a client makes
    /// them. The connection's thread must come back without a panic.
    #[cfg(unix)]
    fn ask(reg: &Arc<Registry>, request: ClientMsg) -> Option<DaemonMsg> {
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let served = {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let _ = handle_conn(server, reg);
            })
        };
        request.encode(&mut client).unwrap();
        let reply = DaemonMsg::read(&mut client).ok();
        drop(client);
        served
            .join()
            .expect("the connection's thread came back without a panic");
        reply
    }

    /// A stop waits out the moment a shell gets to act on its hangup once,
    /// not once a pane. These shells ignore the hangup, so each takes all of
    /// it: 200 ms, so four seconds one after another, and as long before the
    /// server that is to come after this one can start.
    #[cfg(unix)]
    #[test]
    fn a_stop_gives_every_shell_its_moment_at_once() {
        let reg = Registry::new();
        let panes: Vec<_> = (0..20)
            .map(|n| script_pane(90_801 + n, "trap '' HUP; echo deaf; exec cat"))
            .collect();
        for pane in &panes {
            await_output(pane);
        }
        let pids: Vec<u32> = panes
            .iter()
            .filter_map(|pane| pane.shell_pid_for_test())
            .collect();
        assert_eq!(pids.len(), panes.len());
        for pane in panes {
            reg.insert(pane);
        }

        let started = std::time::Instant::now();
        reg.drain_and_kill();
        let took = started.elapsed();

        assert!(reg.all().is_empty());
        assert!(pids.iter().all(|pid| !process_running(*pid)));
        assert!(
            took < std::time::Duration::from_secs(2),
            "closing the panes took {took:?}"
        );
    }

    /// A pane closed just before the stop has left the registry, and its shell
    /// may still be in the moment it has to act on its hangup. The stop ends
    /// the process, so it has to see that close through as well: nobody else
    /// would kill a shell that ignores the hangup.
    #[cfg(unix)]
    #[test]
    fn a_stop_waits_for_a_pane_that_is_being_closed() {
        let reg = Arc::new(Registry::new());
        let id = 90_871;
        let pane = script_pane(id, "trap '' HUP; echo deaf; exec cat");
        await_output(&pane);
        let pid = pane.shell_pid_for_test().expect("a shell pid");
        reg.insert(pane);
        let closing = std::thread::spawn({
            let reg = reg.clone();
            move || kill_pane(&reg, id)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reg.get(id).is_some() {
            assert!(std::time::Instant::now() < deadline, "the close began");
            std::thread::yield_now();
        }

        reg.drain_and_kill();

        assert!(!process_running(pid), "the stop left the shell running");
        closing.join().expect("the close");
        assert_eq!(*reg.leaving(), 0);
    }

    /// Waits for `pane` to have put something out.
    #[cfg(unix)]
    fn await_output(pane: &DaemonPane) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while pane.scrollback_mark() == 0 {
            assert!(std::time::Instant::now() < deadline, "the shell started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The streams of two clients on a pane: its controller, which is a window
    /// or a `tty7 run`, and one that watches it.
    #[cfg(unix)]
    struct OnPane {
        controller: mpsc::Receiver<DaemonMsg>,
        observer: mpsc::Receiver<DaemonMsg>,
    }

    #[cfg(unix)]
    impl OnPane {
        fn new(pane: &DaemonPane, is_run: bool) -> Self {
            let (tx, controller) = mpsc::channel();
            pane.attach_with_permissions(tx, false, is_run);
            let (tx, observer) = mpsc::channel();
            pane.observe(tx, Arc::new(crate::daemon::pane::OutputGate::new()));
            Self {
                controller,
                observer,
            }
        }
    }

    /// What a stream came to, once nothing has come on it for half a second.
    #[cfg(unix)]
    #[derive(Debug, PartialEq, Eq)]
    enum Heard {
        Exited,
        Eof,
        Nothing,
    }

    #[cfg(unix)]
    fn heard(rx: &mpsc::Receiver<DaemonMsg>) -> Heard {
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(DaemonMsg::Exited { .. }) => return Heard::Exited,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Heard::Eof,
                Err(mpsc::RecvTimeoutError::Timeout) => return Heard::Nothing,
            }
        }
    }

    /// Nobody goes on waiting on a pane that is closed, or put to sleep with
    /// its tab. Those that follow the program in it are told it exited. A
    /// window is not, and its stream ends: told of an exit, it would take the
    /// pane out of its layout, and a tab put to sleep still has it there.
    #[cfg(unix)]
    #[test]
    fn a_pane_closed_or_put_to_sleep_leaves_no_client_waiting() {
        let reg = Registry::new();
        let stops: [(&str, fn(&Registry, u64)); 2] =
            [("closed", kill_pane), ("put to sleep", hibernate_pane)];
        for (n, (how, stop)) in stops.into_iter().enumerate() {
            let id = 90_821 + 2 * n as u64;
            // Held here as the threads of its clients' connections hold it.
            let (window, run) = (cat_pane(id), cat_pane(id + 1));
            reg.insert(window.clone());
            reg.insert(run.clone());
            let on_window = OnPane::new(&window, false);
            let on_run = OnPane::new(&run, true);

            stop(&reg, id);
            stop(&reg, id + 1);

            assert_eq!(heard(&on_window.controller), Heard::Eof, "{how}");
            assert_eq!(heard(&on_window.observer), Heard::Exited, "{how}");
            assert_eq!(heard(&on_run.controller), Heard::Exited, "{how}");
            assert_eq!(heard(&on_run.observer), Heard::Exited, "{how}");
            crate::daemon::scrollback::forget(id);
            crate::daemon::scrollback::forget(id + 1);
        }
    }

    /// A pane can be found, and closed, as soon as it is in the registry. The
    /// client that asked for it is on it by then, and hears that it exited: told
    /// instead that there is no such pane, `tty7 run` has no exit code to give.
    #[cfg(unix)]
    #[test]
    fn a_pane_closed_as_soon_as_it_is_found_ends_for_the_one_who_opened_it() {
        pin_test_dir();
        for round in 0..20 {
            let reg = Arc::new(Registry::new());
            let id = 90_840 + round;
            reg.next_id.store(id, std::sync::atomic::Ordering::Relaxed);
            let closing = {
                let reg = reg.clone();
                std::thread::spawn(move || {
                    while reg.get(id).is_none() {
                        std::hint::spin_loop();
                    }
                    kill_pane(&reg, id);
                })
            };
            let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let served = {
                let reg = reg.clone();
                std::thread::spawn(move || {
                    let _ = handle_conn(server, reg);
                })
            };
            let spawn = ClientMsg::Spawn {
                cwd: Some("/".into()),
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                shell: Some(crate::daemon::protocol::ShellSpec {
                    program: "sh".into(),
                    args: vec!["-c".into(), "exec cat".into()],
                    args_are_tty7_defaults: false,
                }),
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
                may_stall: true,
            };
            spawn.encode(&mut client).unwrap();
            loop {
                match DaemonMsg::read(&mut client) {
                    Ok(DaemonMsg::Exited { .. }) => break,
                    Ok(DaemonMsg::Error(e)) => panic!("round {round}: {e}"),
                    Ok(_) => {}
                    Err(e) => panic!("round {round}: the stream ended: {e}"),
                }
            }
            drop(client);
            closing.join().unwrap();
            served.join().unwrap();
        }
    }

    /// A process that outlives the shell and keeps the terminal open keeps
    /// the pane's reader from its end, but not the clients from hearing that
    /// the pane is closed.
    #[cfg(unix)]
    #[test]
    fn a_process_that_outlives_the_shell_does_not_hold_up_the_news_of_a_close() {
        let reg = Registry::new();
        let id = 90_831;
        // Job control puts it in a group of its own, which the kill misses.
        let pane = script_pane(id, "set -m; (trap '' HUP; echo deaf; exec sleep 8) & wait");
        await_output(&pane);
        reg.insert(pane.clone());
        let on_run = OnPane::new(&pane, true);

        let closing = std::time::Instant::now();
        kill_pane(&reg, id);
        let took = closing.elapsed();
        assert!(
            took < std::time::Duration::from_secs(3),
            "closing took {took:?}"
        );
        assert_eq!(heard(&on_run.controller), Heard::Exited);
        assert_eq!(heard(&on_run.observer), Heard::Exited);
    }

    /// Those told that a closed pane exited have the last of its output first,
    /// also what comes a little after its shell is gone. (On Linux: macOS
    /// takes the terminal from whatever outlives the shell.)
    #[cfg(target_os = "linux")]
    #[test]
    fn the_last_output_of_a_closed_pane_comes_before_its_exit() {
        /// The output on a stream up to the news of the exit.
        fn until_exit(rx: &mpsc::Receiver<DaemonMsg>) -> String {
            let mut seen = Vec::new();
            loop {
                match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(DaemonMsg::Output(bytes)) => seen.extend(bytes),
                    Ok(DaemonMsg::Exited { .. }) => {
                        return String::from_utf8_lossy(&seen).into_owned();
                    }
                    Ok(_) => {}
                    Err(e) => panic!("no exit came: {e}"),
                }
            }
        }
        let has_last_words = |id| {
            let reg = Registry::new();
            // Speaks up 50 ms after the shell is gone, and is over then.
            let pane = script_pane(
                id,
                "set -m; (trap '' HUP; while kill -0 $$; do sleep 0.01; done 2>/dev/null; \
                 sleep 0.05; echo last_words) & echo started; wait",
            );
            await_output(&pane);
            reg.insert(pane.clone());
            let on_run = OnPane::new(&pane, true);
            kill_pane(&reg, id);
            until_exit(&on_run.controller).contains("last_words")
                && until_exit(&on_run.observer).contains("last_words")
        };
        // The wait for it is a fixed one, which a machine too busy to run the
        // script in it can use up; without a wait it loses every time.
        assert!((90_881..90_884).any(has_last_words));
    }

    /// A client can look a pane up just before it is stopped, and come to it
    /// when those who were on it have been seen to. It hears what it would
    /// have a moment later. An exit would have a window take the pane out of
    /// its layout, and of nothing at all it would wait for good.
    #[cfg(unix)]
    #[test]
    fn a_client_that_comes_to_a_stopped_pane_hears_there_is_none() {
        let reg = Arc::new(Registry::new());
        let stops: [(&str, fn(&Registry, u64)); 3] = [
            ("closed", kill_pane),
            ("put to sleep", hibernate_pane),
            ("left behind", |reg, id| {
                reg.remove(id).expect("the pane").leave_behind()
            }),
        ];
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        for (n, (how, stop)) in stops.into_iter().enumerate() {
            let pane_id = 90_861 + n as u64;
            let pane = cat_pane(pane_id);
            reg.insert(pane.clone());
            stop(&reg, pane_id);
            // As the client that looked it up before that still has it.
            reg.insert(pane);
            for come in [
                ClientMsg::Attach {
                    pane_id,
                    size,
                    allow_remote_clipboard_write: false,
                },
                ClientMsg::Observe { pane_id, size },
            ] {
                match ask(&reg, come) {
                    Some(DaemonMsg::Error(m)) if m == format!("no such pane {pane_id}") => {}
                    other => panic!("{how}: expected to hear of no pane, got {other:?}"),
                }
            }
            reg.remove(pane_id);
            crate::daemon::scrollback::forget(pane_id);
        }
    }

    /// A daemon that stops tells nobody that a pane exited: the clients' own
    /// streams end with it, and they ask the next daemon for their panes.
    #[cfg(unix)]
    #[test]
    fn a_stop_tells_no_client_that_its_pane_exited() {
        let reg = Registry::new();
        let (window, run) = (cat_pane(90_841), cat_pane(90_842));
        reg.insert(window.clone());
        reg.insert(run.clone());
        let on_window = OnPane::new(&window, false);
        let on_run = OnPane::new(&run, true);

        reg.drain_and_kill();

        for pane in [&window, &run] {
            await_not_running(pane.shell_pid_for_test().expect("a shell pid"));
        }
        for client in [on_window, on_run] {
            assert_ne!(heard(&client.controller), Heard::Exited);
            assert_ne!(heard(&client.observer), Heard::Exited);
        }
    }

    /// Nor does a handoff that has to leave a pane behind. That pane is
    /// stopped before the exec, which may still not happen, so the streams of
    /// its clients are ended with it.
    #[cfg(unix)]
    #[test]
    fn a_pane_a_handoff_leaves_behind_ends_its_streams_and_reports_no_exit() {
        let reg = Registry::new();
        let id = 90_851;
        let pane = cat_pane(id);
        reg.insert(pane.clone());
        let on_pane = OnPane::new(&pane, false);
        // Without its terminal it cannot cross, as a native-SSH pane cannot.
        let _terminal = pane.uncarriable_for_test();

        ready_crossing(&reg, reg.all()).expect("the handoff goes ahead");

        assert!(reg.get(id).is_none());
        assert_eq!(heard(&on_pane.controller), Heard::Eof);
        assert_eq!(heard(&on_pane.observer), Heard::Eof);
    }

    /// Waits until a wait for the panes being closed has looked `looks` times
    /// whether there are any, or `waiting`, which is to do that, is over.
    #[cfg(unix)]
    fn await_looks<T>(reg: &Registry, looks: u64, waiting: &std::thread::JoinHandle<T>) {
        let there = || reg.looks.load(Ordering::SeqCst) >= looks || waiting.is_finished();
        assert!(holds_within(std::time::Duration::from_secs(20), there));
    }

    /// A close that begins when a handoff has just seen that there is none to
    /// wait for: its pane is out of the map before the handoff has looked
    /// there. The handoff waits for it after all.
    #[cfg(unix)]
    #[test]
    fn a_close_that_begins_as_the_wait_for_closes_ends_is_waited_for() {
        let reg = Arc::new(Registry::new());
        let id = 90_896;
        reg.insert(cat_pane(id));
        let mut map = reg.map();
        let settling = std::thread::spawn({
            let reg = reg.clone();
            move || reg.settled().len()
        });
        await_looks(&reg, 1, &settling);
        // What `Registry::remove` does, which would wait for the map.
        *reg.leaving() += 1;
        let leaving = Leaving {
            pane: map.remove(&id).expect("the pane"),
            _counted: Counted(&reg),
        };
        drop(map);

        await_looks(&reg, 2, &settling);
        assert!(!settling.is_finished(), "nobody waits for the close");
        leaving.close();
        drop(leaving);
        assert_eq!(settling.join().expect("the panes"), 0);
    }

    /// A handoff waits for a pane that is being closed before it is one, so a
    /// SIGTERM that comes meanwhile need not wait for it too; and it looks at
    /// the panes after the wait, so one opened meanwhile is not left out.
    #[cfg(unix)]
    #[test]
    fn a_handoff_waits_for_a_close_before_it_begins_and_looks_at_the_panes_after() {
        let reg = Arc::new(Registry::new());
        let (closing_id, open_id, opened_id) = (90_891, 90_892, 90_893);
        reg.insert(cat_pane(closing_id));
        let closing = reg.remove(closing_id).expect("the pane");
        // Broken, both of them: a handoff that gets as far as looking at the
        // panes is refused, and says which ones it saw.
        let broken = |id| {
            let pane = cat_pane(id);
            pane.break_for_test();
            pane
        };
        reg.insert(broken(open_id));
        let opened = broken(opened_id);
        let handing_over = std::thread::spawn({
            let reg = reg.clone();
            move || hand_over(&reg, std::path::Path::new("/bin/sh")).to_string()
        });
        await_looks(&reg, 1, &handing_over);
        let under_way = crate::daemon::ending::begin_handoff().err();
        let refused_early = handing_over.is_finished();
        reg.insert(opened);
        closing.close();
        drop(closing);

        let why = handing_over.join().expect("the handoff");
        assert_eq!(under_way, None, "the wait is part of the handoff");
        assert!(!refused_early, "the handoff did not wait: {why}");
        assert!(
            why.contains(&format!("tty7 pane close %{open_id} %{opened_id}")),
            "{why}"
        );
        reg.drain_and_kill();
    }

    /// `tty7 run` ends its pane once it hears that the program exited, and it
    /// hears that too when the pane's tab is put to sleep. That does not take
    /// away the screen the tab is to wake with.
    #[cfg(unix)]
    #[test]
    fn a_run_whose_pane_is_put_to_sleep_leaves_the_stored_screen() {
        pin_test_dir();
        let reg = Arc::new(Registry::new());
        // The shared directory's first ids are other tests'.
        reg.claim_ids_past(90_897);
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let served = std::thread::spawn({
            let reg = reg.clone();
            move || {
                let _ = handle_conn(server, reg);
            }
        });
        ClientMsg::Spawn {
            cwd: None,
            size: crate::daemon::protocol::WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 17,
            },
            shell: Some(crate::daemon::protocol::ShellSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "echo on_screen; exec cat".into()],
                args_are_tty7_defaults: false,
            }),
            owner: None,
            workspace: None,
            restore: None,
            allow_remote_clipboard_write: false,
            may_stall: true,
        }
        .encode(&mut client)
        .unwrap();
        let until = |client: &mut std::os::unix::net::UnixStream,
                     found: &dyn Fn(&DaemonMsg) -> bool| {
            loop {
                let msg = DaemonMsg::read(client).expect("the stream goes on");
                if found(&msg) {
                    return msg;
                }
            }
        };
        until(
            &mut client,
            &|msg| matches!(msg, DaemonMsg::Output(bytes) if !bytes.is_empty()),
        );
        let id = reg.all()[0].id;

        hibernate_pane(&reg, id);
        until(&mut client, &|msg| matches!(msg, DaemonMsg::Exited { .. }));
        ClientMsg::Kill { pane_id: id }.encode(&mut client).unwrap();
        served.join().expect("the connection's thread");

        let stored = crate::daemon::scrollback::load(id).is_some();
        crate::daemon::scrollback::forget(id);
        assert!(stored, "the run's kill took the sleeping tab's screen");
    }

    /// A pane slow to answer, here one whose state is held, holds up what
    /// asks it, but not the registry: the map is not locked while a pane is
    /// asked. Before, the list asked every pane with the map locked, and
    /// every connection waited on the slowest pane.
    #[cfg(unix)]
    #[test]
    fn a_pane_slow_to_answer_does_not_hold_up_the_registry() {
        let (busy_id, other_id) = (90_101, 90_102);
        let reg = Arc::new(Registry::new());
        let busy = cat_pane(busy_id);
        reg.insert(busy.clone());
        reg.insert(cat_pane(other_id));
        let held = busy.hold_state_for_test();

        let (listed_tx, listed) = mpsc::channel();
        {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let _ = listed_tx.send(reg.list());
            });
        }
        // Long enough for the list to be waiting on the busy pane.
        std::thread::sleep(std::time::Duration::from_millis(300));

        let (served_tx, served) = mpsc::channel();
        {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let other = reg.get(other_id).map(|p| p.id);
                let _ = served_tx.send((other, reg.len()));
            });
        }
        assert_eq!(
            served.recv_timeout(std::time::Duration::from_secs(5)),
            Ok((Some(other_id), 2)),
            "the registry answers while a pane is being asked"
        );
        assert!(
            listed.try_recv().is_err(),
            "the list is still waiting on the busy pane"
        );

        drop(held);
        let mut ids: Vec<u64> = listed
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the list, once the pane answers")
            .iter()
            .map(|p| p.pane_id)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![busy_id, other_id]);
        reg.drain_and_kill();
    }

    /// A directory whose name is not UTF-8, as an old archive leaves behind.
    /// Linux only: APFS refuses such a name.
    #[cfg(target_os = "linux")]
    fn directory_named(parent: &std::path::Path, name: &[u8]) -> std::path::PathBuf {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = parent.join(std::ffi::OsStr::from_bytes(name));
        std::fs::create_dir(&dir).expect("a directory whose name is not UTF-8");
        assert!(dir.to_str().is_none());
        dir
    }

    #[cfg(target_os = "linux")]
    fn as_text(dir: &std::path::Path) -> std::path::PathBuf {
        dir.to_string_lossy().into_owned().into()
    }

    /// A pane in a directory whose name is not UTF-8 is listed with the
    /// others, and a client on it sees the replay through and what the pane
    /// prints after it, each time it attaches. Before, the list failed for
    /// every pane, and the pane's client lost its connection at the replay.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_in_a_directory_that_is_not_utf8_is_served_like_any_other() {
        let (odd_id, plain_id) = (90_801, 90_802);
        let parent = tempfile::tempdir().unwrap();
        let odd = directory_named(parent.path(), b"d\xff");
        let reg = Arc::new(Registry::new());
        reg.insert(script_pane_in(odd_id, "exec cat", odd.clone()));
        reg.insert(cat_pane(plain_id));

        let mut listed: Vec<_> = match ask(&reg, ClientMsg::List) {
            Some(DaemonMsg::PaneList(panes)) => {
                panes.into_iter().map(|p| (p.pane_id, p.cwd)).collect()
            }
            other => panic!("expected the pane list, got {other:?}"),
        };
        listed.sort_unstable();
        assert_eq!(
            listed,
            [
                (odd_id, Some(as_text(&odd))),
                (plain_id, Some(std::path::PathBuf::from("/")))
            ]
        );

        for typed in ["first", "again"] {
            let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let served = {
                let reg = reg.clone();
                std::thread::spawn(move || {
                    let _ = handle_conn(server, reg);
                })
            };
            ClientMsg::Attach {
                pane_id: odd_id,
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                allow_remote_clipboard_write: false,
            }
            .encode(&mut client)
            .unwrap();
            let mut next = |what: &str| {
                DaemonMsg::read(&mut client)
                    .unwrap_or_else(|e| panic!("{typed}: the connection ended before {what}: {e}"))
            };
            loop {
                if let DaemonMsg::Cwd(cwd) = next("the replay named the directory") {
                    assert_eq!(cwd, as_text(&odd));
                    break;
                }
            }
            reg.get(odd_id)
                .unwrap()
                .queue_input(format!("{typed}\n").as_bytes())
                .unwrap();
            let mut printed = String::new();
            while !printed.contains(typed) {
                if let DaemonMsg::Output(bytes) = next("the pane's output") {
                    printed.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
            drop(client);
            served.join().unwrap();
        }
        reg.drain_and_kill();
    }

    /// A client knows a pane's directory by the text it was sent, which for a
    /// name that is not UTF-8 names nothing on disk. A pane it opens there
    /// starts in the directory itself while a pane is in it, and not in one
    /// that merely reads the same: with a pane in each of two such
    /// directories, it starts where a missing directory would have put it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_opened_by_a_directorys_text_starts_in_the_directory() {
        let parent = tempfile::tempdir().unwrap();
        let odd = directory_named(parent.path(), b"d\xff");
        let twin = directory_named(parent.path(), b"d\xfe");
        assert_eq!(as_text(&odd), as_text(&twin));
        let reg = Arc::new(Registry::new());
        reg.next_id
            .store(90_811, std::sync::atomic::Ordering::Relaxed);
        reg.insert(script_pane_in(90_810, "exec cat", odd.clone()));

        let open = |cwd: std::path::PathBuf| {
            let spawn = ClientMsg::Spawn {
                cwd: Some(cwd),
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                shell: Some(crate::daemon::protocol::ShellSpec {
                    program: "sh".into(),
                    args: vec!["-c".into(), "exec cat".into()],
                    args_are_tty7_defaults: false,
                }),
                owner: Some("workspace".into()),
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
                may_stall: false,
            };
            let Some(DaemonMsg::Spawned { pane_id }) = ask(&reg, spawn) else {
                panic!("the pane did not open");
            };
            let pane = reg.get(pane_id).expect("an owned pane outlives its client");
            let shell = pane.shell_pid_for_test().expect("a shell pid");
            std::fs::read_link(format!("/proc/{shell}/cwd")).expect("the shell's directory")
        };
        let odd = std::fs::canonicalize(&odd).unwrap();
        let twin = std::fs::canonicalize(&twin).unwrap();
        assert_eq!(open(as_text(&odd)), odd);
        assert_eq!(
            open(twin.clone()),
            twin,
            "a client that has the name itself needs no pane there"
        );

        // A pane is in each of them now.
        let landed = open(as_text(&odd));
        assert!(landed != odd && landed != twin, "guessed {landed:?}");
        reg.drain_and_kill();
    }

    /// A pane whose state lock a panic poisoned is kept to itself. Before,
    /// the first loop over every pane that reached it panicked, the list
    /// with the registry's lock held, and every connection after that found
    /// the lock poisoned: one pane's panic took the whole daemon's panes
    /// with it. Now the loops over every pane leave it out and go on with
    /// the others, it is listed as it last was, asking to see it is refused,
    /// its input is refused, its stored screen stays restorable, and closing
    /// it still ends its shell.
    #[cfg(unix)]
    #[test]
    fn a_broken_pane_is_kept_to_itself() {
        let (broken_id, working_id) = (90_201, 90_202);
        crate::daemon::scrollback::forget(broken_id);
        crate::daemon::scrollback::forget(working_id);
        let reg = Arc::new(Registry::new());
        let broken = cat_pane(broken_id);
        let working = cat_pane(working_id);
        let broken_shell = broken.shell_pid_for_test().expect("a shell pid");
        let working_shell = working.shell_pid_for_test().expect("a shell pid");
        reg.insert(broken.clone());
        reg.insert(working.clone());
        broken.start_agent_session_for_test();
        working.start_agent_session_for_test();
        broken.break_for_test();

        // Listed as it last was: running, which its shell still is. A list
        // that failed, or called it dead, would have a window take it for
        // gone, and leave it nowhere to be closed from.
        let mut listed: Vec<_> = match ask(&reg, ClientMsg::List) {
            Some(DaemonMsg::PaneList(panes)) => panes
                .into_iter()
                .map(|p| (p.pane_id, p.alive, p.cwd))
                .collect(),
            other => panic!("expected the pane list, got {other:?}"),
        };
        listed.sort_by_key(|p| p.0);
        assert_eq!(
            listed,
            vec![
                (broken_id, true, Some(std::path::PathBuf::from("/"))),
                (working_id, true, Some(std::path::PathBuf::from("/"))),
            ]
        );
        match ask(&reg, ClientMsg::QueryProcs { pane_id: broken_id }) {
            Some(DaemonMsg::Procs(procs)) => assert!(
                procs.context.is_some_and(|c| c.local_pty),
                "what the pane knows of itself is still told"
            ),
            other => panic!("expected pane {broken_id}'s processes, got {other:?}"),
        }
        match ask(
            &reg,
            ClientMsg::EnsureLoopbackForward(crate::daemon::protocol::LoopbackForwardRequest {
                pane_id: broken_id,
                remote_host: "localhost".into(),
                remote_port: 9,
            }),
        ) {
            Some(DaemonMsg::Error(m)) if m.contains("no ssh remote context") => {}
            other => panic!("expected pane {broken_id}'s remote asked after, got {other:?}"),
        }
        assert_eq!(
            running_pane_ids(&reg),
            std::collections::HashSet::from([broken_id, working_id])
        );
        // Seeing it, though, would replay a screen the panic was in the
        // middle of.
        for ask_to_see in [
            ClientMsg::Attach {
                pane_id: broken_id,
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
                allow_remote_clipboard_write: false,
            },
            ClientMsg::Observe {
                pane_id: broken_id,
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 17,
                },
            },
        ] {
            match ask(&reg, ask_to_see.clone()) {
                Some(DaemonMsg::Error(m)) if m.contains(&format!("pane {broken_id} is broken")) => {
                }
                other => panic!("expected {ask_to_see:?} refused, got {other:?}"),
            }
        }

        let ids = |panes: Vec<Arc<DaemonPane>>| panes.iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(reg.working()), vec![working_id]);
        assert!(
            each_pane(&broken, "read its screen", |p| p.scrollback_mark()).is_none(),
            "a panic in the work on one pane comes back as nothing"
        );
        assert!(each_pane(&working, "read its screen", |p| p.scrollback_mark()).is_some());

        use crate::host::server::PaneDirectory as _;
        assert_eq!(
            reg.agent_states()
                .iter()
                .map(|s| s.pane_id)
                .collect::<Vec<_>>(),
            vec![working_id],
            "the agent states are answered, without the broken pane"
        );
        expire_stale_agents(&reg);
        let mut kept = Kept::default();
        save_changed_screens(&reg, &mut kept);
        assert_eq!(
            kept.marks.keys().copied().collect::<Vec<_>>(),
            vec![working_id]
        );
        assert!(crate::daemon::scrollback::load(working_id).is_some());
        crate::daemon::scrollback::forget(working_id);
        store_scrollback_now(&reg);
        assert!(
            crate::daemon::scrollback::load(working_id).is_some(),
            "the working pane's screen was saved"
        );
        assert!(
            crate::daemon::scrollback::load(broken_id).is_none(),
            "the broken pane's was not read"
        );
        let restorable = restorable_pane_ids(&reg);
        assert!(restorable.contains(&broken_id) && restorable.contains(&working_id));
        // A restore of the broken one takes its place, commands and all; one
        // of the working one only copies its screen.
        assert!(takes_the_place_of(&reg, broken_id));
        assert!(!takes_the_place_of(&reg, working_id));
        assert!(takes_the_place_of(&reg, 90_299), "a pane no longer running");

        assert!(broken.write_input(b"lost\n").is_err());
        working
            .write_input(b"kept\n")
            .expect("the other pane still takes input");
        match ask(
            &reg,
            ClientMsg::SendInput {
                pane_id: broken_id,
                bytes: b"lost\n".to_vec(),
            },
        ) {
            Some(DaemonMsg::Error(m))
                if m.contains(&format!("pane {broken_id}"))
                    && m.contains("writing its input failed") => {}
            other => panic!("expected pane {broken_id}'s input refused, got {other:?}"),
        }
        assert_eq!(
            ask(
                &reg,
                ClientMsg::SendInput {
                    pane_id: working_id,
                    bytes: b"kept\n".to_vec(),
                },
            ),
            Some(DaemonMsg::InputAck {
                pane_id: working_id
            }),
            "the other pane's input is taken"
        );

        hibernate_pane(&reg, broken_id);
        assert!(reg.get(broken_id).is_none());
        await_not_running(broken_shell);
        assert!(working.alive(), "the working pane still runs");
        reg.drain_and_kill();
        assert_eq!(reg.len(), 0);
        await_not_running(working_shell);
        crate::daemon::scrollback::forget(working_id);
    }

    /// A tree that could not be read names none of the panes that were in it.
    /// Their screens and commands are what it is restored with once somebody
    /// has put it back, so nothing is swept on its word.
    #[test]
    fn a_tree_that_was_not_read_has_no_screen_or_history_swept() {
        use crate::core::machine::{MACHINE_FILE, MachineStore, OBSERVE_SLOT};
        let _slot = OBSERVE_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let shared = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&shared).unwrap();
        crate::core::config::set_config_dir(shared);
        let id = 90_901;
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let screen = [crate::daemon::scrollback::Segment {
            size,
            bytes: b"was here".to_vec(),
        }];
        crate::daemon::scrollback::store(id, 1, &screen, None, || true)
            .expect("nobody else is at it")
            .expect("store a screen");
        let history = crate::daemon::history::path_for(id).expect("a place for it");
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(&history, b"was typed\n").unwrap();
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join(MACHINE_FILE), b"{ not json").unwrap();
        let store = MachineStore::open(dir.path().join(MACHINE_FILE));
        crate::core::machine::publish_observations(&store);

        sweep_what_no_pane_wants(&Registry::new());

        crate::core::machine::withdraw_observations();
        let kept = (
            crate::daemon::scrollback::load(id).is_some(),
            history.exists(),
        );
        crate::daemon::scrollback::forget(id);
        let _ = std::fs::remove_file(&history);
        assert_eq!(kept, (true, true), "the screen or the history was swept");
    }

    /// A screen that could not be stored is tried again at the next pass,
    /// not when its pane next prints something: its mark moves only once a
    /// write goes through. Before, the mark moved whether or not the write
    /// did, and an idle pane whose write failed was never written again.
    #[cfg(unix)]
    #[test]
    fn a_screen_that_was_not_stored_is_tried_again() {
        let pane_id = 90_203;
        let reg = Arc::new(Registry::new());
        let pane = cat_pane(pane_id);
        reg.insert(pane.clone());
        let mut kept = Kept::default();
        fn failing(
            tries: &mut u32,
        ) -> impl FnMut(&Arc<DaemonPane>) -> Option<(u64, io::Result<()>)> + '_ {
            move |_| {
                *tries += 1;
                Some((7, Err(io::Error::other("the disk is full"))))
            }
        }

        let mut tries = 0;
        save_changed_screens_with(&reg, &mut kept, failing(&mut tries));
        save_changed_screens_with(&reg, &mut kept, failing(&mut tries));
        assert_eq!(
            tries, 2,
            "tried on both passes, with nothing printed between"
        );
        assert!(kept.marks.is_empty(), "no mark for a screen not stored");
        assert!(kept.failing.contains(&pane_id));

        save_changed_screens(&reg, &mut kept);
        assert_eq!(
            kept.marks.get(&pane_id),
            Some(&pane.scrollback_mark()),
            "stored, at the mark it was taken at"
        );
        assert!(kept.failing.is_empty(), "and no longer failing");
        assert!(crate::daemon::scrollback::load(pane_id).is_some());

        let mut tries = 0;
        save_changed_screens_with(&reg, &mut kept, failing(&mut tries));
        assert_eq!(
            tries, 0,
            "a stored screen that has not moved is not written again"
        );

        save_changed_screens_with(&reg, &mut Kept::default(), |pane| {
            // Closed after the pass took its list.
            kill_pane(&reg, pane.id);
            store_if_open(&reg, pane)
        });
        assert!(
            crate::daemon::scrollback::load(pane_id).is_none(),
            "a pane closed since the list was taken is not written back"
        );
    }

    /// A pane stuck on its own state holds up the storing of its own screen,
    /// and nothing else: another pane's screen is stored and dropped
    /// meanwhile. The screen is taken before the writers' turn, not in it.
    #[cfg(unix)]
    #[test]
    fn a_pane_stuck_on_its_state_holds_up_no_other_screen() {
        let (stuck_id, other_id) = (90_204, 90_205);
        let reg = Arc::new(Registry::new());
        let stuck = cat_pane(stuck_id);
        let other = cat_pane(other_id);
        reg.insert(stuck.clone());
        reg.insert(other.clone());
        let held = stuck.hold_state_for_test();
        let waiting = {
            let stuck = stuck.clone();
            std::thread::spawn(move || store_screen(&stuck, || true).map(|(_, r)| r.is_ok()))
        };
        // Long enough for that store to be waiting on the stuck pane.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let (done_tx, done) = mpsc::channel();
        {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let stored = store_screen(&other, || true).map(|(_, r)| r.is_ok());
                kill_pane(&reg, other.id);
                let _ = done_tx.send(stored);
            });
        }
        assert_eq!(
            done.recv_timeout(std::time::Duration::from_secs(10))
                .expect("the other pane's screen is stored and dropped while one pane is stuck"),
            Some(true)
        );
        assert!(crate::daemon::scrollback::load(other_id).is_none());
        drop(held);
        assert_eq!(
            waiting.join().unwrap(),
            Some(true),
            "and the stuck one's, once it is free"
        );
        reg.drain_and_kill();
        crate::daemon::scrollback::forget(stuck_id);
    }

    /// A client on a pane when it breaks is let go of at its next message:
    /// the connection ends, which it reads as the pane gone, and the
    /// connection's threads end with it. Before, the controller's next
    /// message panicked its connection's thread, and the writer stayed parked
    /// on a channel whose sender sat in the poisoned state, holding the
    /// connection open: the client waited on a pane that would never speak
    /// again, for as long as the pane was kept.
    #[cfg(unix)]
    #[test]
    fn a_client_on_a_pane_that_breaks_is_let_go() {
        use std::io::Read as _;
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let open = |reg: &Arc<Registry>, how: ClientMsg| {
            let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let (served_tx, served) = mpsc::channel();
            {
                let reg = reg.clone();
                std::thread::spawn(move || {
                    let _ = served_tx.send(handle_conn(server, reg).map_err(|e| e.to_string()));
                });
            }
            how.encode(&mut client).unwrap();
            (client, served)
        };
        let lease = ClientMsg::Lease(LeaseRequest::Take {
            size,
            by: "phone".into(),
        });
        let attach = |pane_id| ClientMsg::Attach {
            pane_id,
            size,
            allow_remote_clipboard_write: false,
        };
        let cases: [(u64, ClientMsg, fn(&DaemonPane), ClientMsg); 4] = [
            (
                90_401,
                attach(90_401),
                DaemonPane::break_for_test,
                ClientMsg::Input(b"lost\n".to_vec()),
            ),
            (
                90_402,
                attach(90_402),
                DaemonPane::break_for_test,
                ClientMsg::Resize(size),
            ),
            (
                90_403,
                ClientMsg::Observe {
                    pane_id: 90_403,
                    size,
                },
                DaemonPane::break_for_test,
                lease.clone(),
            ),
            // Broken by another client's attach, halfway: the epoch is no
            // longer this controller's, but its sender is still the one in
            // the state.
            (
                90_404,
                attach(90_404),
                DaemonPane::break_mid_attach_for_test,
                ClientMsg::Input(b"lost\n".to_vec()),
            ),
        ];
        for (id, how, break_it, then) in cases {
            let reg = Arc::new(Registry::new());
            let pane = cat_pane(id);
            let shell = pane.shell_pid_for_test().expect("a shell pid");
            reg.insert(pane.clone());
            let (mut client, served) = open(&reg, how);
            // The replay's first frame: the client is on the pane, and the
            // pane is not broken yet (else this would be the refusal).
            match DaemonMsg::read(&mut client) {
                Ok(DaemonMsg::Error(m)) => panic!("pane {id}: refused before it broke: {m}"),
                Ok(_) => {}
                Err(e) => panic!("pane {id}: no replay: {e}"),
            }
            break_it(&pane);
            then.encode(&mut client).unwrap();
            let mut rest = Vec::new();
            client
                .read_to_end(&mut rest)
                .unwrap_or_else(|e| panic!("pane {id}: the connection was not ended: {e}"));
            assert_eq!(
                served
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap_or_else(|e| panic!(
                        "pane {id}: the connection's thread is stuck, or panicked: {e}"
                    )),
                Ok(()),
                "pane {id}"
            );
            assert!(
                reg.get(id).is_some(),
                "pane {id} is kept until it is closed"
            );
            kill_pane(&reg, id);
            await_not_running(shell);
        }
    }

    /// A handoff with broken panes is refused before any pane is closed, and
    /// the refusal names every broken pane. Before, the handoff closed the
    /// panes that cannot cross listed ahead of a broken pane, then panicked on
    /// it. A pane whose terminal's lock a panic poisoned crosses, where before
    /// it was taken for one that cannot cross and closed. Once the broken
    /// panes are closed, the handoff goes ahead.
    #[cfg(unix)]
    #[test]
    fn a_broken_pane_refuses_a_handoff_before_anything_is_closed() {
        let (broken_id, bare_broken_id, poisoned_id) = (90_701, 90_702, 90_703);
        let reg = Registry::new();
        let broken = cat_pane(broken_id);
        let bare_broken = cat_pane(bare_broken_id);
        let poisoned = cat_pane(poisoned_id);
        for pane in [&broken, &bare_broken, &poisoned] {
            reg.insert(pane.clone());
        }
        let poisoned_fd = poisoned
            .carry()
            .expect("a whole pane")
            .expect("a pty pane")
            .master_fd;

        // Panes a handoff closes, as it does native-SSH ones: added until one
        // of them is listed ahead of both broken panes, which a handoff that
        // closes as it asks would close, or until there are 16. The registry's
        // order is a hash map's, so a broken pane may come first however many
        // there are; the test holds either way.
        let mut terminals = vec![bare_broken.uncarriable_for_test()];
        let mut closable = Vec::new();
        let ahead = |reg: &Registry, closable: &[u64]| {
            reg.all()
                .iter()
                .map(|pane| pane.id)
                .find(|id| *id == broken_id || *id == bare_broken_id || closable.contains(id))
                .is_some_and(|id| closable.contains(&id))
        };
        while closable.len() < 16 && !ahead(&reg, &closable) {
            let pane = cat_pane(90_710 + closable.len() as u64);
            terminals.push(pane.uncarriable_for_test());
            closable.push(pane.id);
            reg.insert(pane);
        }

        poisoned.break_terminal_for_test();
        broken.break_for_test();
        // Broken without a terminal handle: refused all the same.
        bare_broken.break_for_test();
        let why = ready_crossing(&reg, reg.all())
            .err()
            .expect("broken panes refuse the handoff");
        assert!(
            why.starts_with(&format!(
                "pane {broken_id} is broken: a panic in one of its threads poisoned its state; \
                 pane {bare_broken_id} is broken"
            )),
            "{why}"
        );
        assert!(
            why.ends_with(&format!(
                "so a handoff cannot carry them; close them (tty7 pane close %{broken_id} \
                 %{bare_broken_id}), then try again"
            )),
            "{why}"
        );
        for id in [broken_id, bare_broken_id, poisoned_id]
            .into_iter()
            .chain(closable.iter().copied())
        {
            assert!(
                reg.get(id).is_some(),
                "pane {id} closed by a refused handoff"
            );
        }

        kill_pane(&reg, broken_id);
        kill_pane(&reg, bare_broken_id);
        let crossing = ready_crossing(&reg, reg.all())
            .expect("with the broken panes closed, the handoff goes ahead");
        assert_eq!(
            crossing.staged.panes,
            [(poisoned_id, poisoned_fd)],
            "a poisoned terminal lock still crosses, with its own terminal"
        );
        let kept = &crossing.still.panes;
        assert!(kept.iter().any(|pane| pane.id == poisoned_id), "let go of");
        for id in &closable {
            assert!(
                reg.get(*id).is_none(),
                "pane {id} not closed by the handoff"
            );
        }
        assert!(reg.get(poisoned_id).is_some());
        drop(terminals);
    }

    /// A handoff whose state cannot be written down is refused with every pane
    /// still open. Before, it was written down only once the panes that cannot
    /// cross had been hung up, so a native-SSH session was lost to a handoff
    /// that never happened.
    #[cfg(unix)]
    #[test]
    fn a_handoff_that_cannot_be_staged_closes_nothing() {
        use std::os::unix::ffi::OsStrExt as _;
        let (unwritable_id, closable_id) = (90_721, 90_722);
        let reg = Registry::new();
        let unwritable = cat_pane(unwritable_id);
        let closable = cat_pane(closable_id);
        // What a handoff closes, as it does a native-SSH pane.
        let terminal = closable.uncarriable_for_test();
        unwritable
            .apply_reported_agent_event(crate::core::cli_agent::AgentEvent {
                cwd: Some(std::ffi::OsStr::from_bytes(b"/d\xff").into()),
                ..crate::core::cli_agent::parse_agent_event_body(
                    br#"{"v":1,"agent":"codex","event":"prompt-submit","session_id":"s"}"#,
                )
                .unwrap()
            })
            .unwrap();
        reg.insert(unwritable.clone());
        reg.insert(closable.clone());

        let why = ready_crossing(&reg, reg.all())
            .err()
            .expect("what cannot be written down refuses the handoff");
        assert!(why.contains("could not stage the handoff"), "{why}");
        for id in [unwritable_id, closable_id] {
            assert!(
                reg.get(id).is_some(),
                "pane {id} closed by a refused handoff"
            );
        }
        assert!(closable.alive());

        kill_pane(&reg, unwritable_id);
        ready_crossing(&reg, reg.all()).expect("without that pane the handoff goes ahead");
        assert!(reg.get(closable_id).is_none(), "closed by the handoff");
        drop(terminal);
    }

    /// A handoff does not go ahead while a filesystem call made for a pane is
    /// out: the exec would wait for it, for good on a mount whose server is
    /// gone, with no pane served.
    #[cfg(unix)]
    #[test]
    fn a_filesystem_that_does_not_answer_refuses_a_handoff() {
        let (open_id, closable_id) = (90_731, 90_732);
        let reg = Registry::new();
        let open = cat_pane(open_id);
        let closable = cat_pane(closable_id);
        // What a handoff closes, as it does a native-SSH pane.
        let terminal = closable.uncarriable_for_test();
        reg.insert(open);
        reg.insert(closable);
        let gone = std::path::Path::new("/mnt/its-server-is-gone");
        let out = fs_calls::CALLS.begin(gone);

        let why = ready_crossing(&reg, reg.all())
            .err()
            .expect("the call that is out refuses the handoff");
        assert!(why.contains("/mnt/its-server-is-gone"), "{why}");
        for id in [open_id, closable_id] {
            assert!(
                reg.get(id).is_some(),
                "pane {id} closed by a refused handoff"
            );
        }

        drop(out);
        let crossing = ready_crossing(&reg, reg.all()).expect("nothing is out any more");
        assert_eq!(crossing.staged.panes.len(), 1);
        assert!(reg.get(closable_id).is_none(), "closed by the handoff");
        drop(terminal);
    }

    /// A path that is named in a refusal can hold whatever its owner put there,
    /// and has no say in what the terminal does that it is printed to.
    #[cfg(unix)]
    #[test]
    fn a_refused_handoff_names_no_control_characters() {
        let about = ["/mnt/a b/\u{1b}]0;x\u{7}\r\n\u{9b}2J", "/mnt/共有/é"];
        let why = no_answer_about(about.map(String::from).to_vec());
        assert!(!why.contains(char::is_control), "{why:?}");
        assert!(
            why.contains(r"about /mnt/a b/\u{1b}]0;x\u{7}\r\n\u{9b}2J, /mnt/共有/é, and"),
            "{why}"
        );
    }

    /// Threads that could not be looked at are a reason of their own: whether
    /// the daemon would hang, or a stop help, nobody knows then.
    #[cfg(unix)]
    #[test]
    fn a_handoff_refused_for_a_shortage_says_so() {
        use crate::daemon::protocol::HANDOFF_WOULD_HANG;
        let shortage = std::io::Error::from_raw_os_error(libc::EMFILE);
        let why = over_threads(held::Unready::Unseen(shortage));
        assert!(
            why.starts_with("could not look at the daemon's threads: "),
            "{why}"
        );
        assert!(!why.contains(HANDOFF_WOULD_HANG), "{why}");
        let why = over_threads(held::Unready::Held(vec!["/mnt/gone".into()]));
        assert!(why.contains(HANDOFF_WOULD_HANG), "{why}");
    }

    /// Nor does it while any other thread of the daemon is held by a
    /// filesystem that does not answer, as one that lists a directory for a
    /// file tree is. A pipe that nobody has the other end of stands in for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_a_filesystem_holds_refuses_a_handoff() {
        let (open_id, closable_id) = (90_736, 90_737);
        let reg = Registry::new();
        reg.insert(cat_pane(open_id));
        let closable = cat_pane(closable_id);
        // What a handoff closes, as it does a native-SSH pane.
        let terminal = closable.uncarriable_for_test();
        reg.insert(closable);
        let tmp = tempfile::tempdir().unwrap();
        let unanswered = tmp.path().join("unanswered");
        let holds = held::hold_by(&unanswered);

        let why = ready_crossing(&reg, reg.all())
            .err()
            .expect("the thread refuses the handoff");
        assert!(why.contains(unanswered.to_str().unwrap()), "{why}");
        for id in [open_id, closable_id] {
            assert!(
                reg.get(id).is_some(),
                "pane {id} closed by a refused handoff"
            );
        }

        held::let_go(&unanswered, holds);
        let crossing = ready_crossing(&reg, reg.all()).expect("nothing is held any more");
        assert_eq!(crossing.staged.panes.len(), 1);
        assert!(reg.get(closable_id).is_none(), "closed by the handoff");
        drop(terminal);
    }

    /// The panes that cannot cross are closed, and the machine tree is written
    /// down, after that look at the threads. One that is caught meanwhile
    /// still refuses the handoff, where the exec would hang.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_caught_while_a_handoff_closes_panes_refuses_it() {
        use crate::core::machine::{self, MACHINE_FILE, MachineStore, OBSERVE_SLOT, PaneSeed};
        let _slot = OBSERVE_SLOT.lock().unwrap_or_else(|e| e.into_inner());
        let (open_id, closable_id) = (90_738, 90_739);
        let reg = Registry::new();
        reg.insert(cat_pane(open_id));
        let closable = cat_pane(closable_id);
        let terminal = closable.uncarriable_for_test();
        reg.insert(closable);
        let tmp = tempfile::tempdir().unwrap();
        // The exec fails, if it comes to that.
        let unrunnable = tmp.path().join("unrunnable");
        std::fs::write(&unrunnable, "#!/nonexistent/interpreter\n").unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&unrunnable, executable).unwrap();
        let unanswered = tmp.path().join("unanswered");

        // Writing the tree down waits for whoever is being told of a change to
        // it: here until the panes are closed and a thread is held.
        let store = MachineStore::open(tmp.path().join(MACHINE_FILE));
        let workspace = store.workspace_create(None, None, None).unwrap().id;
        store
            .tab_create(workspace, None, PaneSeed::bare(open_id), None, None)
            .unwrap();
        machine::publish_observations(&store);
        let (telling, is_told) = mpsc::channel();
        let (go_on, waits) = mpsc::channel::<()>();
        let waits = Mutex::new(waits);
        let _told = store.subscribe(Arc::new(move |_, _| {
            telling.send(()).unwrap();
            let _ = waits.lock().unwrap().recv();
        }));
        let (why, holds) = std::thread::scope(|scope| {
            scope.spawn(|| store.note_pane_facts(open_id, |pane| pane.title = "t".into()));
            is_told.recv().unwrap();
            let handing_over = scope.spawn(|| hand_over(&reg, &unrunnable).to_string());
            assert!(holds_within(std::time::Duration::from_secs(20), || {
                reg.get(closable_id).is_none()
            }));
            let holds = held::hold_by(&unanswered);
            drop(go_on);
            (handing_over.join().unwrap(), holds)
        });
        machine::withdraw_observations();
        held::let_go(&unanswered, holds);
        assert!(why.contains(unanswered.to_str().unwrap()), "{why}");
        assert!(reg.get(open_id).is_some());
        drop(terminal);
    }

    /// The directory a client means is looked for on disk as a call a handoff
    /// knows of, and with nothing held that others need meanwhile.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_directory_a_client_means_is_looked_for_with_nothing_held() {
        use std::os::unix::ffi::OsStringExt as _;

        let id = 90_733;
        let tmp = tempfile::tempdir().unwrap();
        let named = std::ffi::OsString::from_vec(b"caf\xe9".to_vec());
        let dir = tmp.path().canonicalize().unwrap().join(named);
        std::fs::create_dir(&dir).unwrap();
        let reg = Registry::new();
        reg.insert(script_pane_in(id, "exec cat", dir.clone()));
        let asked = std::path::PathBuf::from(dir.to_string_lossy().into_owned());
        let begun = |path: &std::path::Path| fs_calls::CALLS.begun(path);
        let before = begun(&dir);

        let silent = fs_calls::CALLS
            .stop(std::time::Duration::from_secs(20))
            .expect("no call is out");
        let (meant, waited) = std::thread::scope(|scope| {
            let looked = scope.spawn(|| reg.directory_meant(asked.clone()));
            std::thread::sleep(std::time::Duration::from_millis(100));
            let waited = !looked.is_finished();
            assert!(reg.panes.try_lock().is_ok(), "the registry is held");
            assert_eq!(reg.list().len(), 1);
            drop(silent);
            (looked.join().unwrap(), waited)
        });
        assert!(waited, "looked while calls are stopped");
        assert_eq!(meant, dir);
        assert_eq!((begun(&asked), begun(&dir) - before), (1, 1));
        kill_pane(&reg, id);
    }

    /// From the moment the panes are written down until the exec no pane takes
    /// anything off its terminal; and when there is no exec, for whatever
    /// reason, every pane goes on.
    #[cfg(unix)]
    #[test]
    fn no_pane_reads_on_after_it_is_written_down_until_the_handoff_fails() {
        let (printing_id, broken_id) = (90_741, 90_742);
        let reg = Registry::new();
        let printing = script_pane(printing_id, "while :; do echo on; sleep 0.001; done");
        let goes_on = || {
            let mark = printing.scrollback_mark();
            holds_within(std::time::Duration::from_secs(20), || {
                printing.scrollback_mark() > mark
            })
        };
        reg.insert(printing.clone());
        assert!(goes_on());

        let crossing = ready_crossing(&reg, reg.all()).expect("the handoff goes ahead");
        let written_down = printing.scrollback_mark();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(printing.scrollback_mark(), written_down, "it read on");
        // As when the exec fails.
        drop(crossing);
        assert!(goes_on(), "stopped by a handoff whose exec failed");

        let broken = cat_pane(broken_id);
        broken.break_for_test();
        reg.insert(broken);
        assert!(ready_crossing(&reg, reg.all()).is_err());
        assert!(goes_on(), "stopped by a handoff that was refused");
        kill_pane(&reg, broken_id);
        kill_pane(&reg, printing_id);
    }

    /// Readers that are not done with a read in time are waited for, all of
    /// them together no longer than one, and do not stop the handoff.
    #[cfg(unix)]
    #[test]
    fn readers_that_do_not_stop_do_not_stop_a_handoff() {
        let reg = Registry::new();
        let stuck: Vec<_> = (90_750..90_762).map(cat_pane).collect();
        for pane in &stuck {
            reg.insert(pane.clone());
        }
        let reading: Vec<_> = stuck.iter().map(|pane| pane.read_for_test()).collect();

        let began = Instant::now();
        let crossing = ready_crossing(&reg, reg.all()).expect("the handoff goes ahead");
        let took = began.elapsed();
        assert!(took >= READ_LIMIT, "not waited for: {took:?}");
        assert!(took < READ_LIMIT * 8, "waited for in turn: {took:?}");
        assert_eq!(crossing.staged.panes.len(), stuck.len());
        drop(crossing);
        drop(reading);
        for pane in &stuck {
            kill_pane(&reg, pane.id);
        }
    }

    /// Closing a pane waits for its reader. So none is closed with its reader
    /// still stopped: not those a handoff closes, and not one that was closed
    /// while the handoff was under way, when there is no exec after all.
    #[cfg(unix)]
    #[test]
    fn a_handoff_closes_no_pane_whose_reader_it_keeps_stopped() {
        let reg = Registry::new();
        let mut terminals = Vec::new();
        for id in 90_770..90_776 {
            let pane = cat_pane(id);
            terminals.push(pane.uncarriable_for_test());
            reg.insert(pane);
        }
        for id in 90_780..90_786 {
            reg.insert(cat_pane(id));
        }
        // Two seconds each is what they would take with the reader stopped.
        let limit = std::time::Duration::from_secs(6);
        let began = Instant::now();
        let crossing = ready_crossing(&reg, reg.all()).expect("the handoff goes ahead");
        assert!(began.elapsed() < limit, "{:?}", began.elapsed());
        assert_eq!(crossing.staged.panes.len(), 6);

        let closed = take_out(&reg, 90_780..90_786);
        drop(crossing);
        assert!(holds_within(limit, || closed.iter().all(is_let_go)));
    }

    /// Closes those panes as far as the registry goes, with somebody still
    /// holding them.
    #[cfg(unix)]
    fn take_out(reg: &Registry, ids: std::ops::Range<u64>) -> Vec<std::sync::Weak<DaemonPane>> {
        ids.map(|id| Arc::downgrade(&reg.remove(id).expect("the pane")))
            .collect()
    }

    #[cfg(unix)]
    fn is_let_go(pane: &std::sync::Weak<DaemonPane>) -> bool {
        pane.strong_count() == 0
    }

    /// Nor is one that somebody else closed while the handoff was under way,
    /// when the handoff is then refused, for whatever reason.
    #[cfg(unix)]
    #[test]
    fn a_refused_handoff_lets_go_of_the_readers_before_the_panes() {
        type Refuse = fn(&DaemonPane) -> Option<fs_calls::Call<'static>>;
        let refusals: [(&str, Refuse); 3] = [
            ("is broken", |pane| {
                pane.break_for_test();
                None
            }),
            ("could not stage the handoff", |pane| {
                use std::os::unix::ffi::OsStrExt as _;
                pane.apply_reported_agent_event(crate::core::cli_agent::AgentEvent {
                    cwd: Some(std::ffi::OsStr::from_bytes(b"/d\xff").into()),
                    ..crate::core::cli_agent::parse_agent_event_body(
                        br#"{"v":1,"agent":"codex","event":"prompt-submit","session_id":"s"}"#,
                    )
                    .unwrap()
                })
                .unwrap();
                None
            }),
            ("/mnt/gone", |_| {
                Some(fs_calls::CALLS.begin(std::path::Path::new("/mnt/gone")))
            }),
        ];
        for (n, (why, refuse)) in (0u64..).zip(refusals) {
            let ids = 90_800 + n * 10..90_806 + n * 10;
            let reg = Registry::new();
            for id in ids.clone() {
                reg.insert(cat_pane(id));
            }
            let refusing = cat_pane(ids.end);
            let _out = refuse(&refusing);
            reg.insert(refusing);
            let panes = reg.all();
            let closed = take_out(&reg, ids.clone());

            // Two seconds each is what they would take with the reader stopped.
            let limit = std::time::Duration::from_secs(6);
            let began = Instant::now();
            let refused = ready_crossing(&reg, panes).err().expect("refused");
            assert!(began.elapsed() < limit, "{why}: {:?}", began.elapsed());
            assert!(
                holds_within(limit, || closed.iter().all(is_let_go)),
                "{why}"
            );
            assert!(refused.contains(why), "{refused}");
            kill_pane(&reg, ids.end);
        }
    }

    /// A pane a handoff closes gives its history back, which may ask the
    /// filesystem, and that waits until the handoff is over.
    #[cfg(unix)]
    #[test]
    fn a_handoff_does_not_wait_for_what_it_keeps_waiting() {
        let id = 90_792;
        let reg = Arc::new(Registry::new());
        let closable = cat_pane(id);
        let terminal = closable.uncarriable_for_test();
        reg.insert(closable);
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("history");
        std::fs::write(&origin, "old\n").unwrap();
        history_to_give_back(id, &origin);

        let (over, is_over) = mpsc::channel();
        std::thread::spawn(move || {
            drop(ready_crossing(&reg, reg.all()).expect("the handoff goes ahead"));
            over.send(()).unwrap();
        });
        is_over
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the handoff waits for itself");
        assert!(holds_within(std::time::Duration::from_secs(20), || {
            std::fs::read_to_string(&origin).unwrap() == "old\nnew\n"
        }));
        drop(terminal);
    }

    /// Leaves a history for pane `id` that has "new" to go to `origin`.
    #[cfg(unix)]
    fn history_to_give_back(id: u64, origin: &std::path::Path) -> std::path::PathBuf {
        let history = crate::daemon::history::path_for(id).expect("a place for it");
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(&history, "old\nnew\n").unwrap();
        std::fs::write(history.with_extension("seed"), "4").unwrap();
        std::fs::write(history.with_extension("origin"), origin.to_str().unwrap()).unwrap();
        history
    }

    /// A native-SSH pane has no history. A file by its number is one that a
    /// daemon that was killed left behind, and closing the pane for a handoff
    /// must not wait to give that back until the handoff is over.
    #[cfg(unix)]
    #[test]
    fn a_native_ssh_pane_gives_no_history_back() {
        pin_test_dir();
        let id = 90_793;
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let spec = serde_json::json!({
            "host": "127.0.0.1", "port": port, "user": "nobody", "auth_mode": "agent",
        });
        let spec = serde_json::from_value(spec).unwrap();
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let pane = DaemonPane::spawn_native_ssh(id, size, spec, None, || {}).unwrap();
        let reg = Arc::new(Registry::new());
        reg.insert(pane);
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("history");
        std::fs::write(&origin, "old\n").unwrap();
        let history = history_to_give_back(id, &origin);

        let (over, is_over) = mpsc::channel();
        std::thread::spawn({
            let reg = reg.clone();
            move || {
                drop(ready_crossing(&reg, reg.all()).expect("the handoff goes ahead"));
                over.send(()).unwrap();
            }
        });
        is_over
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the handoff waits for itself");
        assert!(reg.get(id).is_none(), "closed by the handoff");
        assert_eq!(std::fs::read_to_string(&origin).unwrap(), "old\n");
        assert!(history.exists(), "it is not this pane's to give back");
        std::fs::remove_file(history).unwrap();
    }

    /// Whoever asked for a handoff hears that there is none, also when a pane
    /// closed meanwhile has its history to give back to a file that nobody
    /// answers for: a pipe that has no reader stands in for one.
    #[cfg(unix)]
    #[test]
    fn a_refused_handoff_does_not_wait_for_a_history_to_be_given_back() {
        let (closed_id, broken_id) = (90_794, 90_795);
        let reg = Registry::new();
        reg.insert(cat_pane(closed_id));
        let broken = cat_pane(broken_id);
        broken.break_for_test();
        reg.insert(broken);
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("history");
        let name = std::ffi::CString::new(origin.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        history_to_give_back(closed_id, &origin);
        let panes = reg.all();
        reg.remove(closed_id).expect("the pane");

        let (over, is_over) = mpsc::channel();
        std::thread::spawn(move || {
            let refused = ready_crossing(&reg, panes).err();
            kill_pane(&reg, broken_id);
            over.send(refused).unwrap();
        });
        let refused = is_over
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("the refusal waits for the history");
        assert!(refused.expect("refused").contains("is broken"));
        assert_eq!(std::fs::read_to_string(&origin).unwrap(), "new\n");
    }

    /// The gateway a handoff stopped is started again when there was none.
    #[cfg(unix)]
    #[test]
    fn a_refused_handoff_lets_the_gateway_start_again() {
        let id = 90_791;
        let reg = Registry::new();
        let broken = cat_pane(id);
        broken.break_for_test();
        reg.insert(broken);
        let why = hand_over(&reg, std::path::Path::new("/bin/sh")).to_string();
        assert!(why.contains("is broken"), "{why}");
        assert!(!crate::daemon::mobile::is_stopped_for_handoff());
        kill_pane(&reg, id);
    }

    /// An agent hook's report while a pane is broken. A shared Codex server's
    /// report about the broken pane's session is dropped and answered as
    /// taken, not given to the pane the hook named (the one that started the
    /// server); its report about that pane's own session still reaches it.
    /// Once a working pane has resumed the broken one's session, as a window
    /// replacing the broken pane does, a report about that session is the
    /// working pane's. A Claude report naming the broken pane is taken and
    /// dropped when its hook runs under the pane's shell, and refused from
    /// anywhere else; a Prime Agent report from its detached daemon is taken
    /// and dropped when the pane last ran Prime Agent. Before, each of these
    /// panicked on the broken pane, and
    /// the hook, finding no answer, wrote the report to its tty: for the
    /// shared server, the tty of the pane that started it, which then read it
    /// as its own.
    #[cfg(unix)]
    #[test]
    fn a_hooks_report_is_told_apart_from_a_broken_panes() {
        use crate::core::cli_agent::{AgentStatus, CLIAgent};

        let (broken_id, starter_id, resumed_id, prime_id) = (90_601, 90_602, 90_603, 90_604);
        let reg = Arc::new(Registry::new());
        let broken = cat_pane(broken_id);
        let starter = cat_pane(starter_id);
        broken.run_agent_for_test(CLIAgent::Codex, "broken-session");
        starter.run_agent_for_test(CLIAgent::Codex, "starter-session");
        reg.insert(broken.clone());
        reg.insert(starter.clone());
        broken.break_for_test();
        let read = broken.codex_candidate(CLIAgent::Codex);
        assert!(read.broken && read.runs_codex, "{read:?}");
        assert_eq!(read.session.as_deref(), Some("broken-session"));
        assert_eq!(read.cwd.as_deref(), Some(std::path::Path::new("/")));
        assert!(!starter.codex_candidate(CLIAgent::Codex).broken);
        let report = |pane_id, pid, agent: &str, session: &str| ClientMsg::AgentEvent {
            pane_id,
            pid,
            event: format!(
                r#"{{"v":1,"agent":"{agent}","event":"prompt-submit","session_id":"{session}"}}"#
            ),
        };
        let starters = || starter.agent_state().expect("the starter runs Codex").state;

        let shared = std::process::id();
        assert!(matches!(
            ask(&reg, report(starter_id, shared, "codex", "broken-session")),
            Some(DaemonMsg::InputAck { .. })
        ));
        assert_eq!(
            starters().session_id.as_deref(),
            Some("starter-session"),
            "the broken pane's report did not land on the starter"
        );
        assert_eq!(starters().status, AgentStatus::Idle);
        assert!(matches!(
            ask(&reg, report(starter_id, shared, "codex", "starter-session")),
            Some(DaemonMsg::InputAck { .. })
        ));
        assert_eq!(starters().status, AgentStatus::Working);

        // A report the broken pane is found to own, with a session it has not
        // reported: a tie the named pane breaks. Dropped, not applied.
        assert!(matches!(
            ask(&reg, report(broken_id, shared, "codex", "other-session")),
            Some(DaemonMsg::InputAck { .. })
        ));
        assert_eq!(
            broken.codex_candidate(CLIAgent::Codex).session.as_deref(),
            Some("broken-session"),
            "the report was applied to the broken pane"
        );
        assert_eq!(
            starters().session_id.as_deref(),
            Some("starter-session"),
            "the report the tie gave the broken pane went to the starter"
        );

        let resumed = cat_pane(resumed_id);
        resumed.run_agent_for_test(CLIAgent::Codex, "broken-session");
        reg.insert(resumed.clone());
        assert!(matches!(
            ask(&reg, report(starter_id, shared, "codex", "broken-session")),
            Some(DaemonMsg::InputAck { .. })
        ));
        assert_eq!(
            resumed.agent_state().expect("it runs Codex").state.status,
            AgentStatus::Working,
            "the resumed session's report went to the broken pane"
        );

        let inside = broken.shell_pid_for_test().expect("a shell pid");
        assert!(matches!(
            ask(&reg, report(broken_id, inside, "claude", "c")),
            Some(DaemonMsg::InputAck { .. })
        ));
        assert!(matches!(
            ask(&reg, report(broken_id, shared, "claude", "c")),
            Some(DaemonMsg::Error(_))
        ));
        assert!(
            matches!(
                ask(&reg, report(broken_id, shared, "prime-agent", "p")),
                Some(DaemonMsg::Error(_))
            ),
            "a detached Prime Agent report about a pane that runs Codex"
        );

        let prime = cat_pane(prime_id);
        prime.run_agent_for_test(CLIAgent::PrimeAgent, "prime-session");
        reg.insert(prime.clone());
        prime.break_for_test();
        assert!(
            matches!(
                ask(&reg, report(prime_id, shared, "prime-agent", "p")),
                Some(DaemonMsg::InputAck { .. })
            ),
            "a detached Prime Agent report about a broken pane that last ran it"
        );
    }

    /// A broken pane's controller can still close panes, its own included,
    /// and answer an SSH prompt: neither is a message a broken pane stops
    /// taking.
    #[cfg(unix)]
    #[test]
    fn a_broken_panes_controller_can_still_close_panes() {
        let (broken_id, other_id) = (90_501, 90_502);
        let reg = Arc::new(Registry::new());
        let broken = cat_pane(broken_id);
        let other = cat_pane(other_id);
        let shells = [
            broken.shell_pid_for_test().expect("a shell pid"),
            other.shell_pid_for_test().expect("a shell pid"),
        ];
        reg.insert(broken.clone());
        reg.insert(other);
        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let served = {
            let reg = reg.clone();
            std::thread::spawn(move || handle_conn(server, reg).map_err(|e| e.to_string()))
        };
        ClientMsg::Attach {
            pane_id: broken_id,
            size: crate::daemon::protocol::WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 17,
            },
            allow_remote_clipboard_write: false,
        }
        .encode(&mut client)
        .unwrap();
        DaemonMsg::read(&mut client).expect("the replay's first frame");
        broken.break_for_test();
        drop(broken);

        // The answer to an SSH prompt goes to the pane's broker and keeps
        // the connection: the kill after it is still done.
        ClientMsg::AuthResponse {
            request_id: 1,
            response: crate::daemon::protocol::AuthResponse::Cancelled,
        }
        .encode(&mut client)
        .unwrap();
        ClientMsg::Kill { pane_id: other_id }
            .encode(&mut client)
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reg.get(other_id).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the other pane was not closed in time"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        ClientMsg::Kill { pane_id: broken_id }
            .encode(&mut client)
            .unwrap();
        let mut rest = Vec::new();
        std::io::Read::read_to_end(&mut client, &mut rest).expect("the connection ended");
        assert_eq!(served.join().expect("no panic"), Ok(()));
        assert!(
            reg.get(broken_id).is_none(),
            "the broken pane was not closed"
        );
        for shell in shells {
            await_not_running(shell);
        }
    }

    /// Input a pane cannot write is answered with an error, not
    /// acknowledged: input its pty refuses, and input whose lock a panic
    /// poisoned.
    #[cfg(unix)]
    #[test]
    fn input_a_pane_cannot_write_is_refused() {
        let reg = Arc::new(Registry::new());
        let refused: [(u64, fn(&DaemonPane)); 2] = [
            (90_301, DaemonPane::refuse_input_for_test),
            (90_302, DaemonPane::break_input_for_test),
        ];
        for (id, refuse) in refused {
            let pane = cat_pane(id);
            reg.insert(pane.clone());
            refuse(&pane);
            assert!(!pane.is_broken(), "pane {id}: its state is still whole");

            assert!(pane.write_input(b"lost\n").is_err(), "pane {id}");
            match ask(
                &reg,
                ClientMsg::SendInput {
                    pane_id: id,
                    bytes: b"lost\n".to_vec(),
                },
            ) {
                Some(DaemonMsg::Error(m)) if m.contains("writing its input failed") => {}
                other => panic!("pane {id}: expected the input refused, got {other:?}"),
            }
            assert_eq!(
                ask(
                    &reg,
                    ClientMsg::SendInput {
                        pane_id: id,
                        bytes: Vec::new(),
                    },
                ),
                Some(DaemonMsg::InputAck { pane_id: id }),
                "pane {id}: nothing to write is taken"
            );
        }
        reg.drain_and_kill();
    }

    /// The answer tells input of which nothing went in from input of which some
    /// may have: only the first can be sent again.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn input_to_a_session_is_answered_with_whether_any_of_it_went_in() {
        use crate::core::cli_agent::CLIAgent;
        let reg = Arc::new(Registry::new());
        let id = 90_303;
        let send = |pane_id: u64, session: &str| {
            ask(
                &reg,
                ClientMsg::SendInputToSession {
                    pane_id,
                    bytes: b"text\n".to_vec(),
                    session: session.into(),
                },
            )
        };
        let withheld = |answer: Option<DaemonMsg>, why: &str| match answer {
            Some(DaemonMsg::InputWithheld(m)) if m.contains(why) => {}
            other => panic!("expected it withheld with {why:?}, got {other:?}"),
        };
        withheld(send(id, "one"), "no such pane 90303");

        let pane = script_pane(id, "exec bash -c 'exec -a claude cat'");
        reg.insert(pane.clone());
        pane.run_agent_for_test(CLIAgent::Claude, "one");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while send(id, "one") != Some(DaemonMsg::InputAck { pane_id: id }) {
            assert!(
                std::time::Instant::now() < deadline,
                "the agent never came up"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        withheld(
            send(id, "two"),
            "pane 90303: its agent is not in that session",
        );

        pane.refuse_input_for_test();
        withheld(send(id, "two"), "not in that session");
        match send(id, "one") {
            Some(DaemonMsg::Error(m)) if m.contains("writing its input failed") => {}
            other => panic!("expected an error, got {other:?}"),
        }
        reg.drain_and_kill();
    }

    #[test]
    fn an_empty_registry_serves_empty_aggregates() {
        use crate::host::server::PaneDirectory as _;
        let reg = Registry::new();
        assert_eq!(reg.pane_count(), 0);
        assert!(reg.agent_states().is_empty());
    }

    #[test]
    fn the_observer_loop_refuses_writes_and_honors_detach() {
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let mut wire = Vec::new();
        ClientMsg::Input(b"echo hijack\r".to_vec())
            .encode(&mut wire)
            .unwrap();
        ClientMsg::Resize(size).encode(&mut wire).unwrap();
        ClientMsg::QueryProcs { pane_id: 1 }
            .encode(&mut wire)
            .unwrap();
        ClientMsg::Detach.encode(&mut wire).unwrap();
        ClientMsg::Input(b"too late".to_vec())
            .encode(&mut wire)
            .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        observe_loop(
            &mut std::io::Cursor::new(wire),
            || false,
            |m| tx.send(m).is_ok(),
            |_| {},
        );
        drop(tx);

        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Error(m)) if m.contains("read-only")),
            "an observer's Input must be answered with an Error, not forwarded"
        );
        assert!(
            matches!(rx.try_recv(), Ok(DaemonMsg::Error(m)) if m.contains("read-only")),
            "an observer's Resize must be answered with an Error, not applied"
        );
        assert!(
            rx.try_recv().is_err(),
            "Detach ends the loop; frames after it are never read"
        );
    }

    #[test]
    fn the_observer_loop_ends_at_stream_eof() {
        let (tx, rx) = std::sync::mpsc::channel();
        observe_loop(
            &mut std::io::Cursor::new(Vec::<u8>::new()),
            || false,
            |m| tx.send(m).is_ok(),
            |_| {},
        );
        drop(tx);
        assert!(rx.try_recv().is_err());
    }

    /// Once the pane breaks, nothing the observer sends is done, a lease
    /// included (it would resize the pane through its poisoned state), and
    /// the loop ends.
    #[test]
    fn the_observer_loop_ends_when_its_pane_breaks() {
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let mut wire = Vec::new();
        for _ in 0..2 {
            ClientMsg::Lease(LeaseRequest::Take {
                size,
                by: "phone".into(),
            })
            .encode(&mut wire)
            .unwrap();
            ClientMsg::Input(b"x".to_vec()).encode(&mut wire).unwrap();
        }
        let read = std::cell::Cell::new(0);
        let (refusals, leases) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        observe_loop(
            &mut std::io::Cursor::new(wire),
            || {
                read.set(read.get() + 1);
                read.get() > 2
            },
            |_| {
                refusals.set(refusals.get() + 1);
                true
            },
            |_| leases.set(leases.get() + 1),
        );
        assert_eq!(
            (leases.get(), refusals.get()),
            (1, 1),
            "what came before the break is done, and nothing after"
        );
        assert_eq!(read.get(), 3, "the loop asks once per message, and stops");
    }

    #[cfg(unix)]
    mod conn {
        use super::super::{OUTPUT_COALESCE_CAP, Registry, handle_conn, spawn_writer};
        use crate::daemon::protocol::{ClientMsg, DaemonMsg, WinSize};
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, mpsc};
        use std::thread;

        const SIZE: WinSize = WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };

        fn serve() -> (UnixStream, thread::JoinHandle<()>) {
            let (client, server) = UnixStream::pair().unwrap();
            let reg = Arc::new(Registry::new());
            let h = thread::spawn(move || {
                let _ = handle_conn(server, reg);
            });
            (client, h)
        }

        #[test]
        fn list_on_empty_registry_replies_with_empty_pane_list() {
            let (mut client, h) = serve();
            ClientMsg::List.encode(&mut client).unwrap();
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::PaneList(vec![])
            );
            h.join().unwrap();
        }

        #[test]
        fn attach_to_missing_pane_reports_error() {
            let (mut client, h) = serve();
            ClientMsg::Attach {
                pane_id: 999,
                size: SIZE,
                allow_remote_clipboard_write: false,
            }
            .encode(&mut client)
            .unwrap();
            match DaemonMsg::read(&mut client).unwrap() {
                DaemonMsg::Error(msg) => assert!(msg.contains("999"), "error names the id"),
                other => panic!("expected Error, got {other:?}"),
            }
            h.join().unwrap();
        }

        #[test]
        fn observe_of_a_missing_pane_reports_error() {
            let (mut client, h) = serve();
            ClientMsg::Observe {
                pane_id: 999,
                size: SIZE,
            }
            .encode(&mut client)
            .unwrap();
            match DaemonMsg::read(&mut client).unwrap() {
                DaemonMsg::Error(msg) => assert!(msg.contains("999"), "error names the id"),
                other => panic!("expected Error, got {other:?}"),
            }
            h.join().unwrap();
        }

        #[test]
        fn kill_unknown_pane_closes_without_reply() {
            let (mut client, h) = serve();
            ClientMsg::Kill { pane_id: 123 }
                .encode(&mut client)
                .unwrap();
            assert!(DaemonMsg::read(&mut client).is_err());
            h.join().unwrap();
        }

        #[test]
        fn unexpected_opening_message_is_ignored_and_closed() {
            let (mut client, h) = serve();
            ClientMsg::Resize(SIZE).encode(&mut client).unwrap();
            assert!(DaemonMsg::read(&mut client).is_err());
            h.join().unwrap();
        }

        #[test]
        fn spawn_writer_frames_messages_then_exits_on_channel_close() {
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            tx.send(DaemonMsg::Output(b"hi".to_vec())).unwrap();
            tx.send(DaemonMsg::Exited { code: Some(0) }).unwrap();
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"hi".to_vec())
            );
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Exited { code: Some(0) }
            );

            drop(tx);
            writer.join().unwrap();
        }

        #[test]
        fn spawn_writer_coalesces_queued_outputs_into_one_frame() {
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            tx.send(DaemonMsg::Output(b"one".to_vec())).unwrap();
            tx.send(DaemonMsg::Output(b"two".to_vec())).unwrap();
            tx.send(DaemonMsg::Output(b"three".to_vec())).unwrap();
            drop(tx);

            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"onetwothree".to_vec()),
                "queued Outputs must merge into one frame, bytes in send order"
            );
            assert!(DaemonMsg::read(&mut client).is_err());
            writer.join().unwrap();
        }

        #[test]
        fn spawn_writer_splits_output_backlog_at_the_coalesce_cap() {
            const CHUNK: usize = 64 * 1024;
            let chunks: Vec<Vec<u8>> = (0u8..6).map(|i| vec![i; CHUNK]).collect();
            let expected: Vec<u8> = chunks.concat();

            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            for chunk in &chunks {
                tx.send(DaemonMsg::Output(chunk.clone())).unwrap();
            }
            drop(tx);

            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            let mut frames: Vec<Vec<u8>> = Vec::new();
            loop {
                match DaemonMsg::read(&mut client) {
                    Ok(DaemonMsg::Output(bytes)) => frames.push(bytes),
                    Ok(other) => panic!("expected only Output frames, got {other:?}"),
                    Err(_) => break,
                }
            }
            writer.join().unwrap();

            assert!(
                frames.len() >= 2,
                "a backlog over the cap must be split into multiple frames, got {}",
                frames.len()
            );
            for frame in &frames {
                assert!(
                    frame.len() <= OUTPUT_COALESCE_CAP + CHUNK,
                    "frame of {} bytes exceeds the cap by more than one message",
                    frame.len()
                );
            }
            assert_eq!(frames.concat(), expected, "no bytes lost or reordered");
        }

        #[test]
        fn spawn_writer_does_not_coalesce_outputs_across_a_non_output_message() {
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            tx.send(DaemonMsg::Output(b"before".to_vec())).unwrap();
            tx.send(DaemonMsg::Exited { code: Some(0) }).unwrap();
            tx.send(DaemonMsg::Output(b"after".to_vec())).unwrap();
            drop(tx);

            let (mut client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"before".to_vec()),
                "the first Output must not absorb bytes from beyond the Exited"
            );
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Exited { code: Some(0) },
                "the interrupting message keeps its place in the sequence"
            );
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"after".to_vec())
            );
            assert!(DaemonMsg::read(&mut client).is_err());
            writer.join().unwrap();
        }

        /// A client that takes nothing for its write timeout is let go: the
        /// writer gives up, and with it what was queued for the client, and
        /// the read the connection's loop is parked in is woken. The pane has
        /// not let go of the stream; the write alone gave up.
        #[test]
        fn a_client_that_takes_nothing_for_the_write_timeout_is_let_go() {
            use std::io::Read as _;
            let (client, server) = UnixStream::pair().unwrap();
            server
                .set_write_timeout(Some(std::time::Duration::from_millis(200)))
                .unwrap();
            let mut reader = server.try_clone().expect("clone the read half");
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let gate = Arc::new(crate::daemon::pane::OutputGate::new());
            let writer = spawn_writer(7, rx, server, gate);
            // Far more than the socket holds, to a client that never reads.
            for _ in 0..32 {
                tx.send(DaemonMsg::Output(vec![b'x'; 256 * 1024])).unwrap();
            }

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !writer.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                writer.is_finished(),
                "a write that took nothing for its timeout must end the writer"
            );
            writer.join().unwrap();
            assert_eq!(
                reader.read(&mut [0u8; 8]).unwrap(),
                0,
                "and the connection's read side is woken"
            );
            drop((tx, client));
        }

        /// Every pane connection has its writes give up after the write
        /// timeout, except one whose spawn said it may stall.
        #[test]
        fn a_connections_writes_give_up_unless_its_spawn_may_stall() {
            fn write_timeout_after(first: ClientMsg) -> Option<std::time::Duration> {
                let (mut client, server) = UnixStream::pair().unwrap();
                let probe = server.try_clone().unwrap();
                // Something the daemon must change, either way.
                probe
                    .set_write_timeout(Some(std::time::Duration::from_secs(7)))
                    .unwrap();
                let reg = Arc::new(Registry::new());
                let h = thread::spawn(move || {
                    let _ = handle_conn(server, reg);
                });
                first.encode(&mut client).unwrap();
                // The pane list, or the spawn's refusal.
                let answer = DaemonMsg::read(&mut client);
                assert!(
                    matches!(answer, Ok(DaemonMsg::PaneList(_)) | Ok(DaemonMsg::Error(_))),
                    "{answer:?}"
                );
                drop(client);
                h.join().unwrap();
                probe.write_timeout().unwrap()
            }
            let spawn = |may_stall| ClientMsg::Spawn {
                cwd: None,
                size: crate::daemon::protocol::WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 16,
                },
                // Refused before anything runs, once the timeout is set.
                shell: Some(crate::daemon::protocol::ShellSpec {
                    program: "/nonexistent/tty7-test-no-such-shell".into(),
                    args: Vec::new(),
                    args_are_tty7_defaults: false,
                }),
                owner: None,
                workspace: None,
                restore: None,
                allow_remote_clipboard_write: false,
                may_stall,
            };

            assert_eq!(
                write_timeout_after(ClientMsg::List),
                Some(crate::daemon::transport::CLIENT_WRITE_TIMEOUT)
            );
            assert_eq!(
                write_timeout_after(spawn(false)),
                Some(crate::daemon::transport::CLIENT_WRITE_TIMEOUT)
            );
            assert_eq!(write_timeout_after(spawn(true)), None);
        }

        #[test]
        fn spawn_writer_exits_on_write_failure_while_sender_is_alive() {
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let (client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            drop(client);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !writer.is_finished() && std::time::Instant::now() < deadline {
                let _ = tx.send(DaemonMsg::Output(b"into the void".to_vec()));
                thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(
                writer.is_finished(),
                "writer must exit once the socket write fails, without waiting for channel close"
            );
            writer.join().unwrap();
            drop(tx);
        }

        /// A message that cannot be encoded has put nothing on the stream, so
        /// it is left out and the stream goes on. Before, it ended the
        /// client's connection, and each one after it at the replay.
        #[test]
        fn a_message_that_cannot_be_encoded_does_not_end_the_stream() {
            use std::os::unix::ffi::OsStrExt as _;
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let (mut client, server) = UnixStream::pair().unwrap();
            let gate = Arc::new(crate::daemon::pane::OutputGate::new());
            let writer = spawn_writer(0, rx, server, gate);
            let unencodable =
                DaemonMsg::AgentStatus(Some(crate::core::cli_agent::AgentSessionState {
                    cwd: Some(std::ffi::OsStr::from_bytes(b"/d\xff").into()),
                    ..Default::default()
                }));
            assert!(unencodable.encode(&mut Vec::new()).is_err());
            tx.send(DaemonMsg::Output(b"before".to_vec())).unwrap();
            tx.send(unencodable).unwrap();
            tx.send(DaemonMsg::Output(b"after".to_vec())).unwrap();
            drop(tx);
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"before".to_vec())
            );
            assert_eq!(
                DaemonMsg::read(&mut client).unwrap(),
                DaemonMsg::Output(b"after".to_vec())
            );
            writer.join().unwrap();
        }

        #[test]
        fn a_closed_writer_channel_wakes_the_controller_parked_in_read() {
            let (client, server) = UnixStream::pair().unwrap();
            let mut reader = server.try_clone().expect("clone the read half");
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let writer = spawn_writer(
                0,
                rx,
                server,
                Arc::new(crate::daemon::pane::OutputGate::new()),
            );

            // Exactly where run_stream sits between frames.
            let parked = thread::spawn(move || {
                let mut buf = [0u8; 64];
                std::io::Read::read(&mut reader, &mut buf).ok()
            });

            // A handover: the pane seats a new controller and drops this one's
            // Sender. Nothing else happens — no poll, no timeout.
            drop(tx);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !parked.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(
                parked.is_finished(),
                "a displaced controller must be woken by the writer's shutdown; \
                 if this hangs, run_stream is back to polling for the handover"
            );
            assert_eq!(
                parked.join().unwrap(),
                Some(0),
                "the woken read must report EOF, not a partial frame"
            );
            writer.join().unwrap();
            drop(client);
        }
    }

    /// A pane that prints a kitty graphics query and a numbered tick every
    /// round and never reads its input, in the shared directory the scrollback
    /// tests pin. See [`crate::daemon::pane::a_pane_printing_queries_that_never_reads`].
    #[cfg(unix)]
    fn querying_pane(id: u64) -> Arc<DaemonPane> {
        pin_test_dir();
        crate::daemon::pane::a_pane_printing_queries_that_never_reads(
            id,
            crate::daemon::pane::KITTY_PROBE,
        )
    }

    /// Whether `ready` says yes before `wait` runs out.
    #[cfg(unix)]
    fn holds_within(wait: std::time::Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if ready() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A `SendInput` on a pane that cannot take it is still answered, and
    /// the answer is that its input did not all go in.
    ///
    /// `tty7 send` is a one-shot connection: the client asks once, waits for
    /// one reply, and has no way to say "forget it". Whether the pane took the
    /// bytes or refused them is the answer it needs, so a write that has to
    /// wait for the pane's program to read its input cannot be allowed to hold
    /// the reply open — otherwise the sender sits until the pane dies, and the
    /// one thing it wanted to know (was my input taken?) is the one thing it
    /// never learns. Nor can the answer be a success: most of a 1 MiB input
    /// never reached a program that reads none of it.
    #[cfg(unix)]
    #[test]
    fn a_send_input_is_answered_while_the_pane_cannot_take_it() {
        use std::io::Read as _;
        let id = 90_901;
        let reg = Arc::new(Registry::new());
        let pane = querying_pane(id);
        reg.insert(pane.clone());
        assert!(
            crate::daemon::pane::ring_is_filling(&pane, std::time::Duration::from_secs(10)),
            "PRECONDITION: the pane printed nothing, so it is not a pane waiting to \
             be answered — its program never started, or ended"
        );

        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(30)))
            .unwrap();
        // Not joined: a reply that never comes parks this thread on the write,
        // and the test's answer is in what the client was told, not here.
        {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let _ = handle_conn(server, reg);
            });
        }
        ClientMsg::SendInput {
            pane_id: id,
            bytes: vec![b'x'; crate::daemon::pane::FLOOD],
        }
        .encode(&mut client)
        .unwrap();
        let reply = DaemonMsg::read(&mut client);
        // Let go of the write the pane could not take before judging it.
        pane.kill();

        let flood = crate::daemon::pane::FLOOD;
        match reply {
            Ok(DaemonMsg::Error(m))
                if m.contains("writing its input failed")
                    && m.contains(&format!("of {flood} bytes went in"))
                    && m.contains("were dropped") => {}
            Ok(DaemonMsg::InputAck { .. }) => panic!(
                "SendInput of {flood} bytes to a pane that reads none of its input was \
                 acknowledged as written"
            ),
            Ok(other) => panic!(
                "SendInput of {flood} bytes to a pane that reads none of its input was \
                 answered with {other:?}, not with how much went in and that the rest \
                 was dropped"
            ),
            Err(e) => panic!(
                "SendInput of {flood} bytes to a pane that is not reading its input went \
                 unanswered within 30s ({e}); the client is still waiting on a reply, \
                 and cannot tell its input was refused from the pane having stopped"
            ),
        }
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest);
    }

    /// A controller's own connection still does the messages behind an input
    /// the pane has not taken.
    ///
    /// Everything one client does to a pane rides a single connection, in the
    /// order it sent it: input, then a resize, then a detach, then a close. So
    /// an input the pane cannot take yet must not put the rest of that
    /// connection to sleep — a client watching its pane stop producing output
    /// is exactly the client that needs `Kill` to be done, and it has no other
    /// way to stop a pane that has stopped reading.
    #[cfg(unix)]
    #[test]
    fn a_controller_closes_its_pane_while_a_large_input_waits() {
        let id = 90_902;
        let reg = Arc::new(Registry::new());
        let pane = querying_pane(id);
        let shell = pane.shell_pid_for_test().expect("a shell pid");
        reg.insert(pane.clone());

        let (mut client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        {
            let reg = reg.clone();
            std::thread::spawn(move || {
                let _ = handle_conn(server, reg);
            });
        }
        ClientMsg::Attach {
            pane_id: id,
            size: crate::daemon::protocol::WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 17,
            },
            allow_remote_clipboard_write: false,
        }
        .encode(&mut client)
        .unwrap();
        DaemonMsg::read(&mut client).expect("the replay's first frame");
        assert!(
            pane.alive() && process_running(shell),
            "PRECONDITION: the pane its controller attached to is not running"
        );

        // Both messages from a thread that does not care whether the daemon is
        // still reading the socket: a client whose pane stopped being served
        // could otherwise be stuck in the write of the very input to be judged.
        {
            let mut wire = client.try_clone().unwrap();
            std::thread::spawn(move || {
                ClientMsg::Input(vec![b'x'; crate::daemon::pane::FLOOD])
                    .encode(&mut wire)
                    .ok();
                ClientMsg::Kill { pane_id: id }.encode(&mut wire).ok();
            });
        }

        // The pane's own program going away is the end of a pane. The registry
        // losing its entry is not: a connection ending for any reason at all
        // lets go of one pane's row without closing the pane.
        let closing = holds_within(std::time::Duration::from_secs(10), || {
            !process_running(shell)
        });
        pane.kill();

        assert!(
            closing,
            "the pane outlived the Kill its own controller sent right behind an input it \
             could not take: the connection serves one message at a time, and the input \
             ahead of the Kill never finished, so the client could not close the pane it \
             had just watched stop producing output"
        );
        await_not_running(shell);
    }
}
