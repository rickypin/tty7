use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::core::config;
use crate::daemon::control::DialectRefusal;
use crate::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion, PROTOCOL_VERSION};
use crate::daemon::{pidfile, transport};

#[cfg(windows)]
mod windows;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
// A version echo takes microseconds on a healthy daemon; a second is already
// generous. The old two-second budget only made an unresponsive daemon's
// stall that much longer before the bounded reap below takes over.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
/// How long to wait for a refusal before assuming a handoff went through.
///
/// The daemon either execs — in which case this socket dies and the read fails
/// at once — or writes back why it did not. Neither takes long as a rule, but
/// the daemon first waits for the panes that are being closed, for two seconds
/// at most, and gives its mobile gateway three to stop. Giving up before it is
/// done takes the old image, still answering, for a handoff that did not
/// happen; so the timeout is well past that, and only here so a daemon that
/// hangs mid-handoff does not hang the window with it.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after the endpoint disappears the daemon process itself gets to
/// finish exiting. Under a graceful shutdown this is milliseconds; the margin
/// covers the Windows descendant reap that runs before `exit`.
const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const REAP_TERM_TIMEOUT: Duration = Duration::from_secs(6);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const REAP_KILL_TIMEOUT: Duration = Duration::from_secs(2);

/// Why the daemon that answered is not the one this build expects.
///
/// One process carries two version numbers — the pane protocol on `daemon.sock`
/// and the control dialect on the control socket — and a release can move one
/// without the other. They also fail differently, so a mismatch has to say
/// which it is: the first garbles pane traffic, the second leaves panes working
/// while every machine-tree call is refused, which costs the window its tabs.
pub enum DaemonMismatch {
    /// The pane protocol differs, or predates versioning entirely.
    Protocol(Option<DaemonVersion>),
    /// The pane protocol agrees but the control dialect does not.
    Dialect(DialectRefusal),
}

static MISMATCHED_DAEMON: std::sync::Mutex<Option<DaemonMismatch>> = std::sync::Mutex::new(None);

pub fn take_mismatched_daemon() -> Option<DaemonMismatch> {
    MISMATCHED_DAEMON.lock().ok()?.take()
}

/// Arms the launch prompt for the next window built.
///
/// Callers that meet the mismatch later than [`ensure_running`] — a control
/// link that comes back refused, say — record it here so the next window still
/// offers the restart rather than opening empty with no explanation.
pub fn note_daemon_mismatch(mismatch: DaemonMismatch) {
    settle_daemon_mismatch(Some(mismatch));
}

/// Record what a fresh probe found, overturning whatever the last one left.
///
/// The difference from [`note_daemon_mismatch`] is the `None`, and that is the
/// whole point of having it: a probe that finds the daemon ours is evidence,
/// and the record has to be able to *lose* a mismatch as much as gain one.
///
/// Until it could, the record only ever accumulated. The GUI arms the prompt
/// from [`ensure_running`], which is the first thing every control-link
/// reconnect attempt runs, and a mismatched daemon is one no connect succeeds
/// against — so the link backed off and retried, arming the prompt again each
/// time round, including in the seconds the user spent reading the dialog it
/// had already opened. Restarting the daemon then fixed the daemon and not the
/// record, and the next window built took that last arming and asked a second
/// time about a server that no longer existed.
fn settle_daemon_mismatch(found: Option<DaemonMismatch>) {
    if let Ok(mut slot) = MISMATCHED_DAEMON.lock() {
        *slot = found;
    }
}

/// Which daemon the records above are allowed to be about.
///
/// A probe is not one instant: it connects, asks two sockets, and only then
/// writes down what it found. In between, this build can stop the daemon, hand
/// it off, or spawn a new one — and the verdict landing afterwards describes a
/// process that no longer exists. Against a mismatched daemon that is not a
/// remote possibility but the normal case, because the control link retries on
/// a backoff and every one of those retries runs a probe: `land_handoff_return`
/// clears the record, and a probe that connected before the exec re-arms the
/// prompt about the daemon the user just replaced.
///
/// So the counter moves whenever this build deliberately changes which process
/// serves, a verdict carries the value it was taken under, and a landing whose
/// value is stale is dropped rather than written.
///
/// It does not order two probes against the *same* daemon — the last one wins,
/// which is what a record of "what is running now" should do.
static DAEMON_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The stamp for a verdict about to be gathered. Read it before the probe's
/// first connect: reading it afterwards would defeat the point.
fn daemon_generation() -> u64 {
    DAEMON_GENERATION.load(Ordering::SeqCst)
}

/// This build is about to change which process is the daemon. Everything a
/// probe already in flight is going to report describes the outgoing one.
fn daemon_generation_moved() {
    DAEMON_GENERATION.fetch_add(1, Ordering::SeqCst);
}

static LOCAL_DAEMON: std::sync::Mutex<Option<DaemonVersion>> = std::sync::Mutex::new(None);

pub fn local_daemon_supports(feature: &str) -> bool {
    LOCAL_DAEMON
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|v| v.has_feature(feature)))
        .unwrap_or(false)
}

fn note_local_daemon(version: Option<DaemonVersion>) {
    if let Ok(mut slot) = LOCAL_DAEMON.lock() {
        *slot = version;
    }
}

/// The build string of a running daemon that speaks our protocol but was
/// compiled from different sources — the state an in-place upgrade leaves
/// behind, since the GUI is replaced while the daemon keeps serving every pane
/// from the old binary.
///
/// `PROTOCOL_VERSION` moves only when the wire format does, and it has not
/// moved since July, so this is the *common* case after an update, not a rare
/// one: the user sees a new version number while `pane.rs`,
/// `shell_integration.rs` and the whole ssh stack still run last release's
/// code.
///
/// Deliberately not a prompt and not an automatic restart. Restarting the
/// daemon ends every process it owns — the shells, the agents, the SSH
/// sessions — which is exactly what a user who just accepted an app update did
/// not ask for. Where the daemon can hand itself over in place with nothing
/// lost, the GUI does that on launch ([`adopt_this_build`]); otherwise
/// Settings surfaces it and lets them pick the moment.
///
/// A protocol mismatch is a different problem with its own prompt, so it is
/// excluded here rather than reported twice.
pub fn local_daemon_stale_build() -> Option<String> {
    let guard = LOCAL_DAEMON.lock().ok()?;
    let version = guard.as_ref()?;
    let ours = env!("CARGO_PKG_VERSION");
    (version.protocol == PROTOCOL_VERSION && !version.build.is_empty() && version.build != ours)
        .then(|| version.build.clone())
}

/// Whether the local daemon is known to be this build on both handshakes: the
/// pane protocol and build string it last reported match ours, and no dialect
/// or protocol mismatch is waiting to be put to the user.
///
/// "Known" is the point. A daemon nobody has probed yet, or one whose probe
/// never finished, is not proven current, and the answer for it is `false` —
/// the caller offers the restart rather than telling the user there is nothing
/// to do on the strength of a question never asked.
///
/// The build string is the crate version, so two nightlies of one version look
/// the same here. That is the same blind spot [`local_daemon_stale_build`] has,
/// and the one Settings already lives with.
pub fn local_daemon_is_this_build() -> bool {
    let pending = MISMATCHED_DAEMON
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(true);
    if pending {
        return false;
    }
    LOCAL_DAEMON.lock().ok().is_some_and(|guard| {
        guard
            .as_ref()
            .is_some_and(|v| v.protocol == PROTOCOL_VERSION && v.build == env!("CARGO_PKG_VERSION"))
    })
}

#[derive(Debug, PartialEq, Eq)]
enum VersionProbe {
    Speaks(DaemonVersion),
    Legacy,
    Unresponsive,
}

const DAEMON_EXE_STEMS: [&str; 3] = ["tty7-app", "tty7-server", "tty7"];

fn strip_exe_suffix(name: &str) -> &str {
    match name.len().checked_sub(4) {
        Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".exe") => &name[..i],
        _ => name,
    }
}

