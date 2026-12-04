//! Guards for #667: a daemon can survive with its endpoint unlinked and its
//! pidfile gone, holding the singleton seat against every later launch. The
//! reap must still find it — through the pid recorded in the lock file — and
//! must still recognise it when its executable has been deleted under it,
//! which is what every update that replaces the installation does.
//!
//! The reap acts on this config directory's daemon and no other: a pidfile
//! can name a pid the OS has since given to another directory's daemon, which
//! is called `tty7-server` too, so only the process holding this directory's
//! seat is ever signalled.
//!
//! Unix-only: the tests drive the daemon through unix sockets and signals.
//! One process-wide config dir (`set_config_dir` is first-wins), so the tests
//! serialize on a mutex and each cleans up the daemon it started.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tty7_core::client::PaneClient;

const READY_WITHIN: Duration = Duration::from_secs(30);
const DEAD_WITHIN: Duration = Duration::from_secs(5);

/// The one config dir every test here shares, pinned into `tty7_core` on
/// first use. `set_config_dir` is first-wins for the whole process, so a
/// per-test directory would silently leave later tests reaping in the first
/// test's directory.
fn pinned_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        sweep_dead_runs();
        let dir = std::env::temp_dir().join(format!("tty7-reap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the shared config dir");
        tty7_core::core::config::set_config_dir(dir.clone());
        dir
    })
}

