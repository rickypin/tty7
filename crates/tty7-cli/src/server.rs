use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::json;
use tty7_core::client::PaneClient;
use tty7_core::core::config;
use tty7_core::daemon::protocol::{FEATURE_HANDOFF, PaneInfo};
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
    restart_with(&PaneClient::local(), hard, target)
}

/// [`restart`], asking `client` what it serves. The stop and the start act on
/// the config directory's server, which `client` is everywhere but a test.
fn restart_with(client: &PaneClient, hard: bool, target: Option<u32>) -> Result<Outcome> {
    let Ok(old) = client.version() else {
        return start_reaping(target);
    };
    if !hard && old.has_feature(FEATURE_HANDOFF) {
        return restart_in_place(client, &old);
    }
    // Either `--hard`, or a daemon that cannot replace itself in place —
    // Windows, or a build from before the handoff existed. Stopping is the
    // only restart that daemon has, and it ends every session on it. The
    // default restart promises sessions kept, so without `--hard` it goes
    // ahead only when there is no session to end.
    if !hard {
        nothing_to_end(client.list())?;
    }
    let how = if hard {
        "stopped and started"
    } else {
        "stopped and started (this server cannot restart in place, and no session was running)"
    };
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
                    "stopped; sessions ended; pid {by} has claimed the seat since, and a server \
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
            format!("{how}; sessions ended; {}", r.human),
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

/// Refuses a restart that would end sessions without `--hard`: one or more
/// panes running, or no list to tell.
fn nothing_to_end(listed: std::io::Result<Vec<PaneInfo>>) -> Result<()> {
    let panes = listed.map_err(|e| {
        anyhow::anyhow!(
            "this server cannot restart in place, and its panes could not be listed to tell \
             whether a restart would end sessions: {e} — `tty7 server restart --hard` stops \
             and starts it, ending every session"
        )
    })?;
    let running: Vec<u64> = panes
        .iter()
        .filter(|pane| pane.alive)
        .map(|pane| pane.pane_id)
        .collect();
    if !running.is_empty() {
        bail!(
            "this server cannot restart in place, so a restart would end {} ({}) — \
             `tty7 server restart --hard` stops and starts it, ending them",
            sessions(running.len()),
            panes_named(&running),
        );
    }
    Ok(())
}

/// A pane that was running before a restart in place, and whether this
/// machine holds its pty. Only those cross: the daemon closes the others,
/// native-SSH panes whose pty is on the far host, at the exec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Running {
    id: u64,
    /// `None` when the daemon cannot say: a build from before it could.
    local_pty: Option<bool>,
}

fn running_panes(client: &PaneClient) -> std::io::Result<Vec<Running>> {
    Ok(client
        .list()?
        .into_iter()
        .filter(|pane| pane.alive)
        .map(|pane| Running {
            id: pane.pane_id,
            local_pty: client
                .procs(pane.pane_id)
                .ok()
                .and_then(|procs| procs.context)
                .map(|context| context.local_pty),
        })
        .collect())
}

/// What became of the panes that were running before a restart.
#[derive(Debug, Default, PartialEq, Eq)]
struct Receipt {
    /// Running before and after.
    kept: Vec<u64>,
    /// Running before and not after: no longer listed, or listed as ended.
    lost: Vec<u64>,
    /// Of `lost`, the ones with no pty on this machine.
    lost_without_local_pty: Vec<u64>,
    /// Running before, with no list afterwards to look them up in.
    unverified: Vec<u64>,
}

impl Receipt {
    /// `after` is `None` when it could not be listed. Panes that appear only
    /// after are not the restart's to answer for, and are left out.
    fn of(before: &[Running], after: Option<&[PaneInfo]>) -> Receipt {
        let mut receipt = Receipt::default();
        for pane in before {
            let Some(after) = after else {
                receipt.unverified.push(pane.id);
                continue;
            };
            if after.iter().any(|now| now.pane_id == pane.id && now.alive) {
                receipt.kept.push(pane.id);
            } else {
                receipt.lost.push(pane.id);
                if pane.local_pty == Some(false) {
                    receipt.lost_without_local_pty.push(pane.id);
                }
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
            "lost_without_local_pty": self.lost_without_local_pty,
            "unverified": self.unverified,
        })
    }