fn exe_names_equal(a: &str, b: &str) -> bool {
    let a = strip_exe_suffix(a);
    let b = strip_exe_suffix(b);
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn is_reapable_daemon_name(name: &str) -> bool {
    let own = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    own.as_deref().is_some_and(|own| exe_names_equal(own, name))
        || DAEMON_EXE_STEMS
            .iter()
            .any(|stem| exe_names_equal(stem, name))
}

/// Whether the recorded daemon process is gone — the cheap, certain signal
/// that `daemon.port` and `control.port` are stale. One process-liveness
/// query, no TCP: a dead recorded daemon means a connect to the endpoint
/// would only pay the OS's refusal delay (seconds on some machines) for
/// information the pidfile already has.
///
/// The GUI's GuiOpen handoff probe relies on the same signal: the probe
/// connects to the daemon's control listener, so a dead recorded daemon
/// guarantees no GUI is registered there — running the probe would only wait
/// out the refusal delay on the stale `control.port` that `ensure_running`
/// clears later. The probe skips itself instead.
pub fn recorded_daemon_is_dead() -> bool {
    recorded_daemon_is_dead_with(pidfile::read(), daemon_process_alive)
}

/// The rule alone, so it can be tested without a pidfile on disk — pinning a
/// config directory would mean an env var, and that is process-global state
/// every other test running beside this one would inherit.
///
/// Note what a missing pidfile answers: **not dead**, because nothing here
/// knows otherwise. Callers must not read that as "alive" — a refused connect
/// is still the authority, and `ensure_running` keeps its own stale branch for
/// exactly that.
fn recorded_daemon_is_dead_with(recorded: Option<u32>, alive: impl Fn(u32) -> bool) -> bool {
    let Some(pid) = recorded else {
        return false;
    };
    pid > 4 && pid != std::process::id() && !alive(pid)
}

#[cfg(windows)]
fn daemon_process_alive(pid: u32) -> bool {
    !crate::daemon::winproc::wait_for_exit(pid, Duration::ZERO)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn daemon_process_alive(pid: u32) -> bool {
    process_alive(pid as libc::pid_t)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn daemon_process_alive(_pid: u32) -> bool {
    // No cheap liveness query on this platform: assume alive, which keeps
    // the TCP probe as the authority.
    true
}

/// What one version probe means, apart from the sockets it took to get it.
struct ProbeVerdict {
    /// The daemon to remember for feature checks, where it named a version.
    version: Option<DaemonVersion>,
    /// What the restart prompt should be holding afterwards.
    mismatch: MismatchVerdict,
}

/// What a probe leaves the restart prompt holding.
///
/// Three outcomes rather than an `Option`, because "the daemon is ours" and
/// "the handshake never finished" are different answers that an `Option` spells
/// the same way. Only the first is evidence, and only evidence may wipe what an
/// earlier probe recorded.
enum MismatchVerdict {
    /// Ours on both handshakes. Wipe whatever an earlier probe left.
    Clear,
    /// Put this to the user.
    Found(DaemonMismatch),
    /// Nothing conclusive came back — leave the record exactly as it stands.
    ///
    /// The asymmetry is deliberate. Leaving a stale record standing costs one
    /// prompt about a daemon that turned out to be fine, and the next probe a
    /// backoff later takes it away; clearing a live one costs a window that
    /// opens with no tabs and nothing on screen to explain why, which is the
    /// whole reason the record exists.
    Unchanged,
}

/// Read a probe's answer.
///
/// `None` means the daemon never answered, which is not a mismatch to put to
/// anyone: there is nothing to describe and nothing to decide. The caller
/// treats the endpoint as stale and reaps it.
///
/// The dialect is asked for through a closure because asking costs a second
/// connect, and it is only worth spending once the pane protocol has agreed —
/// a daemon that already fails on protocol is going to be restarted whatever
/// the other socket says.
fn judge_probe(
    probe: VersionProbe,
    control_dialect: impl FnOnce() -> DialectAnswer,
) -> Option<ProbeVerdict> {
    match probe {
        // Agreeing here is only half the handshake: the control dialect is
        // versioned apart and moves on its own, so a daemon from before a
        // dialect bump passes this check and then refuses every machine-tree
        // call. Ask the other socket before calling the daemon ours, or the
        // window opens with no tabs and nothing to explain why.
        VersionProbe::Speaks(v) if v.protocol == PROTOCOL_VERSION => Some(ProbeVerdict {
            version: Some(v),
            mismatch: match control_dialect() {
                DialectAnswer::Agrees => MismatchVerdict::Clear,
                DialectAnswer::Refuses(refusal) => {
                    MismatchVerdict::Found(DaemonMismatch::Dialect(refusal))
                }
                // Half an answer decides nothing. The pane protocol agreeing
                // says nothing about the socket that stayed silent, and a
                // refusal recorded from a control link that already met this
                // daemon is worth more than our failure to ask it again.
                DialectAnswer::Silent => MismatchVerdict::Unchanged,
            },
        }),
        VersionProbe::Speaks(v) => Some(ProbeVerdict {
            version: Some(v.clone()),
            mismatch: MismatchVerdict::Found(DaemonMismatch::Protocol(Some(v))),
        }),
        VersionProbe::Legacy => Some(ProbeVerdict {
            version: None,
            mismatch: MismatchVerdict::Found(DaemonMismatch::Protocol(None)),
        }),
        VersionProbe::Unresponsive => None,
    }
}

/// Write a probe's verdict down: the daemon to remember for feature checks, and
/// what the restart prompt is left holding.
///
/// `generation` is the stamp taken before the probe started. A verdict whose
/// stamp is stale is about a daemon this build has since replaced, and writing
/// it would re-arm the prompt about a process that is already gone.
fn land_probe(generation: u64, verdict: ProbeVerdict) {
    if generation != daemon_generation() {
        log::debug!(
            "dropping a version verdict taken before the daemon was replaced underneath it"
        );
        return;
    }
    let ProbeVerdict { version, mismatch } = verdict;
    match &mismatch {
        MismatchVerdict::Found(DaemonMismatch::Protocol(Some(v))) => log::warn!(
            "daemon (build {}) speaks protocol {}, this build needs {}; \
             keeping it and deferring to the user",
            v.build,
            v.protocol,
            PROTOCOL_VERSION
        ),
        MismatchVerdict::Found(DaemonMismatch::Protocol(None)) => {
            log::warn!("daemon predates protocol versioning; keeping it and deferring to the user")
        }
        MismatchVerdict::Found(DaemonMismatch::Dialect(refusal)) => log::warn!(
            "daemon (build {}) speaks control v{}, this build speaks v{}; \
             its machine tree is out of reach until it restarts",
            refusal.peer_build,
            refusal.peer,
            refusal.ours
        ),
        MismatchVerdict::Clear | MismatchVerdict::Unchanged => {
            if let Some(v) = &version
                && !v.build.is_empty()
                && v.build != env!("CARGO_PKG_VERSION")
            {
                log::info!(
                    "daemon build {} differs from this build {}; keeping it so its panes \
                     survive the upgrade — the GUI hands it over on launch where it can, \
                     and Settings offers the restart",
                    v.build,
                    env!("CARGO_PKG_VERSION")
                );
            }
        }
    }
    note_local_daemon(version);
    // Settled, not merely noted: this probe is the current word on the daemon,
    // so a clean one has to clear what a mismatched one left behind. See
    // `settle_daemon_mismatch`.
    match mismatch {
        MismatchVerdict::Clear => settle_daemon_mismatch(None),
        MismatchVerdict::Found(found) => settle_daemon_mismatch(Some(found)),
        MismatchVerdict::Unchanged => {}
    }
}

pub fn ensure_running() -> anyhow::Result<()> {
    // Skip a probe of a dead recorded process. The replacement owns endpoint
    // cleanup only after it acquires the singleton lock.
    let mut stale = recorded_daemon_is_dead();
    if stale {
        log::warn!(
            "recorded daemon is dead; recorded_pid={:?}",
            pidfile::read()
        );
    }
    if !stale {
        // Stamped before the connect, so a daemon replaced while the two
        // handshakes are in flight takes this verdict down with it.
        let generation = daemon_generation();
        let connection = transport::connect();
        if let Ok(mut stream) = connection {
            match judge_probe(query_daemon_version(&mut stream), control_dialect_answer) {
                Some(verdict) => {
                    land_probe(generation, verdict);
                    return Ok(());
                }
                None => {
                    log::warn!(
                        "daemon version handshake failed; recorded_pid={:?} timeout={HANDSHAKE_TIMEOUT:?}",
                        pidfile::read()
                    );
                    note_local_daemon(None);
                    drop(stream);
                    // Check the singleton seat below before touching this process;
                    // silence alone must not cost every pane its session.
                    stale = true;
                }
            }
        } else {
            log::warn!(
                "daemon connection failed; recorded_pid={:?}: {}",
                pidfile::read(),
                connection.err().expect("failed connect")
            );
            // A refused connect is the other stale signal, and it is the only
            // one left when the pidfile cannot answer: it is missing (the
            // daemon died between `bind` and `write_current`, or never managed
            // to write it), or it records a pid the OS has since handed to an
            // unrelated process. `recorded_daemon_is_dead` says "not dead" to
            // both, so without this the endpoint file survives and the spawn
            // poll below pays the refusal delay on it — the very cost this
            // function was rewritten to avoid.
            stale = true;
        }
    }

    if stale {
        // A failed connection is not evidence that the process died. In
        // particular, an exec handoff or an overloaded daemon still owns its
        // sessions. Only an explicit restart may terminate a live seat holder.
        preserve_live_daemon(live_daemon())?;
        log::info!(
            "recovering stale daemon endpoint; recorded_pid={:?}",
            pidfile::read()
        );
        // The new server clears stale endpoints only after claiming its
        // singleton lock. Do not call reap_stranded here: another server can
        // claim the seat between the check above and that destructive reap.
    }

    // While an installer is replacing the installation, spawning a daemon
    // would relock the very images it is clearing — the update would fail
    // with "files in use" caused by us. Connecting to a live daemon above is
    // fine; only creating a new one waits. The short patience first is for
    // the guard's holder being a Setup that is exiting right now — the
    // post-install "Launch tty7" click — where the launch deserves its
    // daemon, not an error.
    #[cfg(windows)]
    {
        const UPDATE_GUARD_PATIENCE: Duration = Duration::from_secs(5);
        let deadline = Instant::now() + UPDATE_GUARD_PATIENCE;
        while crate::daemon::update_guard::held() {
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "a tty7 update is being installed right now; the daemon will return \
                     when the installer relaunches the app"
                );
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    spawn_detached()?;

    // After the spawn, because the spawn is itself a generation move.
    let generation = daemon_generation();
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(mut stream) = transport::connect() {
            // Judged by the same rules as a daemon found already running, and
            // for the same reason. `restart()` is `stop()` + this function, so
            // on that path the branch above never runs and this is the only
            // place a verdict can land. Without one the mismatch the user just
            // clicked Restart about outlives the daemon it described, and a
            // window opened before the control link's next probe asks all over
            // again about a server that is already gone — the gap
            // `land_handoff_return` closes on the other path.
            //
            // The dialect really can be asked this early: `run_daemon` spawns
            // the control listener before it binds the pane endpoint, so a
            // daemon answering this connect is already answering that one.
            match judge_probe(query_daemon_version(&mut stream), control_dialect_answer) {
                Some(verdict) => land_probe(generation, verdict),
                // A listening socket alone is not a successful startup.
                None => {
                    note_local_daemon(None);
                    log::warn!(
                        "spawned daemon is listening but its handshake failed; recorded_pid={:?}",
                        pidfile::read()
                    );
                    anyhow::bail!(
                        "daemon is listening but did not answer its startup handshake; left running"
                    );
                }
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            log::error!(
                "daemon startup timed out; recorded_pid={:?} timeout={STARTUP_TIMEOUT:?}",
                pidfile::read()
            );
            anyhow::bail!(
                "daemon did not start listening at {} within {:?}{}",
                transport::endpoint_display(),
                STARTUP_TIMEOUT,
                seat_holder_note()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Clears whatever is left of a server a connect probe already failed to
/// reach: reaps the recorded (or seat-holding, #667) process and removes the
/// endpoint files a fresh spawn would otherwise stand down against or pay a
/// refusal delay on.
///
/// A healthy server is the caller's to detect first — everything here acts on
/// the premise that nobody answered. A caller that asks whether anybody
/// answers chooses the process to reap before asking, and passes it to
/// [`reap_stranded_target`]: chosen here, after the asking, it can be a
/// daemon that has claimed the seat since, which nobody found stranded.
pub fn reap_stranded() {
    reap_stranded_target(daemon_to_stop());
}

/// [`reap_stranded`], at `target`: the daemon to stop that the caller chose
/// ([`daemon_to_stop`]) before it found that nobody answers, if it found
/// one. A process that claims the seat after that look is left alone, as is
/// one holding the seat when the caller found it free, or found nobody it
/// could name: whoever started it is the one waiting on it.
///
/// On Windows `target` is not used. Who holds the seat cannot be asked
/// there, so nothing proves a pid read earlier still names this directory's
/// daemon; the reap is of what the pidfile names when it runs, checked by
/// name only, as it always was.
pub fn reap_stranded_target(target: Option<u32>) {
    #[cfg(not(unix))]
    let target = {
        let _ = target;
        None
    };
    daemon_generation_moved();

    // A seat holder mid-handoff or mid-startup — claimed, not yet listening —
    // looks exactly like a stranded one from out here, and it may be carrying
    // every live session across an exec. Give it a moment to open its
    // endpoint before concluding it never will; a genuinely stranded holder
    // costs this wait once and then gets reaped.
    //
    // Health is an *answered handshake*, never a bare connect: a wedged
    // daemon's listener still completes connections out of the kernel's
    // backlog, and callers on the Unresponsive path have already proven that
    // connecting says nothing. A holder that connects but will not answer is
    // the reap's subject, not its exception — waiting out the rest of the
    // grace on it would only delay what its silence already decided.

    // Only a holder the reap could act on is waited for: on unix a reap with
    // no target signals nobody. On Windows the seat cannot be asked about,
    // the target is always none here, and the reap there has never waited.
    if target.is_some() {
        let deadline = Instant::now() + STRANDED_GRACE;
        while Instant::now() < deadline {
            if let Ok(mut stream) = transport::connect_now() {
                match query_daemon_version(&mut stream) {
                    VersionProbe::Speaks(_) | VersionProbe::Legacy => return,
                    VersionProbe::Unresponsive => break,
                }
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    reap_recorded_daemon(target);

    remove_endpoint_if_unserved();
    // The daemon's control listener probes control.port for a live
    // predecessor before binding; a stale file would cost it the same
    // refused-connect delay the reap above just made unnecessary.
    #[cfg(windows)]
    crate::host::server::remove_control_endpoint();
}

/// How long a seat holder that is not answering yet gets to be a daemon
/// mid-handoff or mid-startup rather than a stranded one.
const STRANDED_GRACE: Duration = Duration::from_secs(1);

/// Names the process still holding the server seat, for the startup-timeout
/// errors: a spawned daemon that stood down against a survivor used to time
/// out with a message that pointed at nothing (#667). Empty when the seat is
/// free — the timeout is then genuinely about a slow or crashed start.
///
/// The kill advice is identity-gated: the recorded pid can outlive the
/// process it named (a pre-recording build holding the seat over an older
/// number), and an ungated message would be telling the user to kill
/// whatever process the OS reuses that pid for.
pub fn seat_holder_note() -> String {
    use crate::daemon::singleton::Seat;

    match crate::daemon::singleton::seat() {
        Seat::Free => String::new(),
        Seat::HeldByUnnamed => unnamed_holder_note().to_string(),
        Seat::HeldBy(pid) => holder_note(pid),
    }
}

fn unnamed_holder_note() -> &'static str {
    "; the server seat is still held, by a process nothing on record names — find the \
     holder of daemon.lock before killing anything"
}

/// [`seat_holder_note`] for a holder already named: `pid`.
fn holder_note(pid: u32) -> String {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        return match process_identity(pid as libc::pid_t) {
            ProcessIdentity::OurDaemon => format!(
                "; the server seat is still held by pid {pid}, which could not be reaped — \
                 `kill {pid}` and retry"
            ),
            ProcessIdentity::Foreign => format!(
                "; the server seat is still held by pid {pid}, which is not named like a tty7 \
                 server — check it with `ps -p {pid}` before killing anything"
            ),
            // Holding the seat, executable unreadable: most likely this *is*
            // the stranded server — saying otherwise would talk the user out
            // of the one action that frees the seat.
            ProcessIdentity::Unknown => format!(
                "; the server seat is still held by pid {pid}, whose executable can no \
                 longer be read — likely a stranded server; check it with `ps -p {pid}` \
                 before killing it"
            ),
        };
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    format!("; the server seat is still held (pid {pid})")
}

fn query_daemon_version(stream: &mut transport::Stream) -> VersionProbe {
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    ask_daemon_version(stream)
}

/// [`query_daemon_version`], answered by `deadline` or not at all: every
/// read and write of the exchange waits only for the time left until then,
/// so a reply that comes in pieces cannot stretch it past.
fn query_daemon_version_by(stream: &mut transport::Stream, deadline: Instant) -> VersionProbe {
    ask_daemon_version(&mut ByDeadline { stream, deadline })
}

/// A stream whose reads and writes give up at `deadline`, one shared by all
/// of them rather than a timeout each.
struct ByDeadline<'a> {
    stream: &'a mut transport::Stream,
    deadline: Instant,
}

impl ByDeadline<'_> {
    /// The time left, set as the stream's timeouts. A zero timeout is
    /// refused, and would mean none if it were not: past the deadline the
    /// exchange is over instead.
    ///
    /// macOS refuses to set a timeout (`EINVAL`) on a socket whose peer has
    /// shut down, as a daemon does once it has answered: the reply is then
    /// all in the buffer, a read cannot block on it, and the exchange reads
    /// on. Failing there instead left every answer unheard on macOS, the
    /// second read of a reply coming after the daemon had closed. Only
    /// Apple's systems are let off: elsewhere an `EINVAL` has no such
    /// meaning, and reading on would wait under the last timeout set, or
    /// none. A timeout that cannot be set ends the exchange as a reply that
    /// did not come in time (`TimedOut`), not as a daemon that does not know
    /// the question.
    fn time_left(&mut self) -> io::Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline passed"));
        }
        match self
            .stream
            .set_read_timeout(Some(left))
            .and_then(|()| self.stream.set_write_timeout(Some(left)))
        {
            Err(e) if cfg!(target_vendor = "apple") && e.kind() == io::ErrorKind::InvalidInput => {
                Ok(())
            }
            Err(e) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("could not bound the wait: {e}"),
            )),
            Ok(()) => Ok(()),
        }
    }
}

impl io::Read for ByDeadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.time_left()?;
        self.stream.read(buf)
    }
}

impl io::Write for ByDeadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.time_left()?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Asks for the daemon's version over `stream`, whose timeouts the caller
/// has set.
fn ask_daemon_version(stream: &mut (impl io::Read + io::Write)) -> VersionProbe {
    let started = Instant::now();
    if let Err(e) = ClientMsg::Version
        .encode(stream)
        .and_then(|()| stream.flush())
    {
        log::warn!(
            "daemon version request failed after {:?}: {e}",
            started.elapsed()
        );
        return VersionProbe::Unresponsive;
    }
    match DaemonMsg::read(stream) {
        Ok(DaemonMsg::Version(v)) => VersionProbe::Speaks(v),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            log::warn!(
                "daemon version reply timed out after {:?}: {e}",
                started.elapsed()
            );
            VersionProbe::Unresponsive
        }
        _ => VersionProbe::Legacy,
    }
}

/// What the control socket said when asked which dialect it speaks.
///
/// Three answers, not two. `Option<DialectRefusal>` spelled "it agrees" and "it
/// never answered" the same way, which was harmless while silence only meant
/// "record nothing" — and wrong the moment an agreeing probe started *clearing*
/// the record, because a control socket that timed out would then wipe a
/// refusal an earlier probe had recorded.
enum DialectAnswer {
    /// It answered, with our own dialect number.
    Agrees,
    /// It answered, with a number that is not ours.
    Refuses(DialectRefusal),
    /// It did not answer: still coming up, unreachable, or gone before the
    /// hello came back. Nothing was learned.
    Silent,
}

/// The control dialect the running daemon speaks.
///
/// A control link would find this out on its own, but only after the first
/// window is already on screen and already empty. Asking here — one handshake
/// on a socket the daemon answers before it touches any state — is what lets
/// launch put the question to the user instead of a log line nobody reads.
///
/// Silence is not agreement: a daemon that is still coming up, or one whose
/// control socket is unreachable, answers nothing and is left alone.
fn control_dialect_answer() -> DialectAnswer {
    #[cfg(unix)]
    let sock = match crate::host::server::control_socket_path()
        .ok()
        .and_then(|path| std::os::unix::net::UnixStream::connect(path).ok())
    {
        Some(sock) => sock,
        None => return DialectAnswer::Silent,
    };
    #[cfg(windows)]
    let sock = match crate::host::server::connect_control() {
        Ok(sock) => sock,
        Err(_) => return DialectAnswer::Silent,
    };

    if sock.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).is_err() {
        return DialectAnswer::Silent;
    }
    dialect_of(&sock)
}

