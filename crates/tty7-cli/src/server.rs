use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::json;
use tty7_core::client::PaneClient;
use tty7_core::core::config;
use tty7_core::daemon::protocol::{DaemonVersion, FEATURE_HANDOFF};
use tty7_core::daemon::spawn::{self, Stopped};

use crate::commands::{Outcome, Report};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const LOG_TAIL_LINES: usize = 40;

pub const SERVER_EXE_ENV: &str = "TTY7_SERVER_EXE";

fn report(human: impl Into<String>, json: serde_json::Value) -> Result<Outcome> {
    Ok(Outcome::Report(Report {
        human: human.into(),
        json,
    }))
}

fn running() -> bool {
    PaneClient::local().version().is_ok()
}

/// Every verb, lifecycle ones included, acts on the server named by
/// `$TTY7_CONFIG_DIR`: `spawn::stop` dials `transport::connect`, which derives
/// its endpoint from the config dir, and `start` passes that same dir to the
/// server it launches. There is nothing left to guard against here — the
/// endpoint these verbs reach and the one `tty7 status` reports on are one and
/// the same by construction.
pub fn start() -> Result<Outcome> {
    // Settled before the server is asked anything, as in `stop`.
    start_reaping(spawn::daemon_to_stop())
}

/// [`start`], reaping `target` if nobody answers: the daemon to stop the
/// caller chose before it last asked whether a server answers, if it found
/// one ([`spawn::reap_stranded_target`]).
fn start_reaping(target: Option<u32>) -> Result<Outcome> {
    if running() {
        return report(
            "the server is already running",
            json!({ "started": false, "running": true }),
        );
    }
    // Nobody answered, so what held the server seat before the asking is a
    // stranded process (#667) — left alone it would make the spawn below
    // stand down and time out with nothing to show for it. A daemon that has
    // claimed the seat since was not found stranded, and is left alone.
    spawn::reap_stranded_target(target);
    let exe = server_exe()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("--daemon");
    if let Some(dir) = config::config_dir_path() {
        cmd.arg("--config-dir").arg(dir);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not start {}: {e}", exe.display()))?;
    let pid = child.id();
    let deadline = Instant::now() + START_TIMEOUT;
    while !running() {
        if Instant::now() >= deadline {
            let fate = match child.try_wait() {
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    "it was still running and has been killed"
                }
                Ok(Some(status)) => {
                    if status.success() {
                        "it had already exited cleanly"
                    } else {
                        "it had already exited with an error"
                    }
                }
                Err(_) => "its state could not be checked, so it was left alone",
            };
            // A spawn that exited cleanly did so because it stood down
            // against a seat holder — without naming it, the message points
            // at nothing anyone can act on (#667).
            bail!(
                "{} (pid {pid}) did not open its endpoints within {START_TIMEOUT:?} — {fate}{}",
                exe.display(),
                spawn::seat_holder_note()
            );
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    report(
        format!("started {} (pid {pid})", exe.display()),
        json!({ "started": true, "pid": pid, "exe": exe.display().to_string() }),
    )
}

pub fn stop() -> Result<Outcome> {
    use tty7_core::daemon::singleton::{Seat, seat};

    // What to stop is settled before the server is asked anything. The
    // version probe below can wait on a holder that is going away by itself,
    // and a daemon that claims the seat meanwhile is not what this command
    // set out to stop: chosen after the probe, it would be the one stopped.
    // (On Windows there is no seat to look at, and `stop_target` reads the
    // pidfile itself, just before it asks.)
    let found = seat();
    let target = spawn::daemon_to_stop_at(found);
    if !running() {
        // Answering nothing is not the same as being gone: a stranded server
        // (#667) still holds the seat, and stop is the verb people reach for
        // to clear it. Only a free seat means there is truly nothing to stop.
        // A seat held by a process nothing names is still held: not "not
        // running", and nothing `stop` can reap either.
        if found == Seat::Free {
            return report(
                "the server is not running",
                json!({ "stopped": false, "running": false }),
            );
        }
        return match spawn::stop_target(target) {
            Stopped::Free => report(
                match target {
                    Some(pid) => format!("stopped a stranded server (pid {pid})"),
                    None => "stopped a stranded server".to_string(),
                },
                json!({ "stopped": true, "stranded": true, "pid": target }),
            ),
            Stopped::Replaced(by) => report(
                format!("stopped a stranded server; pid {by} has claimed the seat since"),
                json!({ "stopped": true, "stranded": true, "pid": target, "replaced_by": by }),
            ),
            held @ (Stopped::Held(_) | Stopped::Unrecognised(_)) => {
                bail!("the stranded server could not be reaped{}", held.note())
            }
        };
    }
    match spawn::stop_target(target) {
        Stopped::Free => {
            stopped_for_good()?;
            report("stopped", json!({ "stopped": true }))
        }
        Stopped::Replaced(by) => report(
            format!("stopped; pid {by} has claimed the seat since"),
            json!({ "stopped": true, "replaced_by": by }),
        ),
        held @ (Stopped::Held(_) | Stopped::Unrecognised(_)) => {
            bail!("the server did not shut down on request{}", held.note())
        }
    }
}

/// After a stop that found the seat free, whether the server really is gone.
/// On unix the free seat says so. On Windows the stop cannot ask who holds
/// the seat and always finds it free, so whether a server still answers is
/// what tells.
fn stopped_for_good() -> Result<()> {
    #[cfg(not(unix))]
    if running() {
        bail!("the server did not shut down on request");
    }
    Ok(())
}

pub fn restart(hard: bool) -> Result<Outcome> {
    // Settled before the version probe, as in `stop`.
    let target = spawn::daemon_to_stop();
    restart_with(
        &PaneClient::local(),
        hard,
        target,
        &Lifecycle {
            server_exe: &server_exe,
            start: &start_reaping,
            stop_and_start: &stop_and_start,
        },
    )
}

/// What a restart does other than ask the daemon through its client: find the
/// server binary, and start and stop the config directory's server. A test
/// stands in for these, so that a restart that goes wrong in one cannot reach
/// a real server.
struct Lifecycle<'a> {
    server_exe: &'a dyn Fn() -> Result<PathBuf>,
    /// [`start_reaping`].
    start: &'a dyn Fn(Option<u32>) -> Result<Outcome>,
    /// [`stop_and_start`].
    stop_and_start: &'a dyn Fn(Option<u32>, &str, &str) -> Result<Outcome>,
}

/// How long a pane list is waited for. `List` takes the registry's lock and
/// every pane's: on a daemon wedged on one, an unbounded read would hang a
/// restart that used to go ahead without listing. Such a daemon cannot hand
/// off either; `--hard` is what stops it.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// [`restart`], asking `client` what it serves.
fn restart_with(
    client: &PaneClient,
    hard: bool,
    target: Option<u32>,
    lifecycle: &Lifecycle,
) -> Result<Outcome> {
    let Ok(old) = client.version() else {
        return (lifecycle.start)(target);
    };
    if !hard && old.has_feature(FEATURE_HANDOFF) {
        return restart_in_place(client, &old, lifecycle);
    }
    // Either `--hard`, or a daemon that cannot replace itself in place —
    // Windows, or a build from before the handoff existed. Stopping is the
    // only restart that daemon has, and it ends every session on it. The
    // default restart promises sessions kept, so without `--hard` it goes
    // ahead only when there is no session to end.
    if hard {
        (lifecycle.stop_and_start)(target, "stopped and started", "sessions ended")
    } else {
        nothing_to_end(running_panes(client))?;
        (lifecycle.stop_and_start)(
            target,
            "stopped and started (this server cannot restart in place)",
            "no session was running when checked",
        )
    }
}

/// Stops the config directory's server and starts one; `how` and `sessions`
/// open the report.
fn stop_and_start(target: Option<u32>, how: &str, sessions: &str) -> Result<Outcome> {
    match spawn::stop_target(target) {
        // The daemon found before is gone and the seat was free: a daemon
        // holding it by the time `start` looks claimed it since, and is not
        // reaped (`start_reaping`, at nobody).
        Stopped::Free => stopped_for_good()?,
        // Another daemon has claimed the seat since, and whoever started it
        // has done the starting. `start` would take it for stranded while it
        // has not answered yet, and reap it; it is waited for instead.
        //
        // Asked with a handshake bounded by the time left: a connect or read
        // with no bound would wait on a successor that has wedged for good.
        // An answer is from whichever server serves the directory by then,
        // which need not be pid `by` any more.
        Stopped::Replaced(by) => {
            if !spawn::answers_by(Instant::now() + START_TIMEOUT) {
                bail!(
                    "the server stopped; pid {by} has claimed the server seat since, and no \
                     server answered within {START_TIMEOUT:?} — pid {by} was not started \
                     here, and was left alone"
                );
            }
            return report(
                format!(
                    "stopped; {sessions}; pid {by} has claimed the seat since, and a server \
                     answers"
                ),
                json!({
                    "restarted": true,
                    "in_place": false,
                    "sessions_kept": false,
                    "replaced_by": by,
                }),
            );
        }
        held @ (Stopped::Held(_) | Stopped::Unrecognised(_)) => {
            bail!("the server did not shut down on request{}", held.note())
        }
    }
    match start_reaping(None)? {
        Outcome::Report(r) => report(
            format!("{how}; {sessions}; {}", r.human),
            json!({
                "restarted": true,
                "in_place": false,
                "sessions_kept": false,
                "start": r.json,
            }),
        ),
        other => Ok(other),
    }
}

/// Refuses a restart that would end sessions without `--hard`: a pane
/// running, or no list to tell.
fn nothing_to_end(listed: std::io::Result<Vec<u64>>) -> Result<()> {
    let running = listed.map_err(|e| {
        anyhow::anyhow!(
            "this server cannot restart in place, and its panes could not be listed to tell \
             whether a restart would end sessions: {e} — `tty7 server restart --hard` stops \
             and starts it, ending every session"
        )
    })?;
    if !running.is_empty() {
        bail!(
            "this server cannot restart in place, so a restart would end {} ({}) — \
             `tty7 server restart --hard` stops and starts it, ending {}",
            sessions(running.len()),
            panes_named(&running),
            if running.len() == 1 { "it" } else { "them" },
        );
    }
    Ok(())
}

/// The ids of the panes running on the server now, waited for up to
/// [`LIST_TIMEOUT`].
fn running_panes(client: &PaneClient) -> std::io::Result<Vec<u64>> {
    running_panes_within(client, LIST_TIMEOUT)
}

/// [`running_panes`], waited for up to `wait`.
fn running_panes_within(client: &PaneClient, wait: Duration) -> std::io::Result<Vec<u64>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let asking = client.clone();
    // Left behind if it never answers, until the command exits.
    std::thread::Builder::new()
        .name("tty7-list".into())
        .spawn(move || {
            let _ = tx.send(asking.list());
        })?;
    let panes = match rx.recv_timeout(wait) {
        Ok(listed) => listed?,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {wait:?}"),
            ));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            return Err(std::io::Error::other("the list was abandoned"));
        }
    };
    let mut running: Vec<u64> = panes
        .into_iter()
        .filter(|pane| pane.alive)
        .map(|pane| pane.pane_id)
        .collect();
    // The registry lists them in no order; the report names them in one.
    running.sort_unstable();
    Ok(running)
}