    /// What the human report says about the sessions, after the build.
    fn human(&self, after_error: Option<&str>) -> String {
        let before = self.kept.len() + self.lost.len() + self.unverified.len();
        if before == 0 {
            return "no session was running".to_string();
        }
        if !self.unverified.is_empty() {
            return format!(
                "the panes could not be listed afterwards{}, so whether {} ({}) kept running is \
                 not known — check `tty7 ls`",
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
        let mut human = format!(
            "{} of {} kept running; not running after it: {}",
            self.kept.len(),
            sessions(before),
            panes_named(&self.lost),
        );
        if !self.lost_without_local_pty.is_empty() {
            human.push_str(&format!(
                " — {} had no pty on this machine, as a native-SSH pane does, and a restart in \
                 place closes those",
                panes_named(&self.lost_without_local_pty),
            ));
        }
        human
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
    old: &tty7_core::daemon::protocol::DaemonVersion,
) -> Result<Outcome> {
    let exe = server_exe()?;
    let before = running_panes(client);
    client.hand_off(&exe).map_err(|e| {
        anyhow::anyhow!(
            "the server refused to restart in place and was left running: {e} — \
             `tty7 server restart --hard` stops and starts it instead; sessions end"
        )
    })?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Ok(new) = client.version()
            && new.instance != old.instance
        {
            let build = if new.build == old.build {
                format!("build {}", new.build)
            } else {
                format!("build {} -> {}", old.build, new.build)
            };
            let (said, panes, kept) = match &before {
                Err(e) => (
                    format!(
                        "the panes could not be listed beforehand ({e}), so which sessions kept \
                         running is not known — check `tty7 ls`"
                    ),
                    serde_json::Value::Null,
                    false,
                ),
                Ok(before) => {
                    let after = client.list();
                    let receipt = Receipt::of(before, after.as_deref().ok());
                    let error = after.as_ref().err().map(ToString::to_string);
                    (
                        receipt.human(error.as_deref()),
                        receipt.json(),
                        receipt.kept_them_all(),
                    )
                }
            };
            return report(
                format!("restarted in place ({build}); {said}"),
                json!({
                    "restarted": true,
                    "in_place": true,
                    "build": new.build,
                    "sessions_kept": kept,
                    "panes": panes,
                }),
            );
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    if client.version().is_ok() {
        // Still the old instance answering: the handoff was accepted but the
        // exec never landed. The daemon is intact, and so are its sessions.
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
             {START_TIMEOUT:?} — it still holds the server seat, so its sessions may yet \
             survive; give it a moment and check `tty7 server status`"
        );
    }
    // The seat is free: it went down mid-handoff, and its sessions with it;
    // what is left to restore is a serving endpoint. A daemon holding the
    // seat by the time `start` looks has claimed it since, and is not reaped
    // (`start_reaping`, at nobody).
    let panes = match &before {
        Ok(before) => Receipt::of(before, Some(&[])).json(),
        Err(_) => serde_json::Value::Null,
    };
    match start_reaping(None)? {
        Outcome::Report(r) => report(
            format!(
                "the server went away during the handoff, ending its sessions; {}",
                r.human
            ),
            json!({
                "restarted": true,
                "in_place": false,
                "sessions_kept": false,
                "panes": panes,
                "start": r.json,
            }),
        ),
        other => Ok(other),
    }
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

    fn running(id: u64, local_pty: Option<bool>) -> Running {
        Running { id, local_pty }
    }

    #[test]
    fn a_receipt_names_each_pane_that_was_running_by_what_became_of_it() {
        let before = [
            running(1, Some(true)),
            running(2, Some(true)),
            running(3, Some(false)),
            running(4, None),
        ];
        // 2 is gone from the list, 3 is listed as ended, 4 is gone and the
        // daemon could not say where its pty was; 9 is new.
        let after = [pane(1, true), pane(3, false), pane(9, true)];
        let receipt = Receipt::of(&before, Some(&after));
        assert_eq!(
            receipt,
            Receipt {
                kept: vec![1],
                lost: vec![2, 3, 4],
                lost_without_local_pty: vec![3],
                unverified: vec![],
            }
        );
        assert!(!receipt.kept_them_all());
        assert!(Receipt::of(&before[..1], Some(&after)).kept_them_all());
        assert!(Receipt::of(&[], None).kept_them_all(), "none to keep");
    }

    #[test]
    fn without_a_list_afterwards_every_pane_is_unverified() {
        let before = [running(1, Some(true)), running(2, Some(false))];
        let receipt = Receipt::of(&before, None);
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
        let all_kept = Receipt::of(&[running(1, Some(true))], Some(&[pane(1, true)]));
        assert_eq!(all_kept.human(None), "1 session kept running (pane 1)");

        let lost = Receipt::of(
            &[
                running(1, Some(true)),
                running(2, Some(true)),
                running(3, Some(false)),
            ],
            Some(&[pane(1, true)]),
        );
        let said = lost.human(None);
        assert!(
            said.starts_with("1 of 3 sessions kept running; not running after it: panes 2, 3"),
            "{said}"
        );
        assert!(said.contains("pane 3 had no pty on this machine"), "{said}");

        let unknown = Receipt::of(&[running(1, Some(true))], None);
        let said = unknown.human(Some("connection refused"));
        assert!(said.contains("(connection refused)"), "{said}");
        assert!(said.contains("1 session (pane 1)"), "{said}");
        assert!(said.contains("not known"), "{said}");

        assert_eq!(Receipt::default().human(None), "no session was running");
    }

    #[test]
    fn a_restart_that_cannot_keep_sessions_goes_ahead_only_with_none_running() {
        assert!(nothing_to_end(Ok(vec![])).is_ok());
        assert!(nothing_to_end(Ok(vec![pane(1, false)])).is_ok());

        let refused = nothing_to_end(Ok(vec![pane(1, false), pane(4, true), pane(6, true)]))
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

    /// A daemon that cannot restart in place, with a session running: the
    /// default restart is refused before anything is stopped. The stop would
    /// go to the config directory's server; the version and the list are all
    /// this one is asked.
    #[cfg(unix)]
    #[test]
    fn a_daemon_without_the_handoff_is_not_stopped_under_its_sessions() {
        use tty7_core::daemon::protocol::{ClientMsg, DaemonMsg, DaemonVersion};

        let dir = tempfile::tempdir().expect("a directory for the endpoint");
        let endpoint = dir.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&endpoint).expect("bind");
        let asked = std::thread::spawn(move || {
            let mut asked = Vec::new();
            // One request per connection, as `PaneClient` makes them.
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let msg = ClientMsg::read(&mut stream).expect("a request");
                let reply = match &msg {
                    ClientMsg::Version => {
                        let mut version = DaemonVersion::current();
                        version.features.retain(|f| f != FEATURE_HANDOFF);
                        DaemonMsg::Version(version)
                    }
                    ClientMsg::List => DaemonMsg::PaneList(vec![pane(7, true)]),
                    other => panic!("not a question for this daemon: {other:?}"),
                };
                reply.encode(&mut stream).expect("reply");
                asked.push(msg);
            }
            asked
        });

        let refused = restart_with(&PaneClient::at(&endpoint), false, None)
            .expect_err("a restart would end the session on pane 7")
            .to_string();
        assert!(refused.contains("1 session (pane 7)"), "{refused}");
        assert_eq!(
            asked.join().expect("the fake daemon"),
            vec![ClientMsg::Version, ClientMsg::List]
        );
    }
}