/// Removes `tty7-reap-<pid>` directories whose creating test run is gone —
/// the pid in the name keeps concurrent runs apart, and is also what says a
/// leftover is safe to delete.
fn sweep_dead_runs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("tty7-reap-"))
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
            .filter(|&pid| pid > 0)
        else {
            continue;
        };
        let gone = unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn serialized() -> std::sync::MutexGuard<'static, ()> {
    static GATE: Mutex<()> = Mutex::new(());
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn clear_stale_files(dir: &Path) {
    for name in ["daemon.sock", "daemon.pid", "control.sock"] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

fn spawn_daemon_from(exe: &Path, dir: &Path) -> Child {
    Command::new(exe)
        .arg("--daemon")
        .arg("--config-dir")
        .arg(dir)
        .env("TTY7_DATA_DIR", dir)
        .env("TTY7_CONTROL_SOCK", dir.join("control.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start tty7-server --daemon")
}

fn await_ready(dir: &Path) {
    let endpoint = dir.join("daemon.sock");
    let deadline = Instant::now() + READY_WITHIN;
    while PaneClient::at(&endpoint).version().is_err() || !dir.join("daemon.pid").exists() {
        assert!(
            Instant::now() < deadline,
            "tty7-server did not open its endpoint within {READY_WITHIN:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Collects the child the moment it dies: outside tests the daemon is
/// nobody's child, and a zombie would read as alive to the reap's liveness
/// poll — and to this test's.
fn collect_on_exit(
    child: Child,
) -> std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>> {
    std::thread::spawn(move || {
        let mut child = child;
        child.wait()
    })
}

/// Whether a stop or a reap can name the seat's holder here, which it must
/// to signal it: on Linux only where `/proc` shows this process's own pid
/// namespace (`singleton::seat`), and on macOS from the records. A test of
/// the reap skips where it cannot, rather than fail on a refusal that is
/// right.
fn holders_are_named() -> bool {
    #[cfg(target_os = "linux")]
    {
        let named = std::fs::read_to_string("/proc/self/status").is_ok_and(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("NStgid:"))
                .is_some_and(|pids| {
                    let mut pids = pids.split_whitespace();
                    pids.next() == Some(std::process::id().to_string().as_str())
                        && pids.next().is_none()
                })
        });
        if !named {
            eprintln!("/proc does not show this process's pid namespace: no seat holder is named");
        }
        named
    }
    #[cfg(not(target_os = "linux"))]
    true
}

fn assert_dies(pid: u32, what: &str) {
    let deadline = Instant::now() + DEAD_WITHIN;
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        if Instant::now() >= deadline {
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            panic!("{what}: the daemon (pid {pid}) is still holding the seat");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The #667 state itself: endpoint unlinked, pidfile gone, the seat still
/// held by a live daemon. `stop` must find the survivor through the pid the
/// lock file records and reap it — and a fresh daemon must then be able to
/// take the seat.
#[test]
fn a_seat_holder_with_no_pidfile_is_still_found_and_reaped() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    assert_eq!(
        std::fs::read_to_string(dir.join("daemon.lock"))
            .unwrap()
            .trim(),
        pid.to_string(),
        "the lock file names the daemon holding the seat"
    );
    let waiter = collect_on_exit(child);

    // What #667 reports after quit-and-stop: both names for the process are
    // gone; only the seat (and the pid recorded in it) remains.
    std::fs::remove_file(dir.join("daemon.sock")).unwrap();
    std::fs::remove_file(dir.join("daemon.pid")).unwrap();

    tty7_core::daemon::spawn::stop();

    assert_dies(pid, "stop() with no pidfile");
    waiter
        .join()
        .unwrap()
        .expect("collect the reaped daemon's exit");

    // The user-visible acceptance: the next launch gets the seat instead of
    // standing down and timing out red.
    let second = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let second_pid = second.id();
    await_ready(dir);
    let waiter = collect_on_exit(second);
    tty7_core::daemon::spawn::stop();
    assert_dies(second_pid, "cleanup stop");
    waiter.join().unwrap().expect("collect the second daemon");
}

/// `reap_stranded` is the road `tty7 server start` takes into the #667
/// state (the GUI's `ensure_running` deliberately does not reap); it must
/// clear the survivor the same way `stop` does — after granting the grace a
/// daemon mid-handoff would need.
#[test]
fn reap_stranded_clears_a_seat_holder_with_no_pidfile() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);

    std::fs::remove_file(dir.join("daemon.sock")).unwrap();
    std::fs::remove_file(dir.join("daemon.pid")).unwrap();

    tty7_core::daemon::spawn::reap_stranded();

    assert_dies(pid, "reap_stranded() with no pidfile");
    waiter
        .join()
        .unwrap()
        .expect("collect the reaped daemon's exit");
    assert_eq!(
        std::fs::read_to_string(dir.join("daemon.lock")).unwrap(),
        "",
        "a confirmed reap clears the dead holder's record from the lock file"
    );
}

/// The grace's other half: a holder that answers the handshake is healthy —
/// mid-startup, mid-handoff, or simply fine — and `reap_stranded` must leave
/// it completely alone. This is the guard against the reap ending a daemon
/// that is carrying every live session across an exec.
#[test]
fn a_holder_that_answers_the_handshake_is_left_alone() {
    let _gate = serialized();
    let dir = pinned_dir();
    clear_stale_files(dir);

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);

    tty7_core::daemon::spawn::reap_stranded();

    assert!(
        unsafe { libc::kill(pid as libc::pid_t, 0) } == 0,
        "a healthy daemon must survive reap_stranded untouched"
    );
    assert!(
        PaneClient::at(&dir.join("daemon.sock")).version().is_ok(),
        "and still be serving on its endpoint"
    );

    tty7_core::daemon::spawn::stop();
    assert_dies(pid, "cleanup stop");
    waiter.join().unwrap().expect("collect the daemon");
}

/// The startup grace must not excuse a holder that merely *connects*: a
/// wedged daemon's listener still completes connections out of the kernel's
/// backlog while answering nothing. Health is an answered handshake — a
/// live, connectable, silent holder is exactly what the reap is for.
#[test]
fn a_connectable_holder_that_answers_nothing_is_still_reaped() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);

    // Frozen mid-service: the kernel keeps completing connections on its
    // listener, the process answers nothing — the closest reproducible stand-
    // in for a daemon wedged in its main loop.
    assert_eq!(
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) },
        0,
        "freeze the daemon"
    );
    assert!(
        std::os::unix::net::UnixStream::connect(dir.join("daemon.sock")).is_ok(),
        "a frozen daemon's endpoint still connects — that is the trap"
    );

    tty7_core::daemon::spawn::reap_stranded();

    assert_dies(pid, "reap_stranded() against a connectable, silent holder");
    waiter
        .join()
        .unwrap()
        .expect("collect the reaped daemon's exit");
}

/// A daemon whose executable was deleted under it — every update that
/// replaces the installation — must still read as ours. `proc_pidpath` fails
/// outright for such a process on macOS, and treating that as "not our
/// daemon" dropped the pidfile without reaping anyone: the other road into
/// the #667 lockout.
#[test]
fn a_daemon_running_from_a_deleted_executable_is_still_ours_to_reap() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);

    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let copied = bin_dir.join("tty7-server");
    std::fs::copy(env!("CARGO_BIN_EXE_tty7-server"), &copied).unwrap();

    let child = spawn_daemon_from(&copied, dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);

    std::fs::remove_file(&copied).unwrap();
    // Unlinked so stop() cannot simply ask for a shutdown: the reap's
    // identity check is the code under test, and it only runs against a
    // process that would not die politely. The pidfile stays — the pid
    // source here is the ordinary one; what is broken is the executable.
    std::fs::remove_file(dir.join("daemon.sock")).unwrap();

    tty7_core::daemon::spawn::stop();

    assert_dies(pid, "stop() with the executable deleted");
    waiter
        .join()
        .unwrap()
        .expect("collect the reaped daemon's exit");
    assert!(
        !dir.join("daemon.pid").exists(),
        "a confirmed reap clears the pidfile"
    );
}