/// What became of the panes that were running before a restart.
#[derive(Debug, Default, PartialEq, Eq)]
struct Receipt {
    /// Running before and after.
    kept: Vec<u64>,
    /// Running before and not after: no longer listed, or listed as ended.
    lost: Vec<u64>,
    /// Running before, with no list afterwards to look them up in.
    unverified: Vec<u64>,
}

impl Receipt {
    /// `after` is `None` when it could not be listed. Panes that appear only
    /// after are not the restart's to answer for, and are left out.
    fn of(before: &[u64], after: Option<&[u64]>) -> Receipt {
        let mut receipt = Receipt::default();
        for &pane in before {
            match after {
                None => receipt.unverified.push(pane),
                Some(after) if after.contains(&pane) => receipt.kept.push(pane),
                Some(_) => receipt.lost.push(pane),
            }
        }
        receipt
    }

    /// Every pane that was running is known to run still.
    fn kept_them_all(&self) -> bool {
        self.lost.is_empty() && self.unverified.is_empty()
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "kept": self.kept,
            "lost": self.lost,
            "unverified": self.unverified,
        })
    }

    /// What the human report says about the sessions, after the build.
    fn human(&self, after_error: Option<&str>) -> String {
        let before = self.kept.len() + self.lost.len() + self.unverified.len();
        if before == 0 {
            return match after_error {
                Some(e) => format!(
                    "no session was running; the panes could not be listed afterwards ({e})"
                ),
                None => "no session was running".to_string(),
            };
        }
        if !self.unverified.is_empty() {
            return format!(
                "the panes could not be listed afterwards{}, so whether {} ({}) kept running is \
                 not known — check `tty7 pane ls --all`",
                after_error.map(|e| format!(" ({e})")).unwrap_or_default(),
                sessions(before),
                panes_named(&self.unverified),
            );
        }
        if self.lost.is_empty() {
            return format!(
                "{} kept running ({})",
                sessions(before),
                panes_named(&self.kept),
            );
        }
        format!(
            "{} of {} kept running; not running after it: {} — a restart in place closes a \
             pane it cannot carry over, as it cannot a native-SSH pane, whose pty is not on \
             this machine; a pane can also have ended on its own meanwhile",
            self.kept.len(),
            sessions(before),
            panes_named(&self.lost),
        )
    }
}