/// The dialect half of a control handshake, over a link already open.
fn dialect_of<S: io::Read + io::Write>(mut link: S) -> DialectAnswer {
    use crate::daemon::control::{
        CONTROL_VERSION, ControlClientMsg, ControlHello, ControlServerMsg,
    };

    // Not `gui()`: this connection asks one question and hangs up, and a GUI
    // hello is a claim on a workspace.
    let hello =
        ControlHello::host_rpc(crate::daemon::protocol::process_instance(), "this computer");
    if ControlClientMsg::Hello(hello)
        .encode(&mut link)
        .and_then(|()| link.flush())
        .is_err()
    {
        return DialectAnswer::Silent;
    }
    match ControlServerMsg::read(&mut link) {
        Ok(ControlServerMsg::HelloOk(ok)) if ok.control_version != CONTROL_VERSION => {
            DialectAnswer::Refuses(DialectRefusal {
                peer_build: ok.build,
                peer: ok.control_version,
                ours: CONTROL_VERSION,
            })
        }
        Ok(ControlServerMsg::HelloOk(_)) => DialectAnswer::Agrees,
        // Anything else is a link that did not complete the handshake: a peer
        // that hung up, a reply we cannot parse, the read timing out.
        _ => DialectAnswer::Silent,
    }
}

/// Who holds this directory's seat, for the automatic recovery, which must
/// not touch a live daemon.
fn live_daemon() -> crate::daemon::singleton::Seat {
    #[cfg(windows)]
    {
        use crate::daemon::singleton::Seat;
        // Windows holds the singleton file with share_mode(0), so its pid
        // cannot be read while held. Use the live recorded process instead.
        let Some(pid) = pidfile::read().filter(|&pid| daemon_process_alive(pid)) else {
            return Seat::Free;
        };
        let ours = pid == std::process::id()
            || crate::daemon::winproc::snapshot()
                .iter()
                .any(|p| p.pid == pid && is_reapable_daemon_name(&p.name));
        if ours { Seat::HeldBy(pid) } else { Seat::Free }
    }
    #[cfg(not(windows))]
    crate::daemon::singleton::seat()
}

fn preserve_live_daemon(seat: crate::daemon::singleton::Seat) -> anyhow::Result<()> {
    use crate::daemon::singleton::Seat;

    match seat {
        Seat::Free => Ok(()),
        Seat::HeldBy(pid) => {
            log::warn!(
                "automatic recovery refused to terminate live daemon pid={pid}; keeping sessions"
            );
            anyhow::bail!(
                "daemon pid {pid} is still running but not answering; its sessions were left intact. Retry, or explicitly restart the background server if it remains unresponsive"
            );
        }
        Seat::HeldByUnnamed => {
            log::warn!(
                "automatic recovery found the server seat held by an unnamed process; keeping sessions"
            );
            anyhow::bail!(
                "a daemon is still holding the server seat but not answering; its sessions were left intact. Retry, or explicitly restart the background server if it remains unresponsive"
            );
        }
    }
}

#[cfg(test)]
#[test]
fn automatic_recovery_preserves_a_live_unresponsive_daemon() {
    const VAR: &str = "TTY7_TEST_UNRESPONSIVE_DIR";
    if let Some(dir) = std::env::var_os(VAR) {
        crate::core::config::set_config_dir(PathBuf::from(dir));
        let _seat = match crate::daemon::singleton::claim() {
            crate::daemon::singleton::Claim::Held(seat) => seat,
            other => panic!("could not claim test seat: {other:?}"),
        };
        crate::daemon::pidfile::write_current();
        // A live holder without a serving endpoint is enough to reproduce the
        // dangerous recovery path; ensure_running must not unlink its records.
        let error = ensure_running().unwrap_err().to_string();
        assert!(error.contains("left intact"), "{error}");
        assert_eq!(pidfile::read(), Some(std::process::id()));
        assert_eq!(
            live_daemon(),
            crate::daemon::singleton::Seat::HeldBy(std::process::id())
        );
        // Also exercise an accepting listener that stalls during the handshake.
        let listener = transport::bind().unwrap();
        let peer = std::thread::spawn(move || {
            let _stream = listener.incoming().next().unwrap().unwrap();
            std::thread::sleep(HANDSHAKE_TIMEOUT + Duration::from_millis(250));
        });
        let error = ensure_running().unwrap_err().to_string();
        assert!(error.contains("left intact"), "{error}");
        assert_eq!(pidfile::read(), Some(std::process::id()));
        assert!(transport::endpoint_exists());
        peer.join().unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "daemon::spawn::automatic_recovery_preserves_a_live_unresponsive_daemon",
            "--nocapture",
        ])
        .env(VAR, dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(preserve_live_daemon(crate::daemon::singleton::Seat::Free).is_ok());
    assert!(
        preserve_live_daemon(crate::daemon::singleton::Seat::HeldByUnnamed).is_err(),
        "a held seat nobody can name is still a live daemon to keep"
    );
}

/// A reap meant for one daemon leaves alone the daemon that has taken the
/// seat since. The stop asked daemon A to shut down; A did, and B claimed the
/// freed seat before the stop got round to reaping. B was asked nothing and
/// is serving. Named like a daemon and holding the seat, it is everything the
/// reap looks for, except the daemon the reap was for.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn a_reap_for_one_daemon_leaves_the_one_that_took_the_seat_since_alone() {
    use std::io::BufRead as _;

    const VAR: &str = "TTY7_TEST_SUCCESSOR_DIR";
    const READY: &str = "tty7-test-successor-ready";
    if let Some(dir) = std::env::var_os(VAR) {
        // The successor: holds the seat, under a daemon's name, until killed.
        crate::core::config::set_config_dir(PathBuf::from(dir));
        let _seat = match crate::daemon::singleton::claim() {
            crate::daemon::singleton::Claim::Held(seat) => seat,
            other => panic!("could not claim test seat: {other:?}"),
        };
        println!("{READY}");
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    struct Killed(std::process::Child);
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let named = bin.path().join("tty7-server");
    std::fs::copy(std::env::current_exe().unwrap(), &named).unwrap();
    let mut successor = Killed(
        Command::new(&named)
            .args([
                "--exact",
                "daemon::spawn::a_reap_for_one_daemon_leaves_the_one_that_took_the_seat_since_alone",
                "--nocapture",
            ])
            .env(VAR, dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = successor.0.id();
    let stdout = successor.0.stdout.take().unwrap();
    let (ready, seated) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // On the line libtest began for the test's name, when it runs tests
        // one at a time.
        let found = io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .any(|line| line.contains(READY));
        let _ = ready.send(found);
    });
    match seated.recv_timeout(Duration::from_secs(30)) {
        Ok(true) => {}
        other => panic!("the successor never took the seat: {other:?}"),
    }
    // A, the daemon the stop was for: gone by now.
    let mut gone = Command::new("true").spawn().unwrap();
    let a = gone.id();
    gone.wait().unwrap();

    crate::core::config::set_config_dir(dir.path().to_path_buf());
    #[cfg(target_os = "linux")]
    if !crate::daemon::singleton::proc_is_ours() {
        eprintln!("skipped: /proc is another pid namespace's, and names no seat holder");
        return;
    }
    assert_eq!(
        crate::daemon::singleton::seat(),
        crate::daemon::singleton::Seat::HeldBy(pid),
        "this process must be looking at the successor's config directory"
    );
    reap_recorded_daemon(Some(a));
    assert!(
        process_alive(pid as libc::pid_t),
        "the daemon that took the seat since must not be reaped"
    );
    assert_eq!(
        crate::daemon::singleton::seat(),
        crate::daemon::singleton::Seat::HeldBy(pid)
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("daemon.lock"))
            .unwrap()
            .trim(),
        pid.to_string(),
        "nor its record cleared"
    );
    // The whole stop, aimed at A by its caller, says so instead of failing
    // or claiming the seat is free.
    assert_eq!(stop_target(Some(a)), Stopped::Replaced(pid));
    assert!(
        process_alive(pid as libc::pid_t),
        "a stop aimed at another daemon must not reap the one that took the seat since"
    );
    // Aimed at nobody, as when the holder could not be named at first, the
    // stop leaves the holder it names afterwards alone as well, and does not
    // pass it off as the one that would not stop.
    assert_eq!(stop_target(None), Stopped::Unrecognised(pid));
    assert!(
        process_alive(pid as libc::pid_t),
        "a stop aimed at nobody must not reap the holder it finds"
    );
    // Nor does the clearing a start does before it spawns, when nobody
    // answered: aimed at A, found holding the seat before the asking (as
    // after a restart's probe found nobody), or at nobody (as after a
    // restart's stop left the seat free), it leaves B and B's endpoint to
    // whoever started B.
    reap_stranded_target(Some(a));
    assert!(
        process_alive(pid as libc::pid_t),
        "the clearing before a start, aimed at another daemon, must not reap the one that \
         took the seat since"
    );
    reap_stranded_target(None);
    assert!(
        process_alive(pid as libc::pid_t),
        "the clearing before a start, aimed at nobody, must not reap the holder it finds"
    );
    assert_eq!(
        crate::daemon::singleton::seat(),
        crate::daemon::singleton::Seat::HeldBy(pid)
    );
}

/// Whether a server answers by a deadline is decided by that deadline, not
/// a handshake timeout later, whatever the server at the endpoint does: one
/// that answers is heard; one that takes connections and says nothing, one
/// whose reply trickles in, and an endpoint nobody listens on are given up
/// on. A restart that found its daemon replaced waits this way on the one
/// that replaced it, which may have wedged for good.
///
/// The bounds leave the deadline a handshake timeout (a second) of room, so
/// a slow machine does not fail them; what they catch is a wait that runs a
/// handshake timeout past the deadline, or a reply finished past it.
#[cfg(all(test, unix))]
#[test]
fn a_server_is_heard_by_the_deadline_or_given_up_on_by_it() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let dir = tempfile::tempdir().unwrap();
    crate::core::config::set_config_dir(dir.path().to_path_buf());
    // Bound where a daemon of this directory binds, and where `answers_by`
    // connects: `transport::bind`, not a path worked out here.
    let bind = || transport::bind().unwrap();
    let unbind = transport::remove_stale_endpoint;
    let reply = || {
        let mut frame = Vec::new();
        DaemonMsg::Version(DaemonVersion {
            protocol: PROTOCOL_VERSION,
            build: "test".into(),
            features: Vec::new(),
            instance: "inst-test".into(),
        })
        .encode(&mut frame)
        .unwrap();
        frame
    };
    let wait = Duration::from_millis(150);
    let gave_up = |what: &str| {
        let started = Instant::now();
        assert!(!answers_by(started + wait), "{what}: taken for an answer");
        let took = started.elapsed();
        assert!(
            took >= wait,
            "{what}: gave up after {took:?}, before the deadline"
        );
        assert!(
            took < wait + HANDSHAKE_TIMEOUT,
            "{what}: gave up after {took:?}, a handshake timeout past the deadline"
        );
    };

    // Answering: heard, well before the deadline.
    // Every connection is answered, not only the first: on a loaded machine
    // this thread can get to the first after the handshake on it has timed
    // out, and the answer has to be there for the next. It looks for the
    // next one without blocking, so it ends when told to.
    let listener = bind();
    listener.set_nonblocking(true).unwrap();
    let frame = reply();
    let heard = Arc::new(AtomicBool::new(false));
    let server = std::thread::spawn({
        let heard = heard.clone();
        move || {
            while !heard.load(Ordering::SeqCst) {
                let mut conn = match listener.accept() {
                    Ok((conn, _)) => conn,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(e) => panic!("accept: {e}"),
                };
                // Accepted from a non-blocking listener, which a BSD socket
                // passes on.
                conn.set_nonblocking(false).unwrap();
                if let Ok(msg) = ClientMsg::read(&mut conn) {
                    assert_eq!(msg, ClientMsg::Version);
                    let _ = io::Write::write_all(&mut conn, &frame);
                }
            }
        }
    });
    if !answers_by(Instant::now() + Duration::from_secs(10)) {
        panic!(
            "a server that answers was not heard: endpoint {} (exists: {}), connect_now: {:?}",
            transport::endpoint_display(),
            transport::endpoint_exists(),
            transport::connect_now().map(|_| ()),
        );
    }
    heard.store(true, Ordering::SeqCst);
    server.join().unwrap();
    unbind();

    // Listening, never accepting: connects complete out of the backlog, and
    // the version asked for never comes.
    let listener = bind();
    gave_up("a server that never answers");
    drop(listener);
    unbind();

    // Answering a byte at a time, each well inside a handshake timeout: the
    // whole reply arrives long after the deadline.
    let listener = bind();
    let frame = reply();
    std::thread::spawn(move || {
        let Ok((mut conn, _)) = listener.accept() else {
            return;
        };
        let _ = ClientMsg::read(&mut conn);
        for byte in frame {
            std::thread::sleep(Duration::from_millis(40));
            if io::Write::write_all(&mut conn, &[byte]).is_err() {
                return;
            }
        }
    });
    gave_up("a reply that trickles in");
    unbind();

    // Nobody listening at all.
    gave_up("an endpoint nobody listens on");
}

