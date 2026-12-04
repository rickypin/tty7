use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use crate::daemon::pane::DaemonPane;
use crate::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion, LeaseRequest, RemoteKind};
use crate::daemon::ssh::SshConnection;
use crate::daemon::transport::{self, Stream};

/// The daemon's panes, by id.
///
/// The lock on the map guards the map and nothing else: under it, one
/// `HashMap` call on a `u64` key or an `Arc` value at a time, and never a
/// call into a pane. A pane's own locks can be poisoned, its methods can
/// panic and its `/proc` reads can be slow; none of that runs while every
/// other connection waits for the map, and none of it can leave the map
/// half-changed. So a panic that does happen under the lock (an allocation
/// failing) has left the map whole, and [`Registry::map`] reads it through
/// the poison rather than passing the panic on to every caller after it.
struct Registry {
    panes: Mutex<HashMap<u64, Arc<DaemonPane>>>,
    next_id: AtomicU64,
}

impl Registry {
    fn new() -> Self {
        Self {
            panes: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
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
        // the last `Arc` of a pane runs its `Drop`.
        let replaced = self.map().insert(pane.id, pane);
        drop(replaced);
    }

    fn get(&self, id: u64) -> Option<Arc<DaemonPane>> {
        self.map().get(&id).cloned()
    }

    fn remove(&self, id: u64) -> Option<Arc<DaemonPane>> {
        self.map().remove(&id)
    }

    fn drain_and_kill(&self) {
        let panes: Vec<Arc<DaemonPane>> = self.map().drain().map(|(_, p)| p).collect();
        for pane in panes {
            each_pane(&pane, "kill", |pane| pane.kill());
        }
    }

    fn all(&self) -> Vec<Arc<DaemonPane>> {
        let mut panes: Vec<_> = self.map().values().cloned().collect();
        panes.sort_by_key(|p| p.id);
        panes
    }

    fn len(&self) -> usize {
        self.map().len()
    }

    /// [`Self::all`] but the broken panes ([`DaemonPane::is_broken`]): the
    /// ones the loops over every pane do their work on. A broken pane's
    /// state cannot be read, and asking it to would only panic again on
    /// every pass.
    fn working(&self) -> Vec<Arc<DaemonPane>> {
        let mut panes = self.all();
        panes.retain(|pane| !pane.is_broken());
        panes
    }

    /// What every pane says about itself, asked of each outside the map's
    /// lock. A broken pane ([`DaemonPane::is_broken`]) is listed as not
    /// running, with nothing else it would have to read its state for.
    fn list(&self) -> Vec<crate::daemon::protocol::PaneInfo> {
        self.all()
            .iter()
            .map(|pane| {
                if pane.is_broken() {
                    return pane.broken_info();
                }
                each_pane(pane, "describe", |pane| pane.info())
                    .unwrap_or_else(|| pane.broken_info())
            })
            .collect()
    }
}

/// The answer to a client that asks to attach to, or watch, a broken pane
/// ([`DaemonPane::is_broken`]): its screen and input go through the state a
/// panic has poisoned, so there is nothing to stream. It can still be closed.
fn refuse_broken(mut w: impl std::io::Write, pane_id: u64) -> anyhow::Result<()> {
    DaemonMsg::Error(format!(
        "pane {pane_id} is broken: a panic poisoned a lock it needs; it can only be closed"
    ))
    .encode(&mut w)?;
    Ok(())
}

/// `work` on `pane`, with a panic in it kept to that pane: logged, and
/// `None`. For the work done on every pane in turn (snapshots, sweeps, the
/// shutdown's last writes), where one broken pane — a lock poisoned by a
/// panic in a thread of its own — would otherwise end the loop for every
/// pane after it, and the thread running it.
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

    /// Nothing for a broken pane ([`DaemonPane::is_broken`]): its process
    /// list comes with context read from its state, and asking would only
    /// panic again, and write another crash report, on every request.
    fn pane_procs(&self, pane_id: u64) -> crate::daemon::protocol::PaneProcs {
        self.get(pane_id)
            .filter(|p| !p.is_broken())
            .and_then(|p| each_pane(&p, "list processes", |p| p.procs()))
            .unwrap_or_default()
    }

    fn hibernate_pane(&self, pane_id: u64) {
        hibernate_pane(self, pane_id);
    }

    fn close_pane(&self, pane_id: u64) {
        kill_pane(self, pane_id);
    }