fn sessions(n: usize) -> String {
    if n == 1 {
        "1 session".to_string()
    } else {
        format!("{n} sessions")
    }
}

fn panes_named(ids: &[u64]) -> String {
    let list = ids
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if ids.len() == 1 {
        format!("pane {list}")
    } else {
        format!("panes {list}")
    }
}

/// The daemon execs the tty7-server binary found by [`server_exe`]: same pid,
/// same ptys, every session it can carry kept. The socket closing is the
/// handoff being taken; the proof it *worked* is the version endpoint
/// answering with a new `instance`, because that value is minted once per
/// process image. Which sessions it kept is a second question, answered by
/// listing the panes before and after ([`Receipt`]): the new image has
/// adopted every pane it is going to before it answers.
fn restart_in_place(
    client: &PaneClient,
    old: &DaemonVersion,
    lifecycle: &Lifecycle,
) -> Result<Outcome> {
    restart_in_place_within(client, old, lifecycle, START_TIMEOUT)
}

/// [`restart_in_place`], asking the new image to answer until `wait` is
/// over, and once more right after it.
fn restart_in_place_within(
    client: &PaneClient,
    old: &DaemonVersion,
    lifecycle: &Lifecycle,
    wait: Duration,
) -> Result<Outcome> {
    let exe = (lifecycle.server_exe)()?;
    let before = running_panes(client);
    client.hand_off(&exe).map_err(|e| {
        anyhow::anyhow!(
            "the server refused to restart in place and was left running: {e} — \
             `tty7 server restart --hard` stops and starts it instead; sessions end"
        )
    })?;
    // Asked until a new instance answers, and once more when the wait is
    // over. Every answer is held up to the old instance, the last one
    // included: a new image that first answers just after the wait, slow to
    // adopt many panes, has kept its sessions, and taking it for the old
    // image would send the user to `--hard`, which ends them.
    let deadline = Instant::now() + wait;
    let mut last = false;
    let last_answer = loop {
        match client.version() {
            Ok(new) if new.instance != old.instance => {
                return restarted_in_place(client, old, &new, &before);
            }
            answer if last => break answer,
            _ => {}
        }
        last = Instant::now() >= deadline;
        if !last {
            std::thread::sleep(POLL_INTERVAL);
        }
    };
    if last_answer.is_ok() {
        // The last answer decides. The old instance, still answering (a new
        // one is reported above): the handoff was accepted but the exec never
        // landed. The daemon is intact, and so are its sessions. No answer at
        // all goes to the seat below, whoever answered before it.
        bail!(
            "the server took the handoff but is still running its old image — \
             `tty7 server restart --hard` stops and starts it instead; sessions end"
        );
    }
    // The endpoint is silent, but the seat still tells "becoming the new
    // image" apart from "died": the singleton lock survives the exec, so a
    // held seat is the handed-off daemon still coming up, carrying every
    // session. `start` would grant it one second of grace and then reap it —
    // ending exactly the sessions this command promised to keep.
    if tty7_core::daemon::singleton::seat() != tty7_core::daemon::singleton::Seat::Free {
        bail!(
            "the server took the handoff but has not started answering within \
             {wait:?} — it still holds the server seat, so its sessions may yet \
             survive; give it a moment and check `tty7 server status`"
        );
    }
    // The seat is free: it went down mid-handoff, and its sessions with it;
    // what is left to restore is a serving endpoint. A daemon holding the
    // seat by the time `start` looks has claimed it since, and is not reaped
    // (`start_reaping`, at nobody).
    match (lifecycle.start)(None)? {
        Outcome::Report(r) => report(
            format!(
                "the server went away during the handoff, ending its sessions; {}",
                r.human
            ),
            json!({
                "restarted": true,
                "in_place": false,
                "sessions_kept": false,
                "start": r.json,
            }),
        ),
        other => Ok(other),
    }
}