/// The reply to a version request is waited for until the deadline the
/// caller gives, and no longer.
#[cfg(all(test, unix))]
#[test]
fn a_version_request_waits_for_its_reply_until_the_deadline() {
    let (mut client, _daemon) = std::os::unix::net::UnixStream::pair().unwrap();
    let wait = Duration::from_millis(100);
    let started = Instant::now();
    assert_eq!(
        query_daemon_version_by(&mut client, started + wait),
        VersionProbe::Unresponsive
    );
    let took = started.elapsed();
    assert!(took >= wait, "{took:?}");
    assert!(took < wait + HANDSHAKE_TIMEOUT, "{took:?}");
}

#[track_caller]
pub fn restart() -> anyhow::Result<()> {
    let caller = std::panic::Location::caller();
    log::warn!(
        "daemon restart requested; recorded_pid={:?} caller={caller}; sessions will end",
        pidfile::read()
    );
    stop();
    let result = ensure_running();
    match &result {
        Ok(()) => log::info!(
            "daemon restart completed; recorded_pid={:?}",
            pidfile::read()
        ),
        Err(e) => log::error!("daemon restart failed: {e:#}"),
    }
    result
}

/// What the daemon listening again after a handoff turned out to be.
enum HandoffReturn {
    /// This build: the exec took.
    Replaced(DaemonVersion),
    /// It answers, but it is still the image we asked to go away.
    CarriedOn(DaemonVersion),
    /// It does not answer the version handshake at all, so there is no telling
    /// what came back.
    Mute,
}

/// Land what the handoff returned: the daemon to remember for feature checks,
/// and what the restart prompt is left holding.
///
/// A replacement clears the record, and that is the step this function exists
/// to make testable. The daemon the user was asked about is gone, so the reason
/// to ask is gone with it — but the control link re-arms the prompt on every
/// failed reconnect, and against a mismatched daemon every reconnect fails. By
/// the time the dialog is answered the record has usually been set again behind
/// it. Left standing, that arming outlives the restart it asked for, and the
/// next window built asks all over again about a server that is already gone.
///
/// The reconnect that follows would eventually settle the record clean by
/// itself, through `ensure_running`. Doing it here closes the gap in between,
/// which is exactly wide enough for a window to open in.
fn land_handoff_return(generation: u64, outcome: HandoffReturn) -> anyhow::Result<()> {
    if generation != daemon_generation() {
        anyhow::bail!("the daemon was replaced again while this handoff was landing");
    }
    match outcome {
        HandoffReturn::Replaced(v) => {
            note_local_daemon(Some(v));
            settle_daemon_mismatch(None);
            Ok(())
        }
        HandoffReturn::CarriedOn(v) => {
            note_local_daemon(Some(v));
            anyhow::bail!("the daemon is still running its old build")
        }
        HandoffReturn::Mute => {
            note_local_daemon(None);
            anyhow::bail!("the daemon that came back does not answer the version handshake")
        }
    }
}

fn judge_handoff_return(probe: VersionProbe) -> HandoffReturn {
    match probe {
        VersionProbe::Speaks(v) if v.build == env!("CARGO_PKG_VERSION") => {
            HandoffReturn::Replaced(v)
        }
        VersionProbe::Speaks(v) => HandoffReturn::CarriedOn(v),
        VersionProbe::Legacy | VersionProbe::Unresponsive => HandoffReturn::Mute,
    }
}

/// Bring a daemon left behind by an in-place update onto this build, where
/// that costs nothing the user would notice — and ask first where it would.
///
/// An update replaces the app and relaunches the GUI; the daemon keeps running
/// from the old binary, by design, so the panes survive. On macOS that leaves
/// more than stale code behind: the daemon is its own responsible process (see
/// `responsibility`), and once the executable it started from has been
/// replaced on disk, the system stops attributing its shells to tty7. Every
/// Homebrew `node` or `python` in a pane gets `EHOSTUNREACH` on the local
/// network until the daemon starts again from the installed binary.
///
/// A handoff is that start without the cost: same pid, same ptys, same shells,
/// and the far side disclaims its responsibility afresh. So where the daemon
/// advertises one, it is asked for as a matter of course rather than left to
/// Settings — unless the daemon holds a pane the handoff would close, which is
/// a native-SSH pane (see `handoff`). Ending someone's session unasked at
/// launch is the one thing an update must not do, so that case is recorded
/// for the next window to put to the user ([`take_deferred_adoption`]), with
/// the same dialog Settings → Restart Server shows.
///
/// Everything else is left exactly as before — a daemon on this build already,
/// one that predates the handoff, Windows, or a handoff that was refused — and
/// that fallback is what Settings still offers the restart for. A protocol
/// mismatch is excluded like [`local_daemon_stale_build`] excludes it: that
/// one has its own prompt.
pub fn adopt_this_build() -> anyhow::Result<()> {
    // A debug build is someone's checkout, not an update: started against the
    // live config it would re-exec the daemon serving their real sessions
    // into `target/debug`, a binary the next build or worktree removal deletes.
    if cfg!(debug_assertions) {
        return Ok(());
    }
    let Some(build) = local_daemon_stale_build() else {
        return Ok(());
    };
    if !local_daemon_supports(crate::daemon::protocol::FEATURE_HANDOFF) {
        return Ok(());
    }
    if handoff_closes_panes() {
        log::info!(
            "daemon build {build} is not this build {}; it holds panes a handoff would close, \
             so the window asks first",
            env!("CARGO_PKG_VERSION")
        );
        if let Ok(mut slot) = DEFERRED_ADOPTION.lock() {
            *slot = Some(build);
        }
        return Ok(());
    }
    log::info!(
        "daemon build {build} is not this build {}; asking it to hand over in place",
        env!("CARGO_PKG_VERSION")
    );
    hand_off()
}

static DEFERRED_ADOPTION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The daemon build [`adopt_this_build`] stepped back from, for the next window
/// to put to the user. Taken once: a dismissed dialog is an answer, and
/// Settings keeps offering the restart.
pub fn take_deferred_adoption() -> Option<String> {
    DEFERRED_ADOPTION.lock().ok()?.take()
}

/// Whether the running daemon holds a live pane a handoff cannot carry.
///
/// The daemon decides that at the exec (`hand_over`), by whether the pane has a
/// pty here; the client can see the same thing through `QueryProcs`, whose
/// context says so (`local_pty`). "Yes" when the daemon cannot be asked or
/// cannot say — a build from before the context existed — because a wrong
/// "no" costs a session, and a wrong "yes" costs a dialog.
///
/// Whether a pty pane is broken this cannot see. The daemon refuses the whole
/// handoff for one, with every pane left as it was, so a "no" then costs a
/// refused handoff, not a session.
fn handoff_closes_panes() -> bool {
    let client = crate::client::PaneClient::local();
    let Ok(panes) = client.list() else {
        return true;
    };
    panes.iter().filter(|pane| pane.alive).any(|pane| {
        client
            .procs(pane.pane_id)
            .ok()
            .and_then(|procs| procs.context)
            .is_none_or(|context| !context.local_pty)
    })
}

/// Ask the running daemon to become this build without stopping.
///
/// It keeps its pid, its ptys and everything running on them; what it loses is
/// this connection, which its new image has never heard of. So the reply to a
/// handoff that worked is the socket closing, and an actual message back means
/// it did not happen.
///
/// Every reason this can fail leaves the daemon serving: an older daemon that
/// does not know the message, a platform with no `execve`, or a handoff the
/// daemon refused (a broken pty pane among the reasons) leaves its panes as
/// they were, and an `execve` that fails after the native-SSH panes were closed
/// leaves only those closed. Callers that only want the daemon to be on the
/// current build can fall back to [`restart`], which ends every pane. For
/// broken panes, which the error names, closing them lets the handoff go ahead
/// instead.
pub fn hand_off() -> anyhow::Result<()> {
    use std::io::Write as _;

    if !local_daemon_supports(crate::daemon::protocol::FEATURE_HANDOFF) {
        anyhow::bail!("the running daemon cannot replace itself in place");
    }
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("could not locate own executable: {e}"))?;

    let mut stream = transport::connect()?;
    // Past this point the daemon may be replaced at any moment, so every probe
    // already in flight is describing the image being retired. Moving the
    // generation here rather than after the exec is what makes those verdicts
    // land before this one does harmless.
    daemon_generation_moved();
    let generation = daemon_generation();
    ClientMsg::Handoff { exe: exe.clone() }.encode(&mut stream)?;
    stream.flush()?;

    let _ = stream.set_read_timeout(Some(HANDOFF_TIMEOUT));
    match crate::daemon::protocol::DaemonMsg::read(&mut stream) {
        // The far end is the new image, which never had this socket.
        Err(_) => {}
        Ok(crate::daemon::protocol::DaemonMsg::Error(why)) => {
            anyhow::bail!("the daemon refused to hand over: {why}")
        }
        Ok(other) => anyhow::bail!("unexpected daemon reply to Handoff: {other:?}"),
    }
    drop(stream);

    // The socket is rebound by the new image a moment after the exec. Until it
    // is, connecting fails the same way it would against no daemon at all —
    // which is exactly what `ensure_running` would misread as "start another
    // one", so the wait belongs here rather than there.
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(mut stream) = transport::connect() {
            return land_handoff_return(
                generation,
                judge_handoff_return(query_daemon_version(&mut stream)),
            );
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "the daemon did not start listening again at {} within {:?}{}",
                transport::endpoint_display(),
                STARTUP_TIMEOUT,
                seat_holder_note()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// How a stop of this config directory's daemon ([`stop_target`]) ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// Nobody holds the seat.
    Free,
    /// The daemon the stop was for is gone, and the pid here has claimed the
    /// seat since. It was not asked to stop, and was left alone.
    Replaced(u32),
    /// The seat is still held: by the daemon the stop was for, or by a
    /// process nobody can name.
    Held(Option<u32>),
    /// The seat is held by the pid here, which the stop found no name for
    /// when it began, and so did not reap: it may be the holder that could
    /// not be named then, or a daemon that has claimed the seat since.
    Unrecognised(u32),
}

impl Stopped {
    /// What to tell the user about a stop that did not leave the seat free,
    /// to follow an error message; empty for [`Stopped::Free`].
    pub fn note(self) -> String {
        match self {
            Stopped::Free => String::new(),
            Stopped::Replaced(pid) => {
                format!("; pid {pid} has claimed the server seat since, and was not asked to stop")
            }
            Stopped::Held(Some(pid)) => holder_note(pid),
            Stopped::Held(None) => unnamed_holder_note().to_string(),
            Stopped::Unrecognised(pid) => format!(
                "; the server seat is held by pid {pid}, which could not be named when the \
                 stop began and was not reaped: it may be the server that would not stop, \
                 or one started since — check it with `ps -p {pid}` before killing anything"
            ),
        }
    }
}

/// Stop this config directory's daemon ([`stop_target`], at the daemon that
/// holds its seat now). Returns whether the directory is free of a daemon by
/// the end. On Windows, where who holds the seat cannot be asked
/// (`singleton::seat`), always true.
pub fn stop() -> bool {
    stop_outcome() == Stopped::Free
}

/// [`stop`], saying how it ended.
pub fn stop_outcome() -> Stopped {
    stop_target(daemon_to_stop())
}