    /// The working panes' ([`Registry::working`]): a broken one cannot read
    /// its agent, and would panic on every request that asks.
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
fn codex_report_pane(
    registry: &Registry,
    named: u64,
    body: &str,
) -> Option<(Arc<DaemonPane>, crate::core::cli_agent::AgentEvent)> {
    let event = crate::core::cli_agent::parse_agent_event_body(body.as_bytes())?;
    use crate::core::cli_agent::CLIAgent;
    let agent = event
        .agent
        .filter(|a| matches!(a, CLIAgent::Codex | CLIAgent::Jcode))?;
    let every = registry.all();
    let asked = every.len();
    let panes: Vec<_> = every
        .into_iter()
        .filter(|pane| !pane.is_broken())
        .filter_map(|pane| {
            let candidate =
                each_pane(&pane, "match a hook's report", |p| p.codex_candidate(agent))?;
            Some((pane, candidate))
        })
        .collect();
    let candidates: Vec<_> = panes.iter().map(|(_, c)| c.clone()).collect();
    let target = codex_target(
        &candidates,
        candidates.len() == asked,
        named,
        event.session_id.as_deref(),
        event.cwd.as_deref(),
        event.source.as_deref() == Some("clear"),
    )?;
    let (pane, _) = panes.into_iter().find(|(p, _)| p.id == target)?;
    Some((pane, event))
}

/// [`crate::daemon::pane::codex_report_target`], when `complete` says every
/// pane gave a candidate. When one did not (a broken pane, or one that broke
/// as it was asked), the report can be that pane's, and the inference would
/// hand it to whichever pane is left that looks like it: only a match on the
/// session id says whose it is. Anything else is left to the pane the hook
/// named, which takes it only from a process running under it.
fn codex_target(
    candidates: &[crate::daemon::pane::CodexCandidate],
    complete: bool,
    named: u64,
    session: Option<&str>,
    cwd: Option<&std::path::Path>,
    cleared: bool,
) -> Option<u64> {
    let target =
        crate::daemon::pane::codex_report_target(candidates, named, session, cwd, cleared)?;
    let by_session = session.is_some()
        && candidates
            .iter()
            .any(|c| c.pane == target && c.runs_codex && c.session.as_deref() == session);
    (complete || by_session).then_some(target)
}

fn spawn_agent_stale_sweep(registry: Arc<Registry>) {
    let spawned = std::thread::Builder::new()
        .name("tty7-agent-stale".into())
        .spawn(move || {
            loop {
                std::thread::sleep(AGENT_STALE_SWEEP_INTERVAL);
                for pane in registry.working() {
                    each_pane(&pane, "expire its agent's turn", |p| p.expire_stale_agent());
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the agent status sweep: {e}");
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
                let orphans: std::collections::HashSet<u64> = registry
                    .list()
                    .into_iter()
                    .filter(|p| p.alive && !referenced.contains(&p.pane_id))
                    .map(|p| p.pane_id)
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

/// Pane ids that something can still ask to see again: every pane a workspace
/// tree names, plus every pane this daemon is running.
///
/// The registry half matters for a pane spawned since the tree was last
/// written — without it a sweep landing in that window would delete the
/// snapshot of a pane that is very much alive, and the writer would put it
/// back seconds later.
fn restorable_pane_ids(registry: &Registry) -> std::collections::HashSet<u64> {
    // Every pane, a broken one too: its last stored screen is still the
    // one to restore.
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
fn spawn_snapshot_keeper(registry: Arc<Registry>) {
    let spawned = std::thread::Builder::new()
        .name("tty7-scrollback".into())
        .spawn(move || {
            let mut marks: HashMap<u64, u64> = HashMap::new();
            loop {
                std::thread::sleep(crate::daemon::scrollback::SNAPSHOT_INTERVAL);
                for pane in registry.working() {
                    each_pane(&pane, "save its screen", |pane| {
                        if marks.get(&pane.id) == Some(&pane.scrollback_mark()) {
                            return;
                        }
                        let (segments, title, mark) = pane.scrollback_snapshot();
                        crate::daemon::scrollback::save(pane.id, &segments, title.as_deref());
                        marks.insert(pane.id, mark);
                    });
                }
                // Before the sweep, so a closed tab that has aged out takes its
                // screens with it on this pass rather than the next.
                if let Some(store) = crate::core::machine::observed_store() {
                    let now = crate::core::machine::unix_now();
                    for pane in store.expire_closed_tabs(now) {
                        kill_pane(&registry, pane);
                    }
                }
                let restorable = restorable_pane_ids(&registry);
                crate::daemon::scrollback::sweep(&restorable);
                crate::daemon::history::sweep(&restorable);
                marks.retain(|id, _| registry.get(*id).is_some());
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the scrollback writer: {e}");
    }
}

/// Write every pane's screen one last time, on the way out of a shutdown this
/// process was told about.
///
/// The periodic writer covers the deaths nobody gets to prepare for; this
/// covers the ones we do, and makes the copy exact rather than up to
/// [`SNAPSHOT_INTERVAL`](crate::daemon::scrollback::SNAPSHOT_INTERVAL) stale.
///
/// A broken pane is left out: its state cannot be read, and the screen it
/// last stored stays on disk to be restored from.
fn store_scrollback_now(registry: &Registry) {
    for pane in registry.working() {
        each_pane(&pane, "save its screen", |pane| {
            let (segments, title, _) = pane.scrollback_snapshot();
            crate::daemon::scrollback::save(pane.id, &segments, title.as_deref());
        });
    }
}

/// Turn a client's restore request into the screen its new pane opens with.
///
/// The snapshot is dropped as it is handed out. It has been folded into a live
/// pane's ring, which is where it will be persisted from now on — under that
/// pane's own id — and a copy left behind could only ever be used to restore
/// the same screen into a second pane.
fn restored_screen(
    request: crate::daemon::protocol::RestoreFrom,
) -> Option<crate::daemon::pane::Restore> {
    let (segments, title) = crate::daemon::scrollback::load(request.pane_id)?;
    // Dropped either way — this is the one request that will ever be made about
    // this pane, so nothing is served by keeping the file past it. What the
    // emptiness check decides is whether a *restore* happened, not whether the
    // file stays: a snapshot holding nothing is not a screen to hand over, but
    // it is still a file nobody will read again.
    crate::daemon::scrollback::forget(request.pane_id);
    if segments.is_empty() {
        return None;
    }
    log::info!(
        "pane {} is gone; its last screen is restored into a fresh pane",
        request.pane_id
    );
    Some(crate::daemon::pane::Restore {
        segments,
        banner: request.banner,
        title,
    })
}

/// Close a pane for good: stop it, drop it from the registry, and drop the copy
/// of its screen.
///
/// A stored screen exists so a pane can survive a death nobody chose. A pane
/// the user closed is not that; keeping its output on disk afterwards would
/// only be a way for it to turn up in some later restore.
fn kill_pane(registry: &Registry, pane_id: u64) {
    if let Some(pane) = registry.remove(pane_id) {
        pane.kill();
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
    // A broken pane's screen cannot be read; the one it last stored is kept.
    if !pane.is_broken()
        && let Some((segments, title, _)) =
            each_pane(&pane, "save its screen", |p| p.scrollback_snapshot())
    {
        crate::daemon::scrollback::save(pane_id, &segments, title.as_deref());
    }
    pane.kill();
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
    log::info!("daemon starting; version={}", env!("CARGO_PKG_VERSION"));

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
    let _seat = match crate::daemon::singleton::claim() {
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

    // A broken pane ([`DaemonPane::is_broken`]) cannot be carried: its
    // state, which the carry is made of, cannot be read. It would be lost,
    // and a handoff promises the sessions it can keep, so the handoff is
    // refused instead, before anything is taken or closed. A pane that
    // breaks after this look is caught by `take_stock`, which looks at every
    // pane again before any is closed.
    if let Some(pane) = registry.all().into_iter().find(|p| p.is_broken()) {
        return anyhow::anyhow!(
            "cannot hand off now: pane {} is broken (a panic poisoned a lock it needs) and \
             could not be carried; close it, or restart with --hard",
            pane.id
        );
    }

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

    // Held until `take_over` returns: a carry is the number of the pane's
    // pty descriptor, and the pane's own `Arc` is what keeps that
    // descriptor open. A pane whose shell ends meanwhile is removed from
    // the registry; without this, its descriptor would close and its number
    // could go to another pty before the exec.
    let panes = registry.all();
    let (carried, staying) = match take_stock(&panes) {
        Ok(stock) => stock,
        Err(e) => return e,
    };
    for id in staying {
        // A native-SSH pane's session is cipher state in this process's
        // memory; the socket would cross and nothing able to speak on it
        // would. Hanging it up here means the far end sees a close rather
        // than a connection that has stopped answering.
        log::info!("pane {id} cannot cross a handoff; closing it");
        kill_pane(registry, id);
    }

    // The tree is what the window rebuilds itself from when it reconnects, and
    // the reconnect happens milliseconds from now.
    if let Some(store) = crate::core::machine::observed_store() {
        store.flush();
    }

    // The new image cannot reap a child it did not start; it starts its own.
    crate::daemon::mobile::stop_for_handoff();

    let failed = crate::daemon::handoff::take_over(
        exe,
        carried,
        registry.alloc_id(),
        crate::daemon::singleton::held_fd(),
    );
    drop(panes);
    // Still this program: the exec did not happen, so this daemon goes on
    // serving, and so does its gateway.
    crate::daemon::mobile::handoff_failed();
    failed
}

/// What a handoff carries of `panes`, and which of them cannot cross and
/// are to be closed. Nothing is closed here. A pane that is broken, or
/// breaks, by the time every pane has been looked at refuses the handoff:
/// the carry reads a pane's pty and state but not its input, so each pane is
/// looked at once more after the last carry, and before the first close.
#[cfg(unix)]
fn take_stock(
    panes: &[Arc<DaemonPane>],
) -> Result<(Vec<crate::daemon::pane::Carried>, Vec<u64>), anyhow::Error> {
    let mut carried = Vec::new();
    let mut staying = Vec::new();
    for pane in panes {
        match each_pane(pane, "carry", |p| p.carry()) {
            Some(Some(c)) => carried.push(c),
            Some(None) if !pane.is_broken() => staying.push(pane.id),
            _ => {
                return Err(anyhow::anyhow!(
                    "cannot hand off now: pane {} broke as it was being carried",
                    pane.id
                ));
            }
        }
    }
    if let Some(pane) = panes.iter().find(|p| p.is_broken()) {
        return Err(anyhow::anyhow!(
            "cannot hand off now: pane {} broke as the handoff took stock of it",
            pane.id
        ));
    }
    Ok((carried, staying))
}

#[cfg(not(unix))]
fn hand_over(_registry: &Registry, _exe: &std::path::Path) -> anyhow::Error {
    anyhow::anyhow!(
        "this platform has no way to replace a running program while keeping its \
         open consoles, so the daemon has to be stopped and started"
    )
}

/// `restore`, unless the pane it names is a broken one still here
/// ([`DaemonPane::is_broken`]). That pane is listed as not running, which a
/// window takes for gone, but its shell may well be running: its stored
/// screen and its history stay its own, and are not handed to a new pane.
fn restorable(
    registry: &Registry,
    restore: Option<crate::daemon::protocol::RestoreFrom>,
) -> Option<crate::daemon::protocol::RestoreFrom> {
    let restore = restore?;
    if registry
        .get(restore.pane_id)
        .is_some_and(|pane| pane.is_broken())
    {
        log::warn!(
            "pane {} is broken but still here; the new pane does not take its screen",
            restore.pane_id
        );
        return None;
    }
    Some(restore)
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
            crate::host::server::Services::with_machine(machine)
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
        // A broken pane reads as not running, as `list` says it is: its
        // `info` would panic, here inside a request to the store.
        store.set_liveness_probe(Arc::new(move |id| {
            probe
                .get(id)
                .is_some_and(|pane| !pane.is_broken() && pane.info().alive)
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
    match first {
        ClientMsg::Spawn {
            cwd,
            size,
            shell,
            owner,
            workspace,
            restore,
            allow_remote_clipboard_write,
        } => {
            let id = registry.alloc_id();
            let restore = restorable(&registry, restore);
            if let Some(dead) = restore.as_ref().map(|r| r.pane_id) {
                // Before the spawn, because the spawn is what hands the shell
                // the name of its history file — and this is what puts the
                // predecessor's commands behind that name.
                crate::daemon::history::carry(dead, id);
            }
            let predecessor = restore.as_ref().map(|r| r.pane_id);
            let restore = restore.and_then(restored_screen);
            log::info!(
                "pane {id} spawn requested; restore_from={predecessor:?} screen_restored={}",
                restore.is_some()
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
            registry.insert(pane.clone());

            {
                let mut w = &write_stream;
                DaemonMsg::Spawned { pane_id: id }.encode(&mut w)?;
            }
            stream_pane(
                pane,
                id,
                read_stream,
                write_stream,
                registry,
                allow_remote_clipboard_write,
            )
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
            registry.insert(pane.clone());
            {
                let mut w = &write_stream;
                DaemonMsg::Spawned { pane_id: id }.encode(&mut w)?;
            }
            stream_pane(
                pane,
                id,
                read_stream,
                write_stream,
                registry,
                allow_remote_clipboard_write,
            )
        }

        ClientMsg::Attach {
            pane_id,
            size: _,
            allow_remote_clipboard_write,
        } => match registry.get(pane_id) {
            Some(pane) if pane.is_broken() => refuse_broken(write_stream, pane_id),
            Some(pane) => stream_pane_with_attach(
                pane,
                pane_id,
                read_stream,
                write_stream,
                registry,
                allow_remote_clipboard_write,
            ),
            None => {
                let mut w = write_stream;
                DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut w)?;
                Ok(())
            }
        },

        // The size is accepted but deliberately not applied: an observer is
        // read-only, and resizing the pty for it would reflow the grid under
        // the controller. The replay tells the observer the pane's real size;
        // the field stays on the wire so a future observer-side viewport does
        // not need another message kind.
        ClientMsg::Observe { pane_id, size: _ } => match registry.get(pane_id) {
            Some(pane) if pane.is_broken() => refuse_broken(write_stream, pane_id),
            Some(pane) => stream_observer(pane, read_stream, write_stream),
            None => {
                let mut w = write_stream;
                DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut w)?;
                Ok(())
            }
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
            // Its remote context is kept in its state.
            if pane.is_broken() {
                return refuse_broken(w, req.pane_id);
            }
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
            let procs = crate::host::server::PaneDirectory::pane_procs(&*registry, pane_id);
            DaemonMsg::Procs(procs).encode(&mut w)?;
            Ok(())
        }

        ClientMsg::SendInput { pane_id, bytes } => {
            let mut w = write_stream;
            match registry.get(pane_id) {
                Some(pane) if !pane.is_broken() && pane.alive() => match pane.write_input(&bytes) {
                    Ok(()) => DaemonMsg::InputAck { pane_id }.encode(&mut w)?,
                    Err(e) => DaemonMsg::Error(format!("pane {pane_id}: input not written: {e}"))
                        .encode(&mut w)?,
                },
                Some(_) => {
                    DaemonMsg::Error(format!("pane {pane_id} is not running")).encode(&mut w)?
                }
                None => DaemonMsg::Error(format!("no such pane {pane_id}")).encode(&mut w)?,
            }
            Ok(())
        }

        ClientMsg::AgentEvent {
            pane_id,
            pid,
            event,
        } => {
            let mut w = write_stream;
            let applied = match codex_report_pane(&registry, pane_id, &event) {
                Some((pane, parsed)) => pane.apply_reported_agent_event(parsed),
                None => match registry.get(pane_id) {
                    Some(pane) if pane.is_broken() => Err(format!(
                        "pane {pane_id} is broken: a panic poisoned a lock it needs"
                    )),
                    Some(pane) => pane.report_agent_event(pid, &event),
                    None => Err(format!("no such pane {pane_id}")),
                },
            };
            match applied {
                Ok(()) => DaemonMsg::InputAck { pane_id }.encode(&mut w)?,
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

fn forward_pane_connection(
    registry: &Registry,
    pane_id: u64,
) -> Result<Arc<SshConnection>, String> {
    let pane = registry
        .get(pane_id)
        .ok_or_else(|| format!("no such pane {pane_id}"))?;
    // A broken pane takes on nothing new. Switching a forward off, and
    // removing one, still work: neither asks for the connection.
    if pane.is_broken() {
        return Err(format!(
            "pane {pane_id} is broken: a panic poisoned a lock it needs; it can only be closed"
        ));
    }
    pane.ssh_connection()
        .ok_or_else(|| "pane is not a ready native-ssh session".to_string())
}

fn stream_pane_with_attach(
    pane: Arc<DaemonPane>,
    id: u64,
    read_stream: Stream,
    write_stream: Stream,
    registry: Arc<Registry>,
    allow_remote_clipboard_write: bool,
) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<DaemonMsg>();
    let epoch = pane.attach_with_permissions(tx, allow_remote_clipboard_write);
    run_stream(pane, id, epoch, rx, read_stream, write_stream, registry)
}

fn stream_pane(
    pane: Arc<DaemonPane>,
    id: u64,
    read_stream: Stream,
    write_stream: Stream,
    registry: Arc<Registry>,
    allow_remote_clipboard_write: bool,
) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<DaemonMsg>();
    let epoch = pane.attach_with_permissions(tx, allow_remote_clipboard_write);
    run_stream(pane, id, epoch, rx, read_stream, write_stream, registry)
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
    let observer_id = pane.observe(tx, gate.clone());
    let writer = spawn_writer(rx, write_stream, gate);

    observe_loop(
        &mut read_stream,
        |msg| !pane.is_broken() && pane.tell_observer(observer_id, msg),
        |request| {
            if !pane.is_broken() {
                pane.observer_lease(observer_id, request)
            }
        },
    );

    if pane.is_broken() {
        // See `run_stream`: the sender is in the poisoned state.
        let _ = read_stream.shutdown(std::net::Shutdown::Both);
        drop(writer);
        return Ok(());
    }
    pane.unobserve(observer_id);
    let _ = writer.join();
    Ok(())
}

fn observe_loop<R: std::io::Read>(
    read_stream: &mut R,
    mut refuse: impl FnMut(DaemonMsg) -> bool,
    mut lease: impl FnMut(LeaseRequest),
) {
    loop {
        match ClientMsg::read(read_stream) {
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
    epoch: u64,
    rx: Receiver<DaemonMsg>,
    mut read_stream: Stream,
    write_stream: Stream,
    registry: Arc<Registry>,
) -> anyhow::Result<()> {
    use std::io::Read as _;

    // Blocking reads: when this controller is displaced its writer's channel
    // closes, and the writer shuts our read side down on its way out (see
    // spawn_writer), so the read below returns instead of hanging.
    let writer = spawn_writer(rx, write_stream, pane.gate());

    let mut killed = false;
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
            // A broken pane takes nothing more from this connection, and the
            // checks below would panic on its state. A kill or a detach is
            // still done.
            if pane.is_broken() && !matches!(msg, ClientMsg::Kill { .. } | ClientMsg::Detach) {
                log::warn!("pane {} is broken; closing its connection", pane.id);
                break 'conn;
            }
            match msg {
                ClientMsg::Input(bytes) => {
                    if !pane.controls(epoch) {
                        break 'conn;
                    }
                    if let Err(e) = pane.write_input(&bytes) {
                        // A broken pane takes nothing from here on; anything
                        // else (a shell that has just exited) shows up through
                        // the reader as the pane ending.
                        if pane.is_broken() {
                            log::warn!("pane {}: {e}; closing its connection", pane.id);
                            break 'conn;
                        }
                        log::debug!("pane {}: input not written: {e}", pane.id);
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

    if pane.is_broken() {
        // `controls` and `detach` read the pane's state, and a panic has
        // poisoned it. This connection's sender is in there too, so the
        // writer would wait on its channel for good, holding the socket open
        // and the client with it. The connection is hung up from here
        // instead: the client reads its end, and the writer goes when the
        // pane does.
        let _ = read_stream.shutdown(std::net::Shutdown::Both);
        drop(writer);
        if killed {
            kill_pane(&registry, id);
        }
        return Ok(());
    }

    // Asked after the loop, before detach clears the seat: whoever no longer
    // holds the epoch was preempted rather than having hung up on their own.
    let displaced = !pane.controls(epoch);
    let reclaimable = pane.detach(epoch);
    if displaced {
        let _ = read_stream.shutdown(std::net::Shutdown::Both);
    }
    let _ = writer.join();

    if killed {
        kill_pane(&registry, id);
    } else if reclaimable {
        registry.remove(id);
    }
    Ok(())
}

const OUTPUT_COALESCE_CAP: usize = 256 * 1024;

pub(crate) fn spawn_writer(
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
                let write_ok = msg.encode(&mut write_stream).is_ok();
                if drained > 0 {
                    gate.sub(drained);
                }
                if !write_ok {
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

    /// A `cat` pane for the tests of broken panes, in the shared directory
    /// the scrollback tests pin.
    #[cfg(unix)]
    fn cat_pane(id: u64) -> Arc<DaemonPane> {
        let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::core::config::set_config_dir(dir);
        DaemonPane::spawn(
            id,
            Some(std::path::PathBuf::from("/")),
            crate::daemon::protocol::WinSize {
                cols: 80,
                rows: 24,
                cell_w: 8,
                cell_h: 17,
            },
            Some(crate::daemon::protocol::ShellSpec {
                program: "sh".into(),
                args: vec!["-c".into(), "exec cat".into()],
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

    /// Waits up to five seconds for `pid` to be gone, or a zombie nobody has
    /// reaped yet: either way not running.
    #[cfg(unix)]
    fn await_not_running(pid: u32) {
        let running = |pid: u32| {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        };
        // An empty answer reads as gone: `ps` must give one for a process
        // that is running, or the wait below proves nothing.
        assert!(
            running(std::process::id()),
            "ps -o stat= -p does not see this process"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while running(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "process {pid} outlived the close"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A pane whose lock a panic poisoned is kept to itself. Before, the
    /// first loop over every pane that reached it panicked with the
    /// registry's lock held, and every connection after that found the lock
    /// poisoned: one pane's panic took the whole daemon's panes with it.
    /// Now the other pane is listed, written to, saved and closed as
    /// usual; the broken one is listed as not running, refuses input, is
    /// left out of the snapshot and stays restorable from its last one;
    /// a handoff, which could not carry it, is refused with every pane
    /// still there; and closing everything still ends both shells.
    #[cfg(unix)]
    #[test]
    fn a_broken_pane_is_kept_to_itself() {
        use crate::host::server::PaneDirectory as _;

        let spawn = cat_pane;
        let (broken_id, working_id) = (90_201, 90_202);
        crate::daemon::scrollback::forget(broken_id);
        crate::daemon::scrollback::forget(working_id);
        let reg = Arc::new(Registry::new());
        let broken = spawn(broken_id);
        let working = spawn(working_id);
        let shells: Vec<u32> = [&broken, &working]
            .iter()
            .map(|p| p.shell_pid_for_test().expect("a shell pid"))
            .collect();
        reg.insert(broken.clone());
        reg.insert(working.clone());
        broken.break_for_test();

        let listed = reg.list();
        assert_eq!(
            listed
                .iter()
                .map(|p| (p.pane_id, p.alive))
                .collect::<Vec<_>>(),
            vec![(broken_id, false), (working_id, true)],
            "both listed, the broken one as not running"
        );

        assert!(broken.write_input(b"lost\n").is_err());
        working
            .write_input(b"kept\n")
            .expect("the other pane still takes input");

        assert!(reg.agent_states().iter().all(|s| s.pane_id != broken_id));
        assert_eq!(
            reg.pane_procs(broken_id),
            Default::default(),
            "nothing to say about a broken pane's processes"
        );
        let _ = reg.pane_procs(working_id);
        let codex = r#"{"v":1,"agent":"codex","event":"prompt-submit","session_id":"s-1"}"#;
        assert!(
            codex_report_pane(&reg, broken_id, codex).is_none_or(|(p, _)| p.id != broken_id),
            "a hook's report is never matched to a broken pane"
        );

        // The same asked over the wire, one connection per request as a
        // client makes them. The connection's thread must come back without
        // a panic, and with an answer.
        let ask = |msg: ClientMsg| -> Option<DaemonMsg> {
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
            msg.encode(&mut client).unwrap();
            let reply = DaemonMsg::read(&mut client).ok();
            drop(client);
            served
                .join()
                .expect("the connection's thread came back without a panic");
            reply
        };
        let refused = |what: &str, reply: Option<DaemonMsg>| match reply {
            Some(DaemonMsg::Error(m)) if m.contains(&format!("pane {broken_id}")) => {}
            other => panic!("{what}: expected an error naming pane {broken_id}, got {other:?}"),
        };
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        refused(
            "attach",
            ask(ClientMsg::Attach {
                pane_id: broken_id,
                size,
                allow_remote_clipboard_write: false,
            }),
        );
        refused(
            "observe",
            ask(ClientMsg::Observe {
                pane_id: broken_id,
                size,
            }),
        );
        refused(
            "input",
            ask(ClientMsg::SendInput {
                pane_id: broken_id,
                bytes: b"lost\n".to_vec(),
            }),
        );
        refused(
            "an agent's report",
            ask(ClientMsg::AgentEvent {
                pane_id: broken_id,
                pid: std::process::id(),
                event: r#"{"v":1,"agent":"claude","event":"prompt-submit","session_id":"s-1"}"#
                    .into(),
            }),
        );
        refused(
            "a forward",
            ask(ClientMsg::EnsureLoopbackForward(
                crate::daemon::protocol::LoopbackForwardRequest {
                    pane_id: broken_id,
                    remote_host: "127.0.0.1".into(),
                    remote_port: 1,
                },
            )),
        );
        let rule = crate::daemon::protocol::SshForwardRule {
            kind: crate::daemon::protocol::SshForwardKind::Local,
            bind_host: "127.0.0.1".into(),
            bind_port: 1,
            target_host: "127.0.0.1".into(),
            target_port: 1,
            description: None,
            enabled: true,
        };
        refused(
            "a new forward",
            ask(ClientMsg::AddForward {
                pane_id: broken_id,
                rule,
            }),
        );
        refused(
            "switching a forward on",
            ask(ClientMsg::SetForwardEnabled {
                pane_id: broken_id,
                forward_id: 1,
                enabled: true,
            }),
        );
        match ask(ClientMsg::SetForwardEnabled {
            pane_id: broken_id,
            forward_id: 1,
            enabled: false,
        }) {
            Some(DaemonMsg::Error(m)) if m.contains("is broken") => {
                panic!("switching a forward off is not refused: {m}")
            }
            Some(_) => {}
            None => panic!("switching a forward off got no answer"),
        }
        assert_eq!(
            ask(ClientMsg::QueryProcs { pane_id: broken_id }),
            Some(DaemonMsg::Procs(Default::default()))
        );
        let from = |pane_id| {
            Some(crate::daemon::protocol::RestoreFrom {
                pane_id,
                banner: None,
            })
        };
        assert!(
            restorable(&reg, from(broken_id)).is_none(),
            "a broken pane still here keeps its screen and its history"
        );
        assert_eq!(
            restorable(&reg, from(4_242_424)).map(|r| r.pane_id),
            Some(4_242_424),
            "a pane that is gone is restored from"
        );
        assert_eq!(
            ask(ClientMsg::SendInput {
                pane_id: working_id,
                bytes: b"kept\n".to_vec(),
            }),
            Some(DaemonMsg::InputAck {
                pane_id: working_id
            }),
            "the other pane's input is taken"
        );
        match ask(ClientMsg::List) {
            Some(DaemonMsg::PaneList(panes)) => assert_eq!(
                panes
                    .iter()
                    .map(|p| (p.pane_id, p.alive))
                    .collect::<Vec<_>>(),
                vec![(broken_id, false), (working_id, true)]
            ),
            other => panic!("expected the pane list, got {other:?}"),
        }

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

        // `false`, not this test binary: were the refusal to fail and the
        // exec to happen, the process would end with a failure, not carry on.
        let exe = ["/usr/bin/false", "/bin/false"]
            .into_iter()
            .map(std::path::Path::new)
            .find(|p| p.exists())
            .expect("a false(1)");
        let refused = hand_over(&reg, exe).to_string();
        assert!(
            refused.contains(&format!("pane {broken_id} is broken")),
            "{refused}"
        );
        assert_eq!(reg.len(), 2, "a refused handoff closes nothing");
        assert!(working.alive(), "and the working pane still runs");

        reg.drain_and_kill();
        assert_eq!(reg.len(), 0);
        for shell in shells {
            await_not_running(shell);
        }
        crate::daemon::scrollback::forget(working_id);
    }

    /// With a pane that could not be asked, a Codex hook's report goes to a
    /// pane only by its session id: inferred, it would land on whichever
    /// pane is left that looks like the reporter.
    #[test]
    fn a_hooks_report_is_inferred_only_with_every_pane_asked() {
        let candidates = [crate::daemon::pane::CodexCandidate {
            pane: 2,
            runs_codex: true,
            cwd: None,
            session: Some("b".into()),
        }];
        assert_eq!(
            codex_target(&candidates, true, 1, Some("a"), None, false),
            Some(2),
            "every pane asked: the only Codex pane is the one, as before"
        );
        assert_eq!(
            codex_target(&candidates, false, 1, Some("a"), None, false),
            None,
            "pane 1 could not be asked, and the report may be its own"
        );
        assert_eq!(codex_target(&candidates, false, 1, None, None, false), None);
        assert_eq!(
            codex_target(&candidates, false, 1, Some("b"), None, false),
            Some(2),
            "pane 2's session still finds pane 2"
        );
    }

    /// A pane that breaks after its carry, in its input lock, which the
    /// carry does not read, still refuses the handoff before anything is
    /// closed.
    #[cfg(unix)]
    #[test]
    fn a_pane_that_breaks_after_its_carry_refuses_the_handoff() {
        let (healthy, breaking) = (cat_pane(90_211), cat_pane(90_212));
        let (carried, staying) =
            take_stock(std::slice::from_ref(&healthy)).expect("a working pane");
        assert_eq!((carried.len(), staying.len()), (1, 0));

        breaking.break_input_for_test();
        assert!(
            breaking.carry().is_some(),
            "the carry does not read a pane's input"
        );
        let refused = take_stock(&[healthy.clone(), breaking.clone()])
            .err()
            .expect("refused");
        assert!(refused.to_string().contains("pane 90212"), "{refused}");
        healthy.kill();
        breaking.kill();
    }

    /// A client attached to, or watching, a pane that breaks is let go at
    /// its next message: it reads the end of its stream, and the
    /// connection's thread comes back without a panic. A kill it sends for
    /// that pane is still carried out.
    #[cfg(unix)]
    #[test]
    fn a_client_of_a_pane_that_breaks_is_let_go() {
        let reg = Arc::new(Registry::new());
        let (watched_id, closed_id) = (90_221, 90_222);
        let watched = cat_pane(watched_id);
        let closed = cat_pane(closed_id);
        let closed_shell = closed.shell_pid_for_test().expect("a shell pid");
        reg.insert(watched.clone());
        reg.insert(closed.clone());
        let size = crate::daemon::protocol::WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        };
        let open = |msg: ClientMsg| {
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
            msg.encode(&mut client).unwrap();
            // The first frame says the stream is set up.
            DaemonMsg::read(&mut client).expect("the stream starts");
            (client, served)
        };
        let ends = |client: &mut std::os::unix::net::UnixStream, what: &str| loop {
            if let Err(e) = DaemonMsg::read(client) {
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof,
                    "{what}: the stream ends, not times out: {e}"
                );
                break;
            }
        };
        let (mut attached, attached_served) = open(ClientMsg::Attach {
            pane_id: watched_id,
            size,
            allow_remote_clipboard_write: false,
        });
        let (mut observer, observer_served) = open(ClientMsg::Observe {
            pane_id: watched_id,
            size,
        });
        let (mut closer, closer_served) = open(ClientMsg::Attach {
            pane_id: closed_id,
            size,
            allow_remote_clipboard_write: false,
        });
        watched.break_for_test();
        closed.break_for_test();

        ClientMsg::Input(b"x".to_vec())
            .encode(&mut attached)
            .unwrap();
        ends(&mut attached, "the attached client");
        attached_served
            .join()
            .expect("the attached client's thread came back without a panic");
        ClientMsg::Input(b"x".to_vec())
            .encode(&mut observer)
            .unwrap();
        ends(&mut observer, "the observer");
        observer_served
            .join()
            .expect("the observer's thread came back without a panic");
        ClientMsg::Kill { pane_id: closed_id }
            .encode(&mut closer)
            .unwrap();
        ends(&mut closer, "the client that closed its pane");
        closer_served
            .join()
            .expect("the closing client's thread came back without a panic");

        assert!(reg.get(closed_id).is_none(), "the kill was carried out");
        await_not_running(closed_shell);
        assert!(
            reg.get(watched_id).is_some(),
            "the other broken pane stays, to be closed"
        );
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
            |m| tx.send(m).is_ok(),
            |_| {},
        );
        drop(tx);
        assert!(rx.try_recv().is_err());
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
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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

        #[test]
        fn spawn_writer_exits_on_write_failure_while_sender_is_alive() {
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let (client, server) = UnixStream::pair().unwrap();
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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

        #[test]
        fn a_closed_writer_channel_wakes_the_controller_parked_in_read() {
            let (client, server) = UnixStream::pair().unwrap();
            let mut reader = server.try_clone().expect("clone the read half");
            let (tx, rx) = mpsc::channel::<DaemonMsg>();
            let writer = spawn_writer(rx, server, Arc::new(crate::daemon::pane::OutputGate::new()));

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
}