/// A daemon in a config directory of its own, the way another tty7 on the
/// same machine runs one — a second user setup, a test, a development build.
/// Killed when dropped.
struct Elsewhere {
    child: Child,
    dir: PathBuf,
}

impl Elsewhere {
    fn start() -> Elsewhere {
        let dir = pinned_dir().join("elsewhere");
        std::fs::create_dir_all(&dir).expect("create the other config dir");
        clear_stale_files(&dir);
        let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), &dir);
        await_ready(&dir);
        Elsewhere { child, dir }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn assert_serving(&mut self, after: &str) {
        assert!(
            self.child
                .try_wait()
                .expect("query the other daemon")
                .is_none(),
            "{after}: the other config directory's daemon (pid {}) was killed",
            self.pid()
        );
        assert!(
            PaneClient::at(self.dir.join("daemon.sock"))
                .version()
                .is_ok(),
            "{after}: the other config directory's daemon stopped answering"
        );
    }
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// This directory's daemon is gone, and the pid in its pidfile has since gone
/// to another directory's daemon. Neither `stop` nor `reap_stranded` may
/// touch it; the record is what is stale.
#[test]
fn a_stale_pidfile_naming_another_directorys_daemon_does_not_get_it_reaped() {
    let _gate = serialized();
    let dir = pinned_dir();
    clear_stale_files(dir);
    let mut other = Elsewhere::start();

    std::fs::write(dir.join("daemon.pid"), other.pid().to_string()).unwrap();
    tty7_core::daemon::spawn::stop();
    other.assert_serving("stop()");
    assert!(
        !dir.join("daemon.pid").exists(),
        "stop() clears the stale record"
    );

    std::fs::write(dir.join("daemon.pid"), other.pid().to_string()).unwrap();
    tty7_core::daemon::spawn::reap_stranded();
    other.assert_serving("reap_stranded()");
    assert!(
        !dir.join("daemon.pid").exists(),
        "reap_stranded() clears the stale record"
    );
}

/// The same stale record with this directory's daemon running: `stop` ends
/// that one, and only that one.
#[test]
fn stop_ends_this_directorys_daemon_and_not_the_one_a_stale_pidfile_names() {
    let _gate = serialized();
    let dir = pinned_dir();
    clear_stale_files(dir);
    let mut other = Elsewhere::start();

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);
    std::fs::write(dir.join("daemon.pid"), other.pid().to_string()).unwrap();

    tty7_core::daemon::spawn::stop();

    assert_dies(
        pid,
        "stop() with a pidfile naming another directory's daemon",
    );
    waiter.join().unwrap().expect("collect the stopped daemon");
    other.assert_serving("stop() of this directory");
}

/// And with this directory's daemon wedged: `reap_stranded` reaps the
/// process holding the seat, not the one the pidfile names.
#[test]
fn reap_stranded_reaps_the_seat_holder_not_the_pid_in_a_stale_pidfile() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);
    let mut other = Elsewhere::start();

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);
    assert_eq!(
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) },
        0,
        "freeze the daemon"
    );
    std::fs::write(dir.join("daemon.pid"), other.pid().to_string()).unwrap();

    tty7_core::daemon::spawn::reap_stranded();

    assert_dies(
        pid,
        "reap_stranded() with a pidfile naming another directory's daemon",
    );
    waiter.join().unwrap().expect("collect the reaped daemon");
    other.assert_serving("reap_stranded() of this directory");
}