/// Stop this config directory's daemon: ask it, through its endpoint, and
/// reap `target` if it will not go — the seat holder the caller found
/// before deciding to stop it, if it found one. A daemon that claims the
/// seat after that was not asked to stop, and is left alone; choosing the
/// target once, where the decision is made, is what keeps it so.
///
/// On Windows `target` is not used: there is no seat to ask, only the
/// pidfile, and that is read here, just before the daemon is asked. A daemon
/// writes its pid after it opens its endpoint, so a record read any earlier
/// (before the caller asked for the version, say) can be a previous
/// daemon's while the request goes to the next one; the reap there would
/// then aim at the previous one, or at whatever has its pid now, and miss
/// the one that was asked.
pub fn stop_target(target: Option<u32>) -> Stopped {
    use std::io::Write as _;

    daemon_generation_moved();
    #[cfg(not(unix))]
    let target = {
        let _ = target;
        daemon_to_stop()
    };

    // The pid comes from before the daemon was asked to die: the endpoint
    // disappearing is not the same event as the process releasing its image
    // — the gap between them is exactly where an installer starts replacing
    // files that are still locked — and an old build's shutdown still deletes
    // the pidfile before the process is gone, so before is the last moment
    // the pid is guaranteed readable.
    let recorded = target.filter(|&pid| pid != std::process::id());

    // `connect_now`: a daemon that has stopped accepting must not hold the
    // stop up before it gets to the reap, which is what such a daemon needs.
    let mut asked = false;
    if let Ok(mut stream) = transport::connect_now()
        && ClientMsg::Shutdown.encode(&mut stream).is_ok()
    {
        let _ = stream.flush();
        asked = true;
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        while Instant::now() < deadline && transport::connect_now().is_ok() {
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    // Only a shutdown that was actually delivered earns this wait: it is the
    // time a daemon that stopped listening gets to finish releasing its
    // image. A daemon nobody could even connect to was never asked to die —
    // waiting on it is five seconds spent watching a survivor not move
    // (#667); the reap below has its own graceful SIGTERM window.
    if asked
        && let Some(pid) = recorded
        && !wait_for_recorded_exit(pid, PROCESS_EXIT_TIMEOUT)
    {
        log::warn!("daemon pid {pid} released its endpoint but has not exited yet");
    }

    // With the pid read at the top, not from the pidfile: a shutdown that got
    // as far as its cleanup deleted nothing we rely on here, but a build that
    // still removes the pidfile mid-shutdown — or one whose exit stalled after
    // the cleanup — would otherwise leave the reap with no pid to act on, and
    // the survivor holding the singleton lock against every later launch
    // (#653).
    reap_recorded_daemon(recorded);

    if remove_endpoint_if_unserved() {
        return Stopped::Free;
    }
    #[cfg(unix)]
    {
        use crate::daemon::singleton::Seat;
        match crate::daemon::singleton::seat_among(recorded.as_slice()) {
            Seat::Free => Stopped::Free,
            Seat::HeldBy(pid) => match recorded {
                Some(target) if target == pid => Stopped::Held(Some(pid)),
                Some(_) => Stopped::Replaced(pid),
                None => Stopped::Unrecognised(pid),
            },
            Seat::HeldByUnnamed => Stopped::Held(None),
        }
    }
    #[cfg(not(unix))]
    Stopped::Held(None)
}

/// The daemon [`stop`] is to stop, if it can be named: on unix the process
/// the kernel says holds this config directory's seat (`singleton::seat`),
/// and never what a record says alone — a stale record can name a pid the OS
/// has since given to another directory's daemon. On Windows the pidfile,
/// which the reap there checks by name.
pub fn daemon_to_stop() -> Option<u32> {
    daemon_to_stop_at(crate::daemon::singleton::seat())
}

/// [`daemon_to_stop`], for a seat the caller has looked at already: the
/// holder it names. A caller that decides whether to stop on what it sees
/// after that look (whether the daemon answers, say) passes the seat it saw
/// first, so that a daemon claiming the seat in between is not the one
/// chosen. On Windows `seat` cannot be asked, and the pidfile is read now
/// (and read again by [`stop_target`], which does not take this one).
pub fn daemon_to_stop_at(seat: crate::daemon::singleton::Seat) -> Option<u32> {
    // A seat holder is a real process whatever its number: a small pid
    // namespace gives a daemon 2, 3 or 4. A pidfile is only a record, and on
    // Windows the low numbers are the system's own.
    #[cfg(unix)]
    let pid = match seat {
        crate::daemon::singleton::Seat::HeldBy(pid) => Some(pid).filter(|&pid| pid > 1),
        _ => None,
    };
    #[cfg(not(unix))]
    let pid = {
        let _ = seat;
        pidfile::read().filter(|&pid| pid > 4)
    };
    pid.filter(|&pid| pid != std::process::id())
}

/// Whether a server answers at this config directory's endpoint by
/// `deadline`, asked again until then: a version handshake, its connect
/// failing at once rather than waiting ([`transport::connect_now`]; on
/// Windows a loopback connect, which has its own half-second bound) and the
/// rest of the exchange given only the time left. An answer says that a
/// server of a dialect that has the question serves the directory, not
/// which process it is.
pub fn answers_by(deadline: Instant) -> bool {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        if let Ok(mut stream) = transport::connect_now()
            && let VersionProbe::Speaks(_) =
                query_daemon_version_by(&mut stream, deadline.min(now + HANDSHAKE_TIMEOUT))
        {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// Removes the endpoint a daemon left behind, if no daemon holds this
/// directory's seat; returns whether none does. A held seat's endpoint is
/// that daemon's: one that has just claimed the seat, after the daemon this
/// stop ended, binds it, and unlinking it would leave that daemon serving
/// nobody.
fn remove_endpoint_if_unserved() -> bool {
    #[cfg(unix)]
    {
        // Under the free seat, so that no daemon can claim it and bind in
        // between; after a grace, for a holder that has only just died.
        let cleaned = crate::daemon::singleton::with_seat_free(|_| {
            if transport::endpoint_exists() {
                transport::remove_stale_endpoint();
            }
        });
        // Not taken: held, or the lock file could not be opened to take it.
        // Only the first means a daemon is still there.
        cleaned.is_some()
            || crate::daemon::singleton::seat() == crate::daemon::singleton::Seat::Free
    }
    #[cfg(not(unix))]
    {
        if transport::endpoint_exists() {
            transport::remove_stale_endpoint();
        }
        true
    }
}

/// Whether the recorded daemon process actually exited within `timeout`. The
/// endpoint file only says the daemon stopped listening; this is what says its
/// executable image is no longer mapped.
#[cfg(windows)]
fn wait_for_recorded_exit(pid: u32, timeout: Duration) -> bool {
    crate::daemon::winproc::wait_for_exit(pid, timeout)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn wait_for_recorded_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while process_alive(pid as libc::pid_t) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    true
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn wait_for_recorded_exit(_pid: u32, _timeout: Duration) -> bool {
    true
}

/// `recorded` is the seat holder the caller found before asking the daemon to
/// die, if it found one: the daemon to reap, and no other. One that has
/// claimed the seat since was not asked to stop and has done nothing to
/// deserve a reap.
///
/// Only the process holding this config directory's seat — proven so by the
/// kernel, not by a record (`singleton::seat`) — is ever signalled. A name is
/// not enough: every daemon is called `tty7-server` or close to it, and a pid
/// on record can have gone to another directory's daemon since. What this
/// gives up: a daemon that holds no seat — a build from before the seat, or
/// one that could not lock it — is left alone; one whose seat the kernel
/// cannot tie to a pid is left alone too, records and all.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reap_recorded_daemon(recorded: Option<u32>) {
    use crate::daemon::singleton::Seat;

    // `recorded` is asked about by name: an old build deletes its pidfile on
    // the way out, and a daemon stuck after that is otherwise unnamed.
    let pid = match crate::daemon::singleton::seat_among(recorded.as_slice()) {
        Seat::Free => {
            // Nothing serves this directory, so what the records name is
            // gone, or is not this directory's daemon.
            for pid in recorded.into_iter().chain(pidfile::read()) {
                if pid > 1 && pid != std::process::id() && process_alive(pid as libc::pid_t) {
                    log::warn!(
                        "pid {pid} is on record as this config directory's daemon but holds \
                         no seat here; leaving it alone"
                    );
                }
            }
            forget_daemon();
            return;
        }
        Seat::HeldByUnnamed => {
            // The pidfile may be the only thing left that names it: keep it.
            log::warn!(
                "this config directory's seat is held by a process that cannot be named; \
                 leaving it, and every record of it, alone"
            );
            return;
        }
        Seat::HeldBy(pid) => pid,
    };
    if pid == std::process::id() {
        return;
    }
    if recorded != Some(pid) {
        log::info!(
            "pid {pid} holds the seat now, and is not the daemon this was asked to stop; \
             leaving it alone"
        );
        return;
    }
    match process_identity(pid as libc::pid_t) {
        ProcessIdentity::OurDaemon => {
            log::warn!("reaping unreachable daemon (pid {pid}); its sessions will be hung up");
            if reap_seat_holder(pid) {
                forget_daemon();
            }
        }
        ProcessIdentity::Foreign => log::warn!(
            "pid {pid} holds this config directory's seat but is not named like a tty7 \
             server; leaving it alone"
        ),
        // Alive, holding the seat, unnameable. The pid is the only handle on
        // whatever this is (#667), so every record of it stays.
        ProcessIdentity::Unknown => log::warn!(
            "pid {pid} holds this config directory's seat but its executable cannot be \
             identified; leaving it alone"
        ),
    }
}

/// Clears the records of a daemon that is gone: the pidfile and the lock
/// file's pid, under the free seat (`singleton::with_seat_free`), so that
/// a daemon which has claimed the seat since keeps its own.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn forget_daemon() {
    let _ = crate::daemon::singleton::with_seat_free(|lock| {
        pidfile::remove();
        let _ = lock.set_len(0);
    });
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
enum ProcessIdentity {
    /// Named like a daemon of ours: safe to reap.
    OurDaemon,
    /// Named like something else: the recorded pid has been reused.
    Foreign,
    /// Alive, but neither its executable path nor its comm name is readable.
    Unknown,
}

/// What the process behind `pid` is, judged by name — by executable path
/// first, and by the kernel's comm name when the path is unreadable.
///
/// The path is unreadable in exactly the case the reap exists for: on macOS
/// `proc_pidpath` fails outright for a live process whose binary has been
/// deleted, which is every daemon still running through an update that
/// replaced the installation. The comm name is recorded at `exec` time and
/// survives the deletion on both platforms.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn process_identity(pid: libc::pid_t) -> ProcessIdentity {
    let named = process_path(pid)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| process_comm(pid));
    match named {
        Some(name) if is_reapable_daemon_name(&name) || is_installed_server_name(&name) => {
            ProcessIdentity::OurDaemon
        }
        Some(_) => ProcessIdentity::Foreign,
        None => ProcessIdentity::Unknown,
    }
}

/// A server installed onto a remote machine, named after the dialect it
/// speaks (`tty7-server-c12p6`, see `install::asset`). On Linux the comm name
/// keeps 15 bytes of it, `tty7-server-c12`, which still matches.
///
/// Any name with something after `tty7-server-` passes: the dialect is not
/// checked, and a binary of another program named that way would pass too.
/// The seat is what tells ours apart, not the name.
///
/// Only for [`process_identity`], whose callers have already established that
/// the process holds this config directory's seat: that is what makes an
/// older dialect's server, which a remote restart has to be able to stop, as
/// much ours as one of this build's names.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn is_installed_server_name(name: &str) -> bool {
    name.strip_prefix("tty7-server-")
        .is_some_and(|dialect| !dialect.is_empty())
}

#[cfg(target_os = "macos")]
fn process_comm(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    // 2 * MAXCOMLEN, the buffer libproc's own callers use; proc_name refuses
    // anything smaller.
    let mut buf = [0u8; 64];
    let len =
        unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

#[cfg(target_os = "linux")]
fn process_comm(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let comm = comm.trim();
    (!comm.is_empty()).then(|| comm.to_string())
}

/// SIGTERM, then SIGKILL, the daemon holding this directory's seat. Whether
/// it has let the seat go by the end.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reap_seat_holder(pid: u32) -> bool {
    let process = pid as libc::pid_t;
    if signal_and_await_exit(process, libc::SIGTERM, REAP_TERM_TIMEOUT) {
        return true;
    }
    // Asked again before the kill: the daemon may have exited at the last
    // moment and its pid gone to another process since. Asked about by
    // name, so that a holder whose records are gone is still found.
    if crate::daemon::singleton::seat_among(&[pid]) != crate::daemon::singleton::Seat::HeldBy(pid) {
        return true;
    }
    if !matches!(
        process_identity(pid as libc::pid_t),
        ProcessIdentity::OurDaemon
    ) {
        log::warn!(
            "pid {pid} holds the seat but is no longer named like a tty7 server; not killing it"
        );
        return false;
    }
    if signal_and_await_exit(process, libc::SIGKILL, REAP_KILL_TIMEOUT) {
        return true;
    }
    log::error!("daemon pid {pid} survived SIGKILL; leaving it behind");
    false
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn signal_and_await_exit(pid: libc::pid_t, sig: libc::c_int, timeout: Duration) -> bool {
    unsafe { libc::kill(pid, sig) };
    wait_for_recorded_exit(pid as u32, timeout)
}

/// Whether `pid` is a process that still exists — where a zombie does not
/// count. A zombie answers `kill(pid, 0)` like the living, but it holds no
/// lock, no endpoint and no image, and no signal can end it: counting it
/// alive made the reap SIGTERM-then-SIGKILL a corpse for the full eight
/// seconds of both timeouts before giving up on it. Older GUI builds did
/// not wait on their daemon children, so those can remain zombies.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn process_alive(pid: libc::pid_t) -> bool {
    let exists = unsafe { libc::kill(pid, 0) == 0 };
    exists && !is_zombie(pid)
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: libc::pid_t) -> bool {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        )
    };
    if got == size {
        return info.pbi_status == libc::SZOMB;
    }
    // Measured, not assumed: for a zombie this call fails outright while
    // `kill(pid, 0)` still succeeds — unlike a live process with a deleted
    // executable, whose state (though not its path) stays readable. A pid we
    // may signal but cannot introspect is a corpse.
    true
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: libc::pid_t) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        // Readable state is the same boundary as on macOS: signalable but
        // not introspectable is a corpse, not a daemon.
        return true;
    };
    // The state field follows the comm's closing paren — the comm itself may
    // contain spaces and parens.
    stat.rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
}