/// What a restart in place that worked reports: `new` answered for the
/// daemon that was `old`. `before` is what was running on it before the
/// handoff, for the [`Receipt`].
fn restarted_in_place(
    client: &PaneClient,
    old: &DaemonVersion,
    new: &DaemonVersion,
    before: &std::io::Result<Vec<u64>>,
) -> Result<Outcome> {
    let build = if new.build == old.build {
        format!("build {}", new.build)
    } else {
        format!("build {} -> {}", old.build, new.build)
    };
    let (said, panes, kept) = match before {
        Err(e) => (
            format!(
                "the panes could not be listed beforehand ({e}), so which sessions kept \
                 running is not known — check `tty7 pane ls --all`"
            ),
            serde_json::Value::Null,
            false,
        ),
        Ok(before) => {
            let after = running_panes(client);
            let receipt = Receipt::of(before, after.as_deref().ok());
            let error = after.as_ref().err().map(ToString::to_string);
            // With none running before, a failed list afterwards still
            // leaves no pane unverified; it is not a list read.
            (
                receipt.human(error.as_deref()),
                receipt.json(),
                after.is_ok() && receipt.kept_them_all(),
            )
        }
    };
    report(
        format!("restarted in place ({build}); {said}"),
        json!({
            "restarted": true,
            "in_place": true,
            "build": new.build,
            "sessions_kept": kept,
            "panes": panes,
        }),
    )
}

pub fn logs() -> Result<Outcome> {
    let Some(path) = config::config_path("tty7.log") else {
        bail!("no config directory, so no log file location");
    };
    let mut human = format!("{}\n", path.display());
    let mut lines: Vec<String> = Vec::new();
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            lines = contents
                .lines()
                .rev()
                .take(LOG_TAIL_LINES)
                .map(str::to_string)
                .collect();
            lines.reverse();
            for line in &lines {
                human.push_str(line);
                human.push('\n');
            }
        }
        Err(_) => {
            human.push_str("no log file yet — logging defaults to info; check the config directory, permissions, or TTY7_LOG=off\n");
        }
    }
    report(
        human,
        json!({ "path": path.display().to_string(), "lines": lines }),
    )
}

fn server_exe() -> Result<PathBuf> {
    let name = server_exe_name();
    let own_dir = std::env::current_exe()
        .ok()
        .and_then(|own| own.parent().map(Path::to_path_buf));
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    resolve_server_exe(
        std::env::var_os(SERVER_EXE_ENV)
            .filter(|v| !v.is_empty())
            .as_deref(),
        own_dir.as_deref(),
        &path_dirs,
        name,
        |p| p.is_file(),
    )
    .ok_or_else(|| {
        anyhow::anyhow!(
            "could not find {name} next to this binary or on PATH — install it, or point \
             {SERVER_EXE_ENV} at it"
        )
    })
}

fn server_exe_name() -> &'static str {
    if cfg!(windows) {
        "tty7-server.exe"
    } else {
        "tty7-server"
    }
}

/// Where the server binary is, in the order the three sources are trusted.
///
/// An explicit override wins outright and is not checked for existence: the
/// caller asked for that path, and a "not found" from the spawn names it, where
/// silently falling through to a *different* binary would not.
///
/// A sibling of this binary comes next — that is the shipped layout — and PATH
/// last. Both are held to the same test: the sibling used to be accepted on
/// `exists()`, so a directory named `tty7-server` shadowed the real one on PATH
/// and turned a working install into a spawn failure.
///
/// `is_exe` is passed in so a test can answer without touching the filesystem.
fn resolve_server_exe(
    explicit: Option<&std::ffi::OsStr>,
    own_dir: Option<&Path>,
    path_dirs: &[PathBuf],
    name: &str,
    is_exe: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit {
        return Some(PathBuf::from(explicit));
    }
    if let Some(dir) = own_dir {
        let sibling = dir.join(name);
        if is_exe(&sibling) {
            return Some(sibling);
        }
    }
    path_dirs
        .iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_exe(candidate))
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt as _;

    // The daemon's flags, not a second opinion. `CREATE_NEW_PROCESS_GROUP` used
    // to be in here too, and it disables Ctrl+C for everything in the new group:
    // the server, every pane shell it spawns, and everything those shells run
    // (#451, #314). `DETACHED_PROCESS` alone already leaves the server without a
    // console for a control event to arrive on.
    cmd.creation_flags(spawn::DAEMON_CREATION_FLAGS);
}