/// The lock file's record is a candidate, never the holder by itself. A
/// daemon of an older build holds the seat without writing its pid, over a
/// number left there by whoever held it before — and the OS may since have
/// given that number to another directory's daemon. `stop` reaps the
/// process the kernel says holds the seat, where the kernel will say (Linux),
/// and otherwise reaps nobody and says the seat is still held. Never the
/// process the record names.
#[test]
fn a_stale_lock_record_naming_another_directorys_daemon_does_not_get_it_reaped() {
    let _gate = serialized();
    let dir = pinned_dir();
    clear_stale_files(dir);
    let mut other = Elsewhere::start();

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);
    // Unreachable and unrecorded: nothing names this daemon but the seat it
    // holds, and the record names the other one.
    std::fs::remove_file(dir.join("daemon.sock")).unwrap();
    std::fs::remove_file(dir.join("daemon.pid")).unwrap();
    std::fs::write(dir.join("daemon.lock"), other.pid().to_string()).unwrap();

    let freed = tty7_core::daemon::spawn::stop();

    other.assert_serving("stop() with the lock file naming it");
    if cfg!(target_os = "linux") && holders_are_named() {
        assert!(
            freed,
            "the kernel named the holder, so the seat ends up free"
        );
        assert_dies(pid, "stop() with a stale lock record");
        waiter.join().unwrap().expect("collect the reaped daemon");
        assert_eq!(
            std::fs::read_to_string(dir.join("daemon.lock")).unwrap(),
            "",
            "and the stale record goes with it"
        );
    } else {
        assert!(!freed, "a holder nothing can name is reported, not freed");
        assert!(
            unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 && !waiter.is_finished(),
            "and left alone: nothing proved it is this directory's daemon"
        );
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        waiter.join().unwrap().expect("collect the daemon");
    }
}

/// A daemon that has only just claimed the seat has not written its pid
/// yet, and one of an older build never does: the record is empty. The
/// pidfile still names it, and it has the lock file open, so it is the
/// holder.
#[test]
fn an_unrecorded_seat_holder_its_pidfile_names_is_reaped() {
    let _gate = serialized();
    if !holders_are_named() {
        return;
    }
    let dir = pinned_dir();
    clear_stale_files(dir);

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);
    // Unlinked so that the shutdown request cannot reach it: what is under
    // test is finding the holder to reap.
    std::fs::remove_file(dir.join("daemon.sock")).unwrap();
    std::fs::write(dir.join("daemon.lock"), "").unwrap();

    assert!(
        tty7_core::daemon::spawn::stop(),
        "the holder was named and reaped, so the seat ends up free"
    );
    assert_dies(pid, "stop() with an empty lock record");
    waiter.join().unwrap().expect("collect the reaped daemon");
    assert!(
        !dir.join("daemon.pid").exists(),
        "a confirmed reap clears the pidfile"
    );
}

/// `tty7-server --stop-instance`, against this directory and nothing else.
fn stop_instance(dir: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_tty7-server"))
        .arg("--stop-instance")
        .arg("--config-dir")
        .arg(dir)
        .env("TTY7_DATA_DIR", dir)
        .env_remove("TTY7_CONFIG_DIR")
        .env_remove("TTY7_CONTROL_SOCK")
        .stdin(Stdio::null())
        .output()
        .expect("run tty7-server --stop-instance")
}

/// `--stop-instance` is what a remote restart goes by: it succeeds only if
/// no daemon holds the directory once it is done. Nothing there is success;
/// a daemon there is stopped, and success; a holder it cannot prove is this
/// directory's daemon is left alone, and failure — the restart then stops
/// rather than launching a server that would only stand down.
#[test]
fn stop_instance_succeeds_only_when_the_seat_ends_up_free() {
    use std::os::unix::io::AsRawFd as _;

    let _gate = serialized();
    let dir = pinned_dir();
    clear_stale_files(dir);

    let out = stop_instance(dir);
    assert!(
        out.status.success(),
        "nothing to stop is not a failure to stop it: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let child = spawn_daemon_from(Path::new(env!("CARGO_BIN_EXE_tty7-server")), dir);
    let pid = child.id();
    await_ready(dir);
    let waiter = collect_on_exit(child);
    let out = stop_instance(dir);
    assert!(
        out.status.success(),
        "a daemon stopped is success: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_dies(pid, "--stop-instance");
    waiter.join().unwrap().expect("collect the stopped daemon");

    // This test process takes the seat: a holder that is not a tty7 server.
    let seat = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("daemon.lock"))
        .unwrap();
    let deadline = Instant::now() + READY_WITHIN;
    while unsafe { libc::flock(seat.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        assert!(Instant::now() < deadline, "take the seat");
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = stop_instance(dir);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a seat still held is a failure, whoever holds it"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("a daemon still holds this config directory"),
        "and says so: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Reaching here at all says the holder was not signalled.
    drop(seat);
}