#[cfg(windows)]
fn reap_recorded_daemon(recorded: Option<u32>) {
    use crate::daemon::winproc;

    let Some(pid) = recorded.or_else(pidfile::read) else {
        return;
    };
    if pid <= 4 || pid == std::process::id() {
        pidfile::remove();
        return;
    }
    let procs = winproc::snapshot();
    let matches = procs
        .iter()
        .find(|p| p.pid == pid)
        .is_some_and(|entry| is_reapable_daemon_name(&entry.name));
    if matches {
        log::warn!("reaping unreachable daemon (pid {pid}); its sessions will be hung up");
        // One deadline across the whole tree: this runs synchronously before
        // the first window exists, and a crash that left many hosts behind
        // must not multiply the wait by their count.
        let mut targets = winproc::descendants(&procs, pid);
        targets.push(pid);
        winproc::terminate_and_wait_all(&targets, Instant::now() + REAP_WAIT_TIMEOUT);
    }
    pidfile::remove();
}

#[cfg(windows)]
const REAP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Stops the daemon and then makes the installation directory actually
/// replaceable, which is more than `stop` alone can promise: a daemon that
/// died without cleaning up leaves its ConPTY hosts (OpenConsole.exe) running,
/// orphaned, each holding the installed image open — invisible to the pidfile
/// and fatal to any installer's `DeleteFile`.
///
/// Terminates every process whose executable lives under `install_dir`
/// (except the caller), then waits until the replaceable images there can be
/// opened for writing. An error names what is still locked, so the update log
/// finally says *why* an upgrade could not replace its files.
#[cfg(windows)]
pub fn stop_for_update(install_dir: &Path) -> Result<(), String> {
    use crate::daemon::winproc;

    stop();

    let deadline = Instant::now() + UPDATE_CLEAR_TIMEOUT;
    let holdouts = winproc::processes_running_from(install_dir);
    for &pid in &holdouts {
        log::warn!(
            "terminating pid {pid} still running from {}",
            install_dir.display()
        );
    }
    winproc::terminate_and_wait_all(&holdouts, deadline);

    wait_until_images_unlocked(install_dir, deadline)
}

#[cfg(windows)]
const UPDATE_CLEAR_TIMEOUT: Duration = Duration::from_secs(10);

/// Waits until every .exe and .dll directly in `dir` can be opened for
/// writing — the same access an installer needs to replace it. Only the top
/// level: that is where the locked images (tty7-app.exe, OpenConsole.exe,
/// conpty.dll) live, and a recursive sweep would stall on unrelated content.
#[cfg(windows)]
fn wait_until_images_unlocked(dir: &Path, deadline: Instant) -> Result<(), String> {
    // Never probe our own image: the legitimate callers run from a staged
    // copy outside `dir`, but if someone invokes the *installed* binary with
    // this flag, its own image can never open for writing and the wait would
    // only ever time out.
    let own = std::env::current_exe().and_then(std::fs::canonicalize).ok();
    let images: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|error| format!("reading {}: {error}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll")
                })
        })
        .filter(|path| {
            // Excluding takes a positive identification: a candidate that
            // cannot be canonicalized (delete-pending, held by a scanner) is
            // a lock to wait out, not ours to skip.
            !own.as_deref()
                .is_some_and(|own| std::fs::canonicalize(path).is_ok_and(|path| path == own))
        })
        .collect();

    let mut locked: Vec<&PathBuf> = images.iter().collect();
    loop {
        locked.retain(|path| std::fs::OpenOptions::new().write(true).open(path).is_err());
        if locked.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let names: Vec<String> = locked
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .collect();
            return Err(format!(
                "these files in {} are still in use by another process: {}",
                dir.display(),
                names.join(", ")
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn reap_recorded_daemon(_recorded: Option<u32>) {}

fn spawn_detached() -> anyhow::Result<()> {
    daemon_generation_moved();
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("could not locate own executable: {e}"))?;

    let config_dir = config::config_dir_path();

    // Some Windows shell brokers enforce Redirection Trust on processes they
    // launch. An ordinary child inherits it and cannot traverse Scoop's
    // user-created `current` junctions. The policy cannot be relaxed in place,
    // so create the daemon through the clean interactive desktop shell only
    // when the enforcing bit is actually present.
    #[cfg(windows)]
    if windows::redirection_trust_enforced() {
        let mut args = vec![std::ffi::OsString::from("--daemon")];
        if let Some(dir) = &config_dir {
            args.push(std::ffi::OsString::from("--config-dir"));
            args.push(dir.as_os_str().to_owned());
        }
        match windows::spawn_detached_with_clean_parent(&exe, &args) {
            Ok(()) => return Ok(()),
            // The clean parent is unavailable whenever there is no interactive
            // Explorer to borrow — it is restarting, the shell was replaced, or
            // the session has no desktop at all. Losing it only costs junction
            // traversal inside the shells, so degrade to the ordinary path
            // instead of refusing to start tty7 at all.
            Err(error) => log::warn!(
                "could not spawn the daemon through the Windows desktop shell while \
                 Redirection Trust is enforced ({error}); falling back to the ordinary \
                 path, where Scoop-style junctions may be unreachable"
            ),
        }
    }

    let mut cmd = Command::new(exe);
    cmd.arg("--daemon");

    if let Some(dir) = config_dir {
        cmd.arg("--config-dir").arg(dir);
    }

    if let Some(shell) = detect_parent_shell() {
        cmd.env(crate::daemon::DETECTED_SHELL_ENV, shell);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    detach(&mut cmd);

    match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            log::info!("daemon child spawned; child_pid={pid}");
            // Reap our child and preserve signal/exit status while this launcher
            // is alive. The daemon remains independent when the GUI quits.
            if let Err(e) = std::thread::Builder::new()
                .name("tty7-daemon-exit".into())
                .spawn(move || match child.wait() {
                    Ok(status) if status.success() => {
                        log::info!("daemon child exited; child_pid={pid} status={status}")
                    }
                    Ok(status) => log::error!(
                        "daemon child exited abnormally; child_pid={pid} status={status}"
                    ),
                    Err(e) => log::warn!("daemon child wait failed; child_pid={pid}: {e}"),
                })
            {
                log::warn!("could not monitor daemon child pid={pid}: {e}");
            }
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!("failed to spawn daemon process: {e}")),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn detect_parent_shell() -> Option<PathBuf> {
    process_path(unsafe { libc::getppid() }).filter(|path| is_supported_shell(path))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn detect_parent_shell() -> Option<PathBuf> {
    None
}

#[cfg(any(unix, test))]
fn is_supported_shell(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "zsh"
            | "bash"
            | "fish"
            | "nu"
            | "nu.exe"
            | "pwsh"
            | "powershell"
            | "powershell.exe"
            | "pwsh.exe"
    )
}

#[cfg(target_os = "macos")]
fn process_path(pid: libc::pid_t) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len =
        unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    Some(PathBuf::from(
        String::from_utf8_lossy(&buf[..len as usize]).into_owned(),
    ))
}

#[cfg(target_os = "linux")]
fn process_path(pid: libc::pid_t) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(PathBuf::from(strip_deleted_marker(
        path.to_string_lossy().into_owned(),
    )))
}

/// A deleted executable's `/proc/<pid>/exe` reads as "/path/name (deleted)".
/// The marker is the kernel's, not part of the name — left in place it made a
/// replaced daemon read as foreign, which dropped its record without reaping
/// it (#667).
#[cfg(any(target_os = "linux", test))]
fn strip_deleted_marker(path: String) -> String {
    match path.strip_suffix(" (deleted)") {
        Some(stripped) => stripped.to_string(),
        None => path,
    }
}

/// Starts a child of the daemon the way the daemon itself was started: in no
/// console and with no window, which on Windows is the difference between a
/// background helper and a console flashing up. The mobile gateway is one.
pub(crate) fn detach_child(cmd: &mut Command) {
    detach(cmd);
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// How the daemon is created: no console of its own, and no window.
///
/// Deliberately without `CREATE_NEW_PROCESS_GROUP`. That flag disables Ctrl+C
/// for the whole new group, and Windows hands the resulting "ignore Ctrl+C"
/// process state down to every descendant — which for the daemon means every
/// ConPTY shell it spawns, and everything those shells run. It bought nothing
/// either: `DETACHED_PROCESS` already leaves the daemon with no console, so no
/// console control event could reach it in the first place. Keeping it cost
/// every pane its Ctrl+C (#451, #314).
///
/// Public because `tty7-cli` launches the headless `tty7-server` the same way,
/// and that server spawns panes too: the two detach paths agreeing is the whole
/// point of the constant.
#[cfg(windows)]
pub const DAEMON_CREATION_FLAGS: u32 = DETACHED_PROCESS | CREATE_NO_WINDOW;

#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Named only so the tests can say which bit must stay out of the flags above.
#[cfg(all(windows, test))]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;

    cmd.creation_flags(DAEMON_CREATION_FLAGS);
}

#[cfg(all(test, windows))]
mod ctrl_c_flag_tests {
    use super::*;

    /// `CREATE_NEW_PROCESS_GROUP` disables Ctrl+C for every process in the new
    /// group, and the daemon's group is every pane shell it ever spawns. Both
    /// spawn paths — the ordinary one and the Redirection Trust detour — have to
    /// stay clear of it or #451 and #314 come straight back.
    #[test]
    fn the_daemon_is_never_created_into_a_ctrl_c_free_process_group() {
        assert_eq!(
            DAEMON_CREATION_FLAGS & CREATE_NEW_PROCESS_GROUP,
            0,
            "the daemon must not disable Ctrl+C for everything it spawns"
        );
        assert_eq!(
            DAEMON_CREATION_FLAGS,
            DETACHED_PROCESS | CREATE_NO_WINDOW,
            "the daemon still wants no console and no window"
        );

        assert_eq!(
            windows::SPAWN_FLAGS & CREATE_NEW_PROCESS_GROUP,
            0,
            "the clean-parent spawn path must not reintroduce the group either"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_spawn_tests {
    use super::*;
    use std::mem::size_of;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::System::Threading::{
        ProcessRedirectionTrustPolicy, SetProcessMitigationPolicy,
    };

    const INNER_ENV: &str = "TTY7_REDIRECTION_TRUST_INNER";
    const CLEAN_PARENT_ENV: &str = "TTY7_REDIRECTION_TRUST_CLEAN_PARENT";
    const PROBE_RESULT_ENV: &str = "TTY7_REDIRECTION_TRUST_PROBE_RESULT";
    const TEST_NAME: &str =
        "daemon::spawn::windows_spawn_tests::daemon_spawn_does_not_inherit_redirection_trust";

    /// Redirection Trust cannot be disabled after it is enforced, so the outer
    /// test delegates the destructive policy change to a short-lived copy of
    /// the test executable. This keeps the remaining test process clean.
    #[test]
    fn daemon_spawn_does_not_inherit_redirection_trust() {
        // A probe process reports both its inherited policy and whether it can
        // traverse the fixture. Checking the policy directly keeps this test
        // deterministic on elevated CI runners, whose own junctions may remain
        // trusted even while Redirection Trust is enforced.
        if let Some(result) = std::env::var_os(PROBE_RESULT_ENV) {
            let result = PathBuf::from(result);
            let junction_probe = result
                .parent()
                .expect("probe result has a fixture directory")
                .join("current")
                .join("probe.txt");
            let verdict = if windows::redirection_trust_enforced() {
                "ENFORCED"
            } else if junction_probe.exists() {
                "CLEAN_OK"
            } else {
                "CLEAN_BLOCKED"
            };
            std::fs::write(result, verdict).expect("write mitigation probe verdict");
            return;
        }

        if std::env::var_os(INNER_ENV).is_none() {
            let output = Command::new(std::env::current_exe().expect("locate test executable"))
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(INNER_ENV, "1")
                .env(CLEAN_PARENT_ENV, std::process::id().to_string())
                .output()
                .expect("spawn isolated mitigation test process");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "isolated mitigation test failed:\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            // libtest exits 0 when `--exact` matches nothing, so a stale
            // TEST_NAME would turn this whole regression into a silent pass.
            assert!(
                stdout.contains("1 passed"),
                "the isolated mitigation test must actually run; TEST_NAME is probably stale:\n{stdout}"
            );
            return;
        }

        let clean_parent_pid: u32 = std::env::var(CLEAN_PARENT_ENV)
            .expect("clean parent pid")
            .parse()
            .expect("clean parent pid is numeric");

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tty7-redirection-trust-{}-{unique}",
            std::process::id()
        ));
        let target = root.join("version");
        let junction = root.join("current");
        let inherited_result = root.join("inherited-result.txt");
        let result = root.join("result.txt");
        let batch = root.join("junction probe.cmd");
        std::fs::create_dir_all(&target).expect("create junction target");
        std::fs::write(target.join("probe.txt"), b"ok").expect("write junction probe");

        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let linked = Command::new(&comspec)
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .status()
            .expect("create junction fixture");
        assert!(linked.success(), "mklink must create the junction fixture");

        let mut policy = 1u32;
        // SAFETY: The DWORD buffer exactly matches the Windows policy layout,
        // and only this disposable inner test process receives the policy.
        let enabled = unsafe {
            SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                (&raw mut policy).cast(),
                size_of::<u32>(),
            )
        };
        assert!(
            enabled != 0,
            "enable Redirection Trust: {}",
            io::Error::last_os_error()
        );
        assert!(
            windows::redirection_trust_enforced(),
            "tty7 must detect the enforcing policy before selecting the alternate spawn path"
        );

        // First prove that an ordinary child inherits the enforced policy.
        // This is the red-capable half of the regression and does not depend on
        // how Windows classifies the junction created by the current account.
        let inherited = Command::new(std::env::current_exe().expect("locate test executable"))
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(PROBE_RESULT_ENV, &inherited_result)
            .status()
            .expect("spawn ordinary mitigation probe");
        assert!(inherited.success(), "ordinary mitigation probe must run");
        assert_eq!(
            std::fs::read_to_string(&inherited_result)
                .expect("read inherited mitigation verdict")
                .trim(),
            "ENFORCED",
            "an ordinary child must demonstrate the policy inheritance that the alternate spawn path removes"
        );

        // The clean helper inherits INNER_ENV from this disposable process. A
        // batch wrapper adds the result path before launching another copy of
        // the test executable, whose first branch records its actual policy.
        let test_exe = std::env::current_exe().expect("locate test executable");
        let script = format!(
            "@echo off\r\nset \"{PROBE_RESULT_ENV}={}\"\r\n\"{}\" --exact \"{TEST_NAME}\" --nocapture\r\n",
            result.display(),
            test_exe.display(),
        );
        std::fs::write(&batch, script).expect("write mitigation probe batch");

        windows::spawn_detached_with_parent(
            Path::new(&comspec),
            &[
                std::ffi::OsString::from("/d"),
                std::ffi::OsString::from("/c"),
                batch.as_os_str().to_owned(),
            ],
            clean_parent_pid,
        )
        .expect("spawn mitigation probe through clean logical parent");

        let deadline = Instant::now() + Duration::from_secs(5);
        while !result.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }

        let verdict = std::fs::read_to_string(&result).unwrap_or_else(|_| "MISSING".into());
        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            verdict.trim(),
            "CLEAN_OK",
            "a tty7 daemon child must drop the inherited policy and retain access to user-created junctions"
        );
    }
}