#[cfg(not(any(unix, windows)))]
fn detach(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const NAME: &str = "tty7-server";

    fn dirs(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    /// Stands in for the filesystem: only the listed paths are runnable files.
    fn only(files: &'static [&'static str]) -> impl Fn(&Path) -> bool {
        move |p: &Path| files.iter().any(|f| Path::new(f) == p)
    }

    #[test]
    fn the_override_wins_and_is_taken_at_its_word() {
        let got = resolve_server_exe(
            Some(OsStr::new("/opt/custom/tty7-server")),
            Some(Path::new("/usr/local/bin")),
            &dirs(&["/usr/bin"]),
            NAME,
            only(&["/usr/local/bin/tty7-server", "/usr/bin/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/opt/custom/tty7-server")));
    }

    /// Not existence-checked on purpose: a bad override should fail loudly by
    /// that name, not quietly run a different binary.
    #[test]
    fn a_nonexistent_override_is_still_returned() {
        let got = resolve_server_exe(
            Some(OsStr::new("/nope/tty7-server")),
            Some(Path::new("/usr/local/bin")),
            &dirs(&["/usr/bin"]),
            NAME,
            only(&["/usr/bin/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/nope/tty7-server")));
    }

    #[test]
    fn a_sibling_beats_path() {
        let got = resolve_server_exe(
            None,
            Some(Path::new("/opt/tty7")),
            &dirs(&["/usr/bin"]),
            NAME,
            only(&["/opt/tty7/tty7-server", "/usr/bin/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/opt/tty7/tty7-server")));
    }

    #[test]
    fn path_is_searched_in_order_when_there_is_no_sibling() {
        let got = resolve_server_exe(
            None,
            Some(Path::new("/opt/tty7")),
            &dirs(&["/a", "/b", "/c"]),
            NAME,
            only(&["/b/tty7-server", "/c/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/b/tty7-server")));
    }

    /// The bug behind holding both candidates to `is_file`: a *directory*
    /// named `tty7-server` beside this binary used to satisfy `exists()`, so it
    /// shadowed the real one on PATH and the spawn failed on a working install.
    #[test]
    fn a_directory_by_that_name_does_not_shadow_the_real_binary() {
        let got = resolve_server_exe(
            None,
            Some(Path::new("/opt/tty7")),
            &dirs(&["/usr/bin"]),
            NAME,
            // /opt/tty7/tty7-server exists but is not a file, so it is absent here.
            only(&["/usr/bin/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/usr/bin/tty7-server")));
    }

    #[test]
    fn nothing_anywhere_is_a_miss_rather_than_a_guess() {
        assert_eq!(
            resolve_server_exe(
                None,
                Some(Path::new("/opt/tty7")),
                &dirs(&["/usr/bin"]),
                NAME,
                only(&[]),
            ),
            None
        );
    }

    #[test]
    fn no_own_directory_falls_through_to_path() {
        let got = resolve_server_exe(
            None,
            None,
            &dirs(&["/usr/bin"]),
            NAME,
            only(&["/usr/bin/tty7-server"]),
        );
        assert_eq!(got, Some(PathBuf::from("/usr/bin/tty7-server")));
    }

    #[cfg(unix)]
    use tty7_core::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion, PaneInfo};

    #[cfg(unix)]
    fn pane(id: u64, alive: bool) -> PaneInfo {
        PaneInfo {
            pane_id: id,
            cwd: None,
            title: String::new(),
            osc_title: None,
            alive,
            owner: None,
        }
    }

    #[test]
    fn a_receipt_names_each_pane_that_was_running_by_what_became_of_it() {
        // 2 and 3 are gone; 9 is new, and not the restart's to answer for.
        let receipt = Receipt::of(&[1, 2, 3], Some(&[1, 9]));
        assert_eq!(
            receipt,
            Receipt {
                kept: vec![1],
                lost: vec![2, 3],
                unverified: vec![],
            }
        );
        assert!(!receipt.kept_them_all());
        assert!(Receipt::of(&[1], Some(&[1, 9])).kept_them_all());
        assert!(Receipt::of(&[], None).kept_them_all(), "none to keep");
    }

    #[test]
    fn without_a_list_afterwards_every_pane_is_unverified() {
        let receipt = Receipt::of(&[1, 2], None);
        assert_eq!(
            receipt,
            Receipt {
                unverified: vec![1, 2],
                ..Receipt::default()
            }
        );
        assert!(!receipt.kept_them_all());
    }

    #[test]
    fn a_receipt_reads_out_what_it_found() {
        assert_eq!(
            Receipt::of(&[1], Some(&[1])).human(None),
            "1 session kept running (pane 1)"
        );

        let said = Receipt::of(&[1, 2, 3], Some(&[1])).human(None);
        assert!(
            said.starts_with("1 of 3 sessions kept running; not running after it: panes 2, 3"),
            "{said}"
        );
        assert!(said.contains("native-SSH"), "{said}");

        let said = Receipt::of(&[1], None).human(Some("connection refused"));
        assert!(said.contains("(connection refused)"), "{said}");
        assert!(said.contains("1 session (pane 1)"), "{said}");
        assert!(said.contains("not known"), "{said}");
        // `tty7 ls` counts a workspace's panes, dead or alive; this lists them.
        assert!(said.contains("`tty7 pane ls --all`"), "{said}");

        assert_eq!(Receipt::default().human(None), "no session was running");
        let said = Receipt::default().human(Some("connection refused"));
        assert!(
            said.contains("could not be listed afterwards (connection refused)"),
            "{said}"
        );
    }

    #[test]
    fn a_restart_that_cannot_keep_sessions_goes_ahead_only_with_none_running() {
        assert!(nothing_to_end(Ok(vec![])).is_ok());

        let refused = nothing_to_end(Ok(vec![4]))
            .expect_err("a session would end")
            .to_string();
        assert!(
            refused.contains("1 session (pane 4)") && refused.ends_with("ending it"),
            "{refused}"
        );

        let refused = nothing_to_end(Ok(vec![4, 6]))
            .expect_err("two sessions would end")
            .to_string();
        assert!(refused.contains("2 sessions (panes 4, 6)"), "{refused}");
        assert!(refused.contains("--hard"), "{refused}");

        let unlisted = nothing_to_end(Err(std::io::Error::other("no answer")))
            .expect_err("no list, no telling")
            .to_string();
        assert!(unlisted.contains("no answer"), "{unlisted}");
        assert!(unlisted.contains("--hard"), "{unlisted}");
    }

    /// A daemon on a socket of its own that answers each connection's one
    /// request with `answer`'s reply; `None` hangs up without one, as a daemon
    /// taking a handoff does.
    #[cfg(unix)]
    struct FakeDaemon {
        _dir: tempfile::TempDir,
        endpoint: PathBuf,
        served: std::thread::JoinHandle<Vec<ClientMsg>>,
    }

    #[cfg(unix)]
    impl FakeDaemon {
        fn new(
            mut answer: impl FnMut(&ClientMsg) -> Option<DaemonMsg> + Send + 'static,
        ) -> FakeDaemon {
            let dir = tempfile::tempdir().expect("a directory for the endpoint");
            let endpoint = dir.path().join("daemon.sock");
            let listener = std::os::unix::net::UnixListener::bind(&endpoint).expect("bind");
            let served = std::thread::spawn(move || {
                let mut asked = Vec::new();
                loop {
                    let (mut stream, _) = listener.accept().expect("accept");
                    // A connection with no request on it is `asked`'s: the
                    // client is done.
                    let Ok(msg) = ClientMsg::read(&mut stream) else {
                        return asked;
                    };
                    if let Some(reply) = answer(&msg) {
                        reply.encode(&mut stream).expect("reply");
                    }
                    asked.push(msg);
                }
            });
            FakeDaemon {
                _dir: dir,
                endpoint,
                served,
            }
        }

        fn client(&self) -> PaneClient {
            PaneClient::at(&self.endpoint)
        }

        /// Every request the daemon had, in order, once the client is done
        /// with it: one more than expected is in the list, and one fewer does
        /// not leave this waiting for it.
        fn asked(self) -> Vec<ClientMsg> {
            // Refused only when the daemon's thread has panicked; the join
            // says why.
            let _ = std::os::unix::net::UnixStream::connect(&self.endpoint);
            match self.served.join() {
                Ok(asked) => asked,
                // Its own panic, message and all.
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    }

    #[cfg(unix)]
    fn version(instance: &str, handoff: bool) -> DaemonMsg {
        let mut version = DaemonVersion::current();
        version.features.retain(|f| f != FEATURE_HANDOFF);
        if handoff {
            version.features.push(FEATURE_HANDOFF.to_string());
        }
        version.instance = instance.to_string();
        DaemonMsg::Version(version)
    }

    /// Stands in for every step that would act on the config directory's
    /// server; none of them may be reached.
    #[cfg(unix)]
    fn untouchable() -> Lifecycle<'static> {
        Lifecycle {
            server_exe: &|| panic!("no server binary is needed"),
            start: &|_| panic!("nothing may be started"),
            stop_and_start: &|_, _, _| panic!("nothing may be stopped"),
        }
    }

    /// A daemon that cannot restart in place, with sessions running: the
    /// default restart is refused before anything is stopped.
    #[cfg(unix)]
    #[test]
    fn a_daemon_without_the_handoff_is_not_stopped_under_its_sessions() {
        let daemon = FakeDaemon::new(|msg| match msg {
            ClientMsg::Version => Some(version("a", false)),
            ClientMsg::List => Some(DaemonMsg::PaneList(vec![
                pane(9, true),
                pane(8, false),
                pane(7, true),
            ])),
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let refused = restart_with(&daemon.client(), false, None, &untouchable())
            .expect_err("a restart would end the sessions on panes 7 and 9")
            .to_string();
        // Named in id order, as the registry does not list them in one.
        assert!(refused.contains("2 sessions (panes 7, 9)"), "{refused}");
        assert_eq!(daemon.asked(), vec![ClientMsg::Version, ClientMsg::List]);
    }

    /// The same daemon with only an ended pane: nothing to end, so the stop
    /// and start go ahead, and the report does not say sessions ended.
    #[cfg(unix)]
    #[test]
    fn a_daemon_without_the_handoff_or_a_session_is_stopped_and_started() {
        let daemon = FakeDaemon::new(|msg| match msg {
            ClientMsg::Version => Some(version("a", false)),
            ClientMsg::List => Some(DaemonMsg::PaneList(vec![pane(8, false)])),
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let said = std::sync::Mutex::new(Vec::new());
        let lifecycle = Lifecycle {
            server_exe: &|| panic!("no server binary is needed"),
            start: &|_| panic!("a stop comes first"),
            stop_and_start: &|_, how, sessions| {
                said.lock().unwrap().push(format!("{how}; {sessions}"));
                report("", json!({}))
            },
        };
        restart_with(&daemon.client(), false, None, &lifecycle)
            .expect("a restart with no session to end");
        assert_eq!(
            said.into_inner().unwrap(),
            vec![
                "stopped and started (this server cannot restart in place); no session was \
                 running when checked"
                    .to_string()
            ]
        );
        assert_eq!(daemon.asked(), vec![ClientMsg::Version, ClientMsg::List]);
    }

    /// `--hard`, against a daemon that could restart in place: it stops and
    /// starts without asking about panes, and says the sessions ended.
    #[cfg(unix)]
    #[test]
    fn a_hard_restart_stops_and_starts_without_asking_about_panes() {
        let daemon = FakeDaemon::new(|msg| match msg {
            ClientMsg::Version => Some(version("a", true)),
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let said = std::sync::Mutex::new(Vec::new());
        let lifecycle = Lifecycle {
            stop_and_start: &|_, how, sessions| {
                said.lock().unwrap().push(format!("{how}; {sessions}"));
                report("", json!({}))
            },
            ..untouchable()
        };
        restart_with(&daemon.client(), true, None, &lifecycle).expect("a hard restart");
        assert_eq!(
            said.into_inner().unwrap(),
            vec!["stopped and started; sessions ended".to_string()]
        );
        assert_eq!(daemon.asked(), vec![ClientMsg::Version]);
    }

    /// A daemon that takes the list request and sits on it: the list is
    /// given up on, and says why, rather than holding the restart.
    #[cfg(unix)]
    #[test]
    fn a_list_that_is_not_answered_is_given_up_on() {
        let daemon = FakeDaemon::new(|msg| {
            assert_eq!(msg, &ClientMsg::List);
            std::thread::sleep(Duration::from_secs(2));
            None
        });
        let asked = Instant::now();
        let error = running_panes_within(&daemon.client(), Duration::from_millis(200))
            .expect_err("there was no answer");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "waited for the daemon instead: {:?}",
            asked.elapsed()
        );
        assert_eq!(daemon.asked(), vec![ClientMsg::List], "asked again");
        assert_eq!(
            LIST_TIMEOUT,
            Duration::from_secs(5),
            "docs/cli/reference.mdx gives the wait as 5 seconds"
        );
    }

    /// A restart in place, against a daemon that hands off by hanging up and
    /// comes back as a new instance. `before` and `after` are what it lists
    /// before the handoff and after; `None` hangs up instead of a list.
    /// Returns the report and what the daemon was asked, in order.
    #[cfg(unix)]
    fn restart_in_place_against(
        before: Option<Vec<PaneInfo>>,
        after: Option<Vec<PaneInfo>>,
    ) -> (Report, Vec<&'static str>) {
        let mut handed_off = false;
        let daemon = FakeDaemon::new(move |msg| match msg {
            ClientMsg::Version => Some(version(if handed_off { "b" } else { "a" }, true)),
            ClientMsg::List if !handed_off => before.clone().map(DaemonMsg::PaneList),
            ClientMsg::List => after.clone().map(DaemonMsg::PaneList),
            ClientMsg::Handoff { .. } => {
                handed_off = true;
                None
            }
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let lifecycle = Lifecycle {
            server_exe: &|| Ok(PathBuf::from("/nowhere/tty7-server")),
            ..untouchable()
        };
        let Outcome::Report(report) = restart_with(&daemon.client(), false, None, &lifecycle)
            .expect("the restart went through")
        else {
            panic!("a restart reports");
        };
        (report, named(&daemon.asked()))
    }

    /// The requests a daemon had, by name, in order.
    #[cfg(unix)]
    fn named(asked: &[ClientMsg]) -> Vec<&'static str> {
        asked
            .iter()
            .map(|msg| match msg {
                ClientMsg::Version => "version",
                ClientMsg::List => "list",
                ClientMsg::Handoff { .. } => "handoff",
                _ => "other",
            })
            .collect()
    }

    /// The new image comes back with one of the two panes ended: the receipt
    /// is read from its list.
    #[cfg(unix)]
    #[test]
    fn a_restart_in_place_reports_what_the_new_image_lists() {
        let (report, asked) = restart_in_place_against(
            Some(vec![pane(1, true), pane(2, true)]),
            Some(vec![pane(1, true), pane(2, false)]),
        );
        let receipt = report.json;
        assert_eq!(receipt["in_place"], true, "{receipt}");
        assert_eq!(receipt["sessions_kept"], false, "{receipt}");
        assert_eq!(
            receipt["panes"],
            json!({ "kept": [1], "lost": [2], "unverified": [] })
        );
        assert_eq!(asked, ["version", "list", "handoff", "version", "list"]);
    }

    /// No list before the handoff: nothing to tell kept from lost by, and
    /// the report says so rather than that sessions were kept.
    #[cfg(unix)]
    #[test]
    fn a_restart_in_place_without_a_list_before_does_not_say_sessions_kept() {
        let (report, asked) = restart_in_place_against(None, Some(vec![pane(1, true)]));
        let receipt = report.json;
        assert_eq!(receipt["sessions_kept"], false, "{receipt}");
        assert_eq!(receipt["panes"], serde_json::Value::Null, "{receipt}");
        assert!(
            report.human.contains("could not be listed beforehand")
                && report.human.contains("`tty7 pane ls --all`"),
            "{}",
            report.human
        );
        assert_eq!(asked, ["version", "list", "handoff", "version"]);
    }

    /// No list after the handoff: the panes that were running are
    /// unverified, and with none running there is still no list read.
    #[cfg(unix)]
    #[test]
    fn a_restart_in_place_without_a_list_after_does_not_say_sessions_kept() {
        let (report, asked) = restart_in_place_against(Some(vec![pane(1, true)]), None);
        let receipt = report.json;
        assert_eq!(receipt["sessions_kept"], false, "{receipt}");
        assert_eq!(
            receipt["panes"],
            json!({ "kept": [], "lost": [], "unverified": [1] })
        );
        assert!(report.human.contains("not known"), "{}", report.human);
        assert_eq!(asked, ["version", "list", "handoff", "version", "list"]);

        let (report, _) = restart_in_place_against(Some(vec![]), None);
        assert_eq!(report.json["sessions_kept"], false, "{}", report.json);
        assert!(
            report.human.contains("could not be listed afterwards"),
            "{}",
            report.human
        );
    }

    /// A restart in place from instance "a", given a short wait, against a
    /// daemon that hands off by hanging up and lists pane 1 before and after.
    /// The first version request after the handoff is held until the wait is
    /// over and then gets no answer, as while the new image is still
    /// adopting its panes; every request after it is answered by `late`.
    /// Returns the outcome and what the daemon was asked, in order.
    #[cfg(unix)]
    fn restart_in_place_answered_after_the_wait_by(
        late: &'static str,
    ) -> (Result<Outcome>, Vec<&'static str>) {
        let wait = Duration::from_millis(100);
        let mut waited = false;
        let daemon = FakeDaemon::new(move |msg| match msg {
            ClientMsg::List => Some(DaemonMsg::PaneList(vec![pane(1, true)])),
            ClientMsg::Handoff { .. } => None,
            // Sent after the restart set its deadline, and held for the
            // whole wait: whatever the restart asks once this is over, it
            // asks after its deadline, however fast or slow the machine.
            ClientMsg::Version if !waited => {
                std::thread::sleep(wait);
                waited = true;
                None
            }
            ClientMsg::Version => Some(version(late, true)),
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let DaemonMsg::Version(old) = version("a", true) else {
            unreachable!("a version is a version");
        };
        let lifecycle = Lifecycle {
            server_exe: &|| Ok(PathBuf::from("/nowhere/tty7-server")),
            ..untouchable()
        };
        let outcome = restart_in_place_within(&daemon.client(), &old, &lifecycle, wait);
        (outcome, named(&daemon.asked()))
    }

    /// A new image that first answers once the wait is over, slow to adopt
    /// its panes, has restarted in place and kept them: the receipt says so.
    /// Taken for the old image, it would send the user to `--hard`, which
    /// ends the sessions the handoff kept.
    #[cfg(unix)]
    #[test]
    fn a_new_image_that_first_answers_after_the_wait_is_a_restart_in_place() {
        let (outcome, asked) = restart_in_place_answered_after_the_wait_by("b");
        let Outcome::Report(report) = outcome.expect("the restart went through") else {
            panic!("a restart reports");
        };
        let receipt = report.json;
        assert_eq!(receipt["in_place"], true, "{receipt}");
        assert_eq!(receipt["sessions_kept"], true, "{receipt}");
        assert_eq!(
            receipt["panes"],
            json!({ "kept": [1], "lost": [], "unverified": [] })
        );
        assert!(
            report.human.starts_with("restarted in place"),
            "{}",
            report.human
        );
        assert_eq!(asked, ["list", "handoff", "version", "version", "list"]);
    }

    /// The old instance, answering once the wait is over: the exec never
    /// landed, and the restart fails and says so rather than report a
    /// restart that did not happen.
    #[cfg(unix)]
    #[test]
    fn the_old_image_answering_after_the_wait_is_not_a_restart() {
        let (outcome, asked) = restart_in_place_answered_after_the_wait_by("a");
        let error = outcome
            .expect_err("the old image still answers")
            .to_string();
        assert!(error.contains("still running its old image"), "{error}");
        assert!(error.contains("--hard"), "{error}");
        assert_eq!(asked, ["list", "handoff", "version", "version"]);
    }

    /// A daemon that refuses the handoff is left running: nothing is stopped
    /// or started in its place, and nothing more is asked of it.
    #[cfg(unix)]
    #[test]
    fn a_refused_handoff_leaves_the_server_alone() {
        let daemon = FakeDaemon::new(|msg| match msg {
            ClientMsg::Version => Some(version("a", true)),
            ClientMsg::List => Some(DaemonMsg::PaneList(vec![pane(1, true)])),
            ClientMsg::Handoff { .. } => Some(DaemonMsg::Error("a stop is under way".into())),
            other => panic!("not a question for this daemon: {other:?}"),
        });
        let lifecycle = Lifecycle {
            server_exe: &|| Ok(PathBuf::from("/nowhere/tty7-server")),
            ..untouchable()
        };
        let refused = restart_with(&daemon.client(), false, None, &lifecycle)
            .expect_err("the handoff was refused")
            .to_string();
        assert!(refused.contains("left running"), "{refused}");
        assert!(refused.contains("a stop is under way"), "{refused}");
        assert!(
            matches!(
                daemon.asked().as_slice(),
                [
                    ClientMsg::Version,
                    ClientMsg::List,
                    ClientMsg::Handoff { .. }
                ]
            ),
            "asked more of a daemon that refused"
        );
    }
}