#[cfg(test)]
mod exe_name_tests {
    use super::*;

    #[test]
    fn every_legitimate_daemon_name_is_reapable_with_and_without_exe() {
        for name in [
            "tty7-app",
            "tty7-server",
            "tty7",
            "tty7-app.exe",
            "tty7-server.exe",
            "tty7.exe",
        ] {
            assert!(is_reapable_daemon_name(name), "{name} is a daemon of ours");
        }
    }

    #[test]
    fn the_current_executable_name_remains_reapable() {
        let own = std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            is_reapable_daemon_name(&own),
            "{own} launched this process and must stay in the set"
        );
    }

    #[test]
    fn foreign_process_names_are_never_reapable() {
        for name in [
            "explorer.exe",
            "sleep",
            "tty7d",
            "nottty7",
            "tty7-app2",
            "tty7.",
            "",
        ] {
            assert!(
                !is_reapable_daemon_name(name),
                "{name:?} must be protected from the reap"
            );
        }
    }

    /// A seat holder's name is checked by `process_identity`, which also takes
    /// the servers a remote install names after their dialect, an older
    /// dialect's included, and the 15 bytes of one Linux keeps as its comm.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn an_installed_servers_dialect_name_is_ours_when_it_holds_the_seat() {
        for name in ["tty7-server-c12p6", "tty7-server-c9p9", "tty7-server-c12"] {
            assert!(is_installed_server_name(name), "{name}");
        }
        for name in [
            "tty7-server-",
            "tty7-server",
            "tty7-serverx",
            "x-tty7-server-c1p1",
        ] {
            assert!(!is_installed_server_name(name), "{name:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_matches_daemon_names_case_insensitively() {
        assert!(is_reapable_daemon_name("TTY7-APP.EXE"));
        assert!(is_reapable_daemon_name("Tty7-Server"));
        assert!(is_reapable_daemon_name("TTY7"));
    }

    /// The kernel's " (deleted)" marker on a replaced executable is not part
    /// of its name; treating it as one made an updated-under daemon read as
    /// foreign, which dropped its record without reaping it (#667).
    #[test]
    fn the_deleted_marker_is_not_part_of_a_process_name() {
        assert_eq!(
            strip_deleted_marker("/opt/tty7/tty7-server (deleted)".into()),
            "/opt/tty7/tty7-server"
        );
        assert_eq!(
            strip_deleted_marker("/opt/tty7/tty7-server".into()),
            "/opt/tty7/tty7-server"
        );
        // Only the trailing marker is the kernel's.
        assert_eq!(
            strip_deleted_marker("/tmp/x (deleted)/tty7-server".into()),
            "/tmp/x (deleted)/tty7-server"
        );
    }

    /// A zombie answers `kill(pid, 0)` like the living but holds nothing and
    /// cannot be signalled dead; counting it alive made the reap spend both
    /// kill timeouts on a corpse. The GUI never waits on the daemons it
    /// spawns, so this is the ordinary afterlife of a crashed daemon.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_zombie_is_not_an_alive_process() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id() as libc::pid_t;
        // It has exited; nobody has waited: a zombie, once the exit lands.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !is_zombie(pid) {
            assert!(
                Instant::now() < deadline,
                "the unwaited child must read as a zombie"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            unsafe { libc::kill(pid, 0) == 0 },
            "a zombie still answers signal 0 — that is the trap"
        );
        assert!(
            !process_alive(pid),
            "a corpse is not a process the reap can act on"
        );
        let _ = child.wait();
    }

    /// The comm fallback is what identifies a daemon whose executable path is
    /// unreadable — on macOS `proc_pidpath` fails outright once the binary is
    /// deleted. This process is alive and its own comm must resolve.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_live_process_resolves_its_own_comm_name() {
        let comm = process_comm(std::process::id() as libc::pid_t)
            .expect("this process is alive; its comm name must be readable");
        assert!(!comm.is_empty());
    }

    #[test]
    fn strip_exe_suffix_only_strips_a_trailing_exe() {
        assert_eq!(strip_exe_suffix("tty7-app.exe"), "tty7-app");
        assert_eq!(strip_exe_suffix("tty7-app.EXE"), "tty7-app");
        assert_eq!(strip_exe_suffix("tty7-app"), "tty7-app");
        assert_eq!(strip_exe_suffix(".exe"), "");
        assert_eq!(strip_exe_suffix("exe"), "exe");
    }

    #[test]
    fn supported_shell_detection_matches_shell_basenames_only() {
        assert!(is_supported_shell(Path::new("/opt/homebrew/bin/fish")));
        assert!(is_supported_shell(Path::new("/bin/zsh")));
        assert!(is_supported_shell(Path::new("/usr/bin/bash")));
        assert!(is_supported_shell(Path::new("/opt/homebrew/bin/nu")));
        assert!(is_supported_shell(Path::new("/portable/Nu.EXE")));
        assert!(!is_supported_shell(Path::new(
            "/Applications/kitty.app/kitty"
        )));
        assert!(!is_supported_shell(Path::new("/usr/bin/omp")));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::daemon::control::CONTROL_VERSION;
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_missing_pidfile_is_not_a_dead_daemon() {
        let dead = |_| false;
        let alive = |_| true;

        // The case the caller has to keep handling itself: no pidfile is no
        // evidence. The daemon may have died between `transport::bind` (which
        // writes daemon.port) and `pidfile::write_current`, or never managed
        // the write at all — a refused connect is then the only signal that
        // the endpoint file is stale, and skipping the cleanup on it leaves
        // the spawn poll paying the refusal delay this whole path exists to
        // avoid.
        assert!(!recorded_daemon_is_dead_with(None, dead));

        // A recorded pid the OS has handed to something else is likewise not
        // evidence of death — it is alive, just not ours. `reap_recorded_daemon`
        // is what checks the executable before killing anything.
        assert!(!recorded_daemon_is_dead_with(Some(4242), alive));

        // Our own pid: an in-process daemon, so certainly not dead.
        assert!(!recorded_daemon_is_dead_with(
            Some(std::process::id()),
            dead
        ));

        // Reserved low pids are never a daemon of ours; refuse to call them
        // dead so nothing downstream reaps them.
        for reserved in [0, 1, 4] {
            assert!(
                !recorded_daemon_is_dead_with(Some(reserved), dead),
                "pid {reserved} must never be treated as our dead daemon"
            );
        }

        // The one case that is evidence: a plausible pid that is gone.
        assert!(recorded_daemon_is_dead_with(Some(4242), dead));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reap_guard_rejects_a_live_process_of_another_executable() {
        // By path: a PATH with GNU coreutils first resolves `sleep` to `gsleep`.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as libc::pid_t;

        assert!(process_alive(pid), "the sleep child is alive and ours");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let basename = process_path(pid).and_then(|p| p.file_name().map(|n| n.to_os_string()));
            if basename == Some("sleep".into()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "process_path resolves an arbitrary pid, not just our parent \
                 (still {basename:?} after 5s)"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            matches!(process_identity(pid), ProcessIdentity::Foreign),
            "sleep must read as a foreign process — OurDaemon would mean the reap \
             could kill it, Unknown would mean its record is never cleared"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// Checks the environment the suite runs in, not the code. A process
    /// started with SIGTERM blocked passes that on to every child `Command`
    /// spawns, so the test below would fail with nothing wrong in the code.
    /// A shell in a pane of a daemon older than `daemon::sigterm` carries that
    /// daemon's blocked SIGTERM.
    /// `scripts/test.sh` starts the suite unblocked; this says so plainly
    /// when something else did not.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_suite_runs_with_sigterm_unblocked() {
        let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut blocked) };
        assert_eq!(rc, 0, "pthread_sigmask could not read the mask");
        assert_eq!(
            unsafe { libc::sigismember(&blocked, libc::SIGTERM) },
            0,
            "this test process started with SIGTERM blocked, so every child it \
             spawns ignores TERM and the signal tests fail for no fault of the \
             code — run the suite through scripts/test.sh"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn signal_and_await_exit_observes_the_death_it_caused() {
        // By path: a PATH with GNU coreutils first resolves `sleep` to `gsleep`.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as libc::pid_t;
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        assert!(
            signal_and_await_exit(pid, libc::SIGTERM, std::time::Duration::from_secs(5)),
            "the child must be seen exiting within the grace window"
        );
        assert!(!process_alive(pid), "and be gone afterwards");
        reaper.join().unwrap();
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn process_alive_is_false_once_the_process_is_gone() {
        // By path: a PATH with GNU coreutils first resolves `sleep` to `gsleep`.
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as libc::pid_t;
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!process_alive(pid));
    }

    #[test]
    fn version_handshake_reads_a_matching_reply() {
        use crate::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion, PROTOCOL_VERSION};

        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let msg = ClientMsg::read(&mut daemon).unwrap();
            assert_eq!(msg, ClientMsg::Version);
            DaemonMsg::Version(DaemonVersion {
                protocol: PROTOCOL_VERSION,
                build: "test".into(),
                features: Vec::new(),
                instance: "inst-test".into(),
            })
            .encode(&mut daemon)
            .unwrap();
        });

        match query_daemon_version(&mut client) {
            VersionProbe::Speaks(got) => {
                assert_eq!(got.protocol, PROTOCOL_VERSION);
                assert_eq!(got.build, "test");
            }
            other => panic!("a live daemon must answer, got {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn version_handshake_treats_a_hangup_as_legacy() {
        use crate::daemon::protocol::ClientMsg;

        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let _ = ClientMsg::read(&mut daemon);
            drop(daemon);
        });

        assert_eq!(query_daemon_version(&mut client), VersionProbe::Legacy);
        server.join().unwrap();
    }

    #[test]
    fn version_handshake_treats_silence_as_unresponsive() {
        let (mut client, daemon) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert_eq!(
            query_daemon_version(&mut client),
            VersionProbe::Unresponsive
        );
        assert!(start.elapsed() >= HANDSHAKE_TIMEOUT);
        drop(daemon);
    }

    /// A control server on one end of a pair, answering the handshake with
    /// `control_version` and nothing else.
    fn control_peer_speaking(
        version: u32,
        build: &'static str,
    ) -> (UnixStream, std::thread::JoinHandle<()>) {
        use crate::daemon::control::{ControlClientMsg, ControlHelloOk, ControlServerMsg};

        let (client, mut server) = UnixStream::pair().unwrap();
        let joined = std::thread::spawn(move || {
            let _ = ControlClientMsg::read(&mut server);
            let _ = ControlServerMsg::HelloOk(ControlHelloOk {
                control_version: version,
                protocol_version: PROTOCOL_VERSION,
                build: build.to_string(),
                separator: '/',
                home: "/home/test".into(),
                features: Vec::new(),
                instance: "test".into(),
            })
            .encode(&mut server);
        });
        (client, joined)
    }

    #[test]
    fn an_older_control_dialect_is_named_even_though_the_pane_protocol_agrees() {
        let (client, peer) = control_peer_speaking(CONTROL_VERSION - 1, "26.7.7-nightly");
        let DialectAnswer::Refuses(refusal) = dialect_of(&client) else {
            panic!("a dialect a version behind is a mismatch")
        };
        assert_eq!(refusal.peer, CONTROL_VERSION - 1);
        assert_eq!(refusal.ours, CONTROL_VERSION);
        assert_eq!(
            refusal.peer_build, "26.7.7-nightly",
            "the prompt names the build the user has to restart"
        );
        peer.join().unwrap();
    }

    /// A daemon left behind by a *newer* build is just as unreachable, and the
    /// refusal has to carry which side is ahead — the prompt reads the two
    /// numbers to decide whether to tell the user to restart or to update.
    #[test]
    fn a_newer_control_dialect_is_a_mismatch_too_and_says_which_side_is_ahead() {
        let (client, peer) = control_peer_speaking(CONTROL_VERSION + 1, "26.9.0-nightly");
        let DialectAnswer::Refuses(refusal) = dialect_of(&client) else {
            panic!("a dialect a version ahead is a mismatch")
        };
        assert!(
            refusal.peer > refusal.ours,
            "the peer is ahead and the refusal must show it: {refusal:?}"
        );
        peer.join().unwrap();
    }

    #[test]
    fn a_server_of_our_own_dialect_is_not_a_mismatch() {
        let (client, peer) = control_peer_speaking(CONTROL_VERSION, "26.8.2-nightly");
        assert!(
            matches!(dialect_of(&client), DialectAnswer::Agrees),
            "a server that answered with our own number is the one answer that clears the record"
        );
        peer.join().unwrap();
    }

    #[test]
    fn a_control_socket_that_says_nothing_is_left_alone() {
        let (client, peer) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
        assert!(
            matches!(dialect_of(&client), DialectAnswer::Silent),
            "a server still coming up must be reported as neither the wrong version nor \
             the right one — reading it as agreement is what wipes a live refusal"
        );
        drop(peer);
    }

    #[test]
    fn connect_to_stale_socket_path_fails() {
        let dir = std::env::temp_dir().join(format!("tty7-spawn-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.sock");
        let err = UnixStream::connect(&path).unwrap_err();
        assert!(matches!(
            err.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod mismatch_record_tests {
    use super::*;
    use crate::daemon::control::DialectRefusal;

    fn answering(protocol: u32, build: &str) -> VersionProbe {
        VersionProbe::Speaks(DaemonVersion {
            protocol,
            build: build.to_string(),
            features: Vec::new(),
            instance: "test-instance".to_string(),
        })
    }

    fn agrees() -> DialectAnswer {
        DialectAnswer::Agrees
    }

    fn refuses() -> DialectAnswer {
        DialectAnswer::Refuses(DialectRefusal {
            peer_build: "26.8.4-nightly.202608251825".to_string(),
            peer: 7,
            ours: 8,
        })
    }

    fn says_nothing() -> DialectAnswer {
        DialectAnswer::Silent
    }

    /// The record says what the daemon running *now* is, so a clean probe has
    /// to be able to overturn it — not merely decline to add to it.
    ///
    /// The prompt is armed from `ensure_running`, and `ensure_running` is the
    /// first thing every control-link reconnect attempt does. A mismatched
    /// daemon fails that connect, so the link backs off and retries, arming the
    /// prompt again each time round — including in the seconds the user spends
    /// reading the dialog it already opened. Restart the daemon and it is fine,
    /// but that last arming outlived the restart, and the next window built
    /// took it and asked a second time about a server that no longer exists.
    #[test]
    fn a_probe_that_finds_the_daemon_ours_overturns_an_earlier_mismatch() {
        let verdict = judge_probe(answering(PROTOCOL_VERSION, "1.0.0"), agrees)
            .expect("a daemon that answers the handshake is not a stale endpoint");
        assert!(
            matches!(verdict.mismatch, MismatchVerdict::Clear),
            "a daemon that agrees on both versions must wipe the record, not leave \
             an earlier probe's verdict standing"
        );
    }

    /// The half of the handshake that lives on the other socket. Panes work,
    /// every machine-tree call is refused, and the window opens with no tabs.
    #[test]
    fn a_refused_control_dialect_is_a_mismatch_even_when_the_protocol_agrees() {
        let verdict = judge_probe(answering(PROTOCOL_VERSION, "old"), refuses)
            .expect("the daemon answered; it is not stale");
        assert!(
            matches!(verdict.mismatch, MismatchVerdict::Found(DaemonMismatch::Dialect(r)) if r.peer == 7),
            "the dialect refusal has to reach the prompt, carrying the peer's number"
        );
    }

    /// The other half of the same socket: it did not answer at all.
    ///
    /// Not a mismatch and not a clean bill either. Reading silence as agreement
    /// is how a dialect refusal that a control link had already met gets wiped
    /// by a probe that merely failed to ask, leaving the next window to open
    /// empty with nothing on screen to explain it.
    #[test]
    fn a_silent_control_socket_leaves_an_earlier_verdict_standing() {
        let verdict = judge_probe(answering(PROTOCOL_VERSION, "old"), says_nothing)
            .expect("the pane endpoint answered; it is not stale");
        assert!(
            matches!(verdict.mismatch, MismatchVerdict::Unchanged),
            "a control socket that never answered has agreed to nothing"
        );
        assert!(
            verdict.version.is_some(),
            "the pane protocol still answered, so the daemon is still the one to \
             remember for feature checks"
        );
    }

    /// A build that differs is not by itself a mismatch: its panes still speak
    /// this protocol, and killing them to even up a version string is the
    /// upgrade that costs the user their session for nothing.
    #[test]
    fn a_different_build_on_the_agreed_protocol_is_not_a_mismatch() {
        let verdict = judge_probe(
            answering(PROTOCOL_VERSION, "26.8.4-nightly.202608251825"),
            agrees,
        )
        .expect("the daemon answered; it is not stale");
        assert!(
            matches!(verdict.mismatch, MismatchVerdict::Clear),
            "only the version numbers decide; a build string that differs is left alone"
        );
    }

    #[test]
    fn a_disagreeing_pane_protocol_is_a_mismatch() {
        let verdict = judge_probe(answering(PROTOCOL_VERSION + 1, "newer"), agrees)
            .expect("the daemon answered; it is not stale");
        assert!(
            matches!(&verdict.mismatch, MismatchVerdict::Found(DaemonMismatch::Protocol(Some(v))) if v.protocol == PROTOCOL_VERSION + 1),
            "the prompt needs the peer's protocol number to say what it found"
        );
        assert!(
            verdict.version.is_some(),
            "a mismatched daemon is still the daemon to remember for feature checks"
        );
    }

    #[test]
    fn a_daemon_from_before_versioning_is_a_mismatch_with_nothing_to_report() {
        let verdict = judge_probe(VersionProbe::Legacy, agrees)
            .expect("it answered, just not with a version");
        assert!(matches!(
            verdict.mismatch,
            MismatchVerdict::Found(DaemonMismatch::Protocol(None))
        ));
        assert!(
            verdict.version.is_none(),
            "there is no version to remember from a daemon that reports none"
        );
    }

    /// Not a mismatch — nothing to put to the user. The endpoint is stale and
    /// the caller reaps it.
    #[test]
    fn a_daemon_that_does_not_answer_is_stale_rather_than_mismatched() {
        assert!(judge_probe(VersionProbe::Unresponsive, agrees).is_none());
    }

    /// The dialect costs a second connect, so it is only worth asking once the
    /// pane protocol has agreed — on a protocol mismatch the restart is already
    /// decided.
    #[test]
    fn the_control_dialect_is_only_asked_once_the_pane_protocol_agrees() {
        let asked = std::cell::Cell::new(false);
        let _ = judge_probe(answering(PROTOCOL_VERSION + 1, "newer"), || {
            asked.set(true);
            DialectAnswer::Agrees
        });
        assert!(
            !asked.get(),
            "a daemon already known to be mismatched must not be probed a second time"
        );
    }

    #[test]
    fn a_handoff_that_returns_this_build_is_a_replacement() {
        let outcome = judge_handoff_return(answering(PROTOCOL_VERSION, env!("CARGO_PKG_VERSION")));
        assert!(matches!(outcome, HandoffReturn::Replaced(_)));
    }

    /// The exec did not take. Same process, same old image — and the caller
    /// reports the failure rather than pretending the upgrade happened.
    #[test]
    fn a_handoff_that_returns_the_old_build_is_not_a_replacement() {
        let outcome =
            judge_handoff_return(answering(PROTOCOL_VERSION, "26.8.4-nightly.202608251825"));
        assert!(matches!(outcome, HandoffReturn::CarriedOn(_)));
    }

    #[test]
    fn a_handoff_that_returns_something_mute_is_neither() {
        assert!(matches!(
            judge_handoff_return(VersionProbe::Legacy),
            HandoffReturn::Mute
        ));
        assert!(matches!(
            judge_handoff_return(VersionProbe::Unresponsive),
            HandoffReturn::Mute
        ));
    }

    /// The verdict actually reaching the global record, which is the step the
    /// pure judgement above cannot cover.
    ///
    /// One test for the whole sequence on purpose: the record is process-global
    /// and Rust runs tests in this binary side by side, so splitting these into
    /// separate `#[test]`s would let them overwrite each other's state.
    #[test]
    fn a_clean_verdict_wipes_what_an_earlier_one_recorded() {
        settle_daemon_mismatch(Some(DaemonMismatch::Protocol(None)));
        assert!(
            take_mismatched_daemon().is_some(),
            "a recorded mismatch is there for the next window to take"
        );

        settle_daemon_mismatch(Some(DaemonMismatch::Protocol(None)));
        settle_daemon_mismatch(None);
        assert!(
            take_mismatched_daemon().is_none(),
            "a clean probe after a mismatched one must leave nothing for a window to \
             prompt about — this is the second, bogus dialog"
        );

        // The restart the user actually asked for. The record here is the one
        // the reconnect loop set again while the dialog was on screen; landing
        // the handoff has to take it away, or it outlives the daemon it
        // describes and the next window opened prompts about a dead server.
        note_daemon_mismatch(DaemonMismatch::Protocol(None));
        land_handoff_return(
            daemon_generation(),
            HandoffReturn::Replaced(DaemonVersion {
                protocol: PROTOCOL_VERSION,
                build: env!("CARGO_PKG_VERSION").to_string(),
                features: Vec::new(),
                instance: "replacement".to_string(),
            }),
        )
        .expect("a daemon that came back as this build is a successful handoff");
        assert!(
            take_mismatched_daemon().is_none(),
            "the daemon the prompt described has been replaced; nothing is left to ask"
        );

        // The other restart, the one for a daemon too old to hand off: `stop()`
        // and a fresh spawn, landed through the same verdict the
        // already-running branch uses. Nothing else on that path touches the
        // record, so without this the prompt the user just answered comes back
        // about the daemon they killed.
        note_daemon_mismatch(DaemonMismatch::Protocol(None));
        land_probe(
            daemon_generation(),
            judge_probe(
                answering(PROTOCOL_VERSION, env!("CARGO_PKG_VERSION")),
                agrees,
            )
            .expect("the freshly spawned daemon answered its own handshake"),
        );
        assert!(
            take_mismatched_daemon().is_none(),
            "the daemon the prompt described was stopped and replaced; nothing is left to ask"
        );

        // A verdict about a daemon that has since been replaced is not written
        // at all. This is the reconnect that connected before the handoff and
        // came back after it: without the stamp it re-arms the prompt about a
        // process the user has already replaced, and the fix above closes only
        // the gap it can see.
        let taken_before = daemon_generation();
        daemon_generation_moved();
        land_probe(
            taken_before,
            judge_probe(
                answering(PROTOCOL_VERSION + 1, "the daemon that was"),
                agrees,
            )
            .expect("the outgoing daemon answered, late"),
        );
        assert!(
            take_mismatched_daemon().is_none(),
            "a verdict about a replaced daemon must not reach the prompt"
        );

        // And the same both ways round: a late *clean* verdict about a daemon
        // that has since been replaced must not wipe what the current one left.
        note_daemon_mismatch(DaemonMismatch::Protocol(None));
        let taken_before = daemon_generation();
        daemon_generation_moved();
        land_probe(
            taken_before,
            judge_probe(
                answering(PROTOCOL_VERSION, env!("CARGO_PKG_VERSION")),
                agrees,
            )
            .expect("the outgoing daemon answered, late"),
        );
        assert!(
            take_mismatched_daemon().is_some(),
            "a stale clean verdict says nothing about the daemon running now"
        );

        // A handoff that did not take leaves the daemon exactly as it was, so
        // the record describing it stays — the user still needs the offer.
        note_daemon_mismatch(DaemonMismatch::Protocol(None));
        assert!(
            land_handoff_return(
                daemon_generation(),
                HandoffReturn::CarriedOn(DaemonVersion {
                    protocol: PROTOCOL_VERSION,
                    build: "26.8.4-nightly.202608251825".to_string(),
                    features: Vec::new(),
                    instance: "survivor".to_string(),
                })
            )
            .is_err(),
            "a daemon still on its old build is a handoff that failed"
        );
        assert!(
            take_mismatched_daemon().is_some(),
            "the mismatched daemon is still running, so the prompt still has something to say"
        );

        // The palette's "already up to date" reads both records, and only a
        // daemon known to be this build — with nothing waiting to be put to
        // the user — counts.
        let this_build = |build: &str| DaemonVersion {
            protocol: PROTOCOL_VERSION,
            build: build.to_string(),
            features: Vec::new(),
            instance: "current".to_string(),
        };
        note_local_daemon(Some(this_build(env!("CARGO_PKG_VERSION"))));
        assert!(local_daemon_is_this_build());

        note_daemon_mismatch(DaemonMismatch::Protocol(None));
        assert!(
            !local_daemon_is_this_build(),
            "a mismatch waiting for the user is not a current daemon, whatever build it named"
        );
        take_mismatched_daemon();

        note_local_daemon(Some(this_build("26.1.0")));
        assert!(!local_daemon_is_this_build(), "the in-place update case");
        note_local_daemon(None);
        assert!(
            !local_daemon_is_this_build(),
            "a daemon never probed is not proven current"
        );
    }
}
