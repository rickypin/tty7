//! SIGTERM, from both sides of the daemon.
//!
//! Sent to the daemon, it is the polite stop: whichever thread the kernel
//! hands it to, the daemon writes down every pane's screen and the machine
//! tree, and exits 0. Sent to a program running in a pane, it stops that
//! program, the way it would in any other terminal. The daemon used to block
//! SIGTERM in its threads and wait for it in one of them, which broke both:
//! threads started before the block took the default action and killed the
//! daemon with nothing written down, and every pane inherited the block, so
//! `kill` and `timeout` did nothing to what ran there.
//!
//! The probe for a pane is this test binary, run as the pane's program (see
//! [`signal_probe`]): it writes down which signals it started with blocked,
//! and what it started with each one set to do, before anything else could
//! change either. Then it sends itself SIGTERM, and writes down that it is
//! still there if it is.

#![cfg(unix)]

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::{PaneClient, PaneSession};
use tty7_core::daemon::protocol::{DaemonMsg, ShellSpec, WinSize};

const READY_WITHIN: Duration = Duration::from_secs(30);
const STREAM_WITHIN: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const EXIT_WITHIN: Duration = Duration::from_secs(10);

/// Set in the daemon's environment, and so in every pane's, to the file
/// [`signal_probe`] writes its report to.
///
/// A file, not the pane's screen: macOS throws away what a program printed
/// to its pty if the program has ended, closing its side, before the other
/// side read it. The probe ends straight after it reports, so the daemon only
/// saw the report if its reader ran in between, and on a busy machine it
/// sometimes did not: the report was lost whole.
const PROBE: &str = "TTY7_TEST_SIGNAL_PROBE";

/// The name of that file, in the daemon's directory.
const REPORT: &str = "signal-report";

/// What [`signal_probe`] writes down if SIGTERM did not end it.
const SURVIVED_SIGTERM: &str = "SURVIVED_SIGTERM";

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    /// A daemon whose launcher had `blocked` blocked, the way a daemon started
    /// from a pane of an older build has SIGTERM blocked, and SIGTERM and
    /// SIGUSR2 at their defaults, whatever this test process has them at.
    fn start_with_blocked(blocked: &'static [libc::c_int]) -> Daemon {
        Self::start(blocked, None)
    }

    /// [`Daemon::start_with_blocked`], and with a soft limit of `open_files`
    /// descriptors when given, under a hard limit left as it was.
    fn start(blocked: &'static [libc::c_int], open_files: Option<libc::rlim_t>) -> Daemon {
        let dir = tempfile::TempDir::new().unwrap();
        let mut command = Command::new(Self::binary());
        command
            .arg("--daemon")
            .arg("--config-dir")
            .arg(dir.path())
            .env("TTY7_DATA_DIR", dir.path())
            .env("TTY7_CONTROL_SOCK", dir.path().join("control.sock"))
            .env(PROBE, dir.path().join(REPORT))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(move || {
                for signal in [libc::SIGTERM, libc::SIGUSR2] {
                    if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                for &signal in blocked {
                    libc::sigaddset(&mut set, signal);
                }
                if libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(soft) = open_files {
                    let mut limits: libc::rlimit = std::mem::zeroed();
                    if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    limits.rlim_cur = soft;
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &limits) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("start tty7-server --daemon");
        let daemon = Daemon { child, dir };
        daemon.await_ready();
        daemon
    }

    fn binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"))
    }

    fn panes(&self) -> PaneClient {
        PaneClient::at(self.dir.path().join("daemon.sock"))
    }

    #[cfg(target_os = "linux")]
    fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    #[cfg(target_os = "linux")]
    fn snapshot_of(&self, pane_id: u64) -> Option<Vec<u8>> {
        std::fs::read(
            self.dir
                .path()
                .join("scrollback")
                .join(format!("{pane_id}.bin")),
        )
        .ok()
    }

    fn instance(&self) -> String {
        self.panes()
            .version()
            .expect("the daemon answers its version")
            .instance
    }

    fn await_ready(&self) {
        let deadline = Instant::now() + READY_WITHIN;
        while self.panes().version().is_err() {
            assert!(
                Instant::now() < deadline,
                "the daemon did not open its pane endpoint within {READY_WITHIN:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(target_os = "linux")]
    fn await_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + EXIT_WITHIN;
        loop {
            if let Some(status) = self.child.try_wait().expect("query the daemon's state") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not exit within {EXIT_WITHIN:?} of SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn size() -> WinSize {
    WinSize {
        cols: 100,
        rows: 30,
        cell_w: 8,
        cell_h: 16,
    }
}

#[cfg(target_os = "linux")]
fn windows_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Everything the pane prints, up to the end of its program.
fn output_until_exit(session: &mut PaneSession) -> Vec<u8> {
    let mut seen = Vec::new();
    loop {
        match session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                seen.extend_from_slice(&bytes)
            }
            Ok(DaemonMsg::Exited { .. }) => return seen,
            Ok(_) => {}
            Err(e) => panic!(
                "the pane stream ended before its program did: {e}; saw {:?}",
                String::from_utf8_lossy(&seen)
            ),
        }
    }
}

#[cfg(target_os = "linux")]
fn collect_until(session: &mut PaneSession, marker: &[u8]) {
    let mut seen = Vec::new();
    while !windows_contain(&seen, marker) {
        match session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                seen.extend_from_slice(&bytes)
            }
            Ok(DaemonMsg::Exited { code }) => panic!(
                "the pane exited ({code:?}) before {:?} appeared; saw {:?}",
                String::from_utf8_lossy(marker),
                String::from_utf8_lossy(&seen)
            ),
            Ok(_) => {}
            Err(e) => panic!(
                "the pane stream ended early: {e}; saw {:?}",
                String::from_utf8_lossy(&seen)
            ),
        }
    }
}

/// Not a test of its own: what a pane runs as its program, in a daemon
/// started with [`PROBE`] set. Writes down what each signal was at when the
/// program started — blocked or not, and its action — and then whether
/// SIGTERM ends it. Elsewhere, it does nothing.
#[test]
fn signal_probe() {
    use std::io::Write as _;

    let Some(report) = std::env::var_os(PROBE) else {
        return;
    };
    fn state(signal: libc::c_int) -> String {
        let (blocked, action) = unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask);
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut action);
            (libc::sigismember(&mask, signal) == 1, action.sa_sigaction)
        };
        let action = match action {
            libc::SIG_DFL => "default",
            libc::SIG_IGN => "ignored",
            _ => "caught",
        };
        format!("{},{action}", if blocked { "blocked" } else { "unblocked" })
    }
    let started = format!(
        "SIGNAL_STATE term={} usr2={} END",
        state(libc::SIGTERM),
        state(libc::SIGUSR2)
    );
    // Unbuffered: each `writeln!` is in the file before the next step runs.
    let mut out = std::fs::File::create(report).expect("create the probe's report");
    let _ = writeln!(out, "{started}");
    unsafe { libc::raise(libc::SIGTERM) };
    let _ = writeln!(out, "{SURVIVED_SIGTERM}");
    std::process::exit(0);
}

/// Run [`signal_probe`] as the program of a new pane and, once it has ended,
/// say what it wrote down.
fn probe_a_pane(daemon: &Daemon) -> String {
    // An earlier probe's report is not this one's answer.
    let report = daemon.dir.path().join(REPORT);
    match std::fs::remove_file(&report) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("clear an earlier probe's report: {e}"),
    }
    let shell = ShellSpec {
        program: std::env::current_exe()
            .expect("this test binary")
            .to_string_lossy()
            .into_owned(),
        args: ["--exact", "signal_probe", "--nocapture", "--test-threads=1"]
            .map(String::from)
            .to_vec(),
        args_are_tty7_defaults: false,
    };
    let mut session = daemon
        .panes()
        .spawn(None, size(), Some(shell), None, None)
        .expect("spawn the probe pane");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    let printed = output_until_exit(&mut session);
    std::fs::read_to_string(&report).unwrap_or_else(|e| {
        panic!(
            "the probe wrote no report ({e}); the pane printed {:?}",
            String::from_utf8_lossy(&printed)
        )
    })
}

fn assert_term_reaches_the_pane_and_usr2_stays_held(report: &str) {
    let state = report
        .split("SIGNAL_STATE ")
        .nth(1)
        .and_then(|rest| rest.split(" END").next())
        .unwrap_or_else(|| panic!("the probe did not report; it wrote {report:?}"));
    assert!(
        state.contains("term=unblocked,default"),
        "a program in a pane must start with SIGTERM unblocked and at its default, or \
         `kill` and `timeout` cannot stop it; it started with {state:?}"
    );
    assert!(
        state.contains("usr2=blocked,default"),
        "the launcher blocked SIGUSR2 and the pane lost that: the daemon changed more than \
         SIGTERM; the pane started with {state:?}"
    );
    assert!(
        !report.contains(SURVIVED_SIGTERM),
        "SIGTERM did not end the program in the pane; it wrote {report:?}"
    );
}

#[test]
fn a_program_in_a_pane_can_be_stopped_with_sigterm() {
    let daemon = Daemon::start_with_blocked(&[libc::SIGUSR2]);
    assert_term_reaches_the_pane_and_usr2_stays_held(&probe_a_pane(&daemon));
}

/// A daemon started from a pane of an older build inherits that pane's
/// blocked SIGTERM. It must not pass it on.
#[test]
fn a_daemon_launched_with_sigterm_blocked_does_not_pass_the_block_on() {
    let daemon = Daemon::start_with_blocked(&[libc::SIGTERM, libc::SIGUSR2]);
    assert_term_reaches_the_pane_and_usr2_stays_held(&probe_a_pane(&daemon));
}

/// The image a handoff starts is a new program in an old process: it keeps
/// the signal mask of the thread that called `exec`, which is one of the
/// daemon's connection threads.
#[test]
fn after_a_handoff_a_program_in_a_new_pane_can_still_be_stopped_with_sigterm() {
    let daemon = Daemon::start_with_blocked(&[libc::SIGUSR2]);
    let before = daemon.instance();
    daemon
        .panes()
        .hand_off(&Daemon::binary())
        .expect("the daemon hands over");
    daemon.await_ready();
    assert_ne!(daemon.instance(), before, "a new image is answering");

    assert_term_reaches_the_pane_and_usr2_stays_held(&probe_a_pane(&daemon));
}

/// Between the `exec` and the new image catching SIGTERM there is a moment
/// in which SIGTERM has its default action again, and the process holds every
/// pane. The thread that execs blocks SIGTERM so that one arriving then waits
/// to be caught. Hand the daemon to a script instead of a daemon, and the
/// script can say what it started with.
#[cfg(target_os = "linux")]
#[test]
fn a_handoff_crosses_the_exec_with_sigterm_blocked() {
    use std::os::unix::fs::PermissionsExt as _;

    let daemon = Daemon::start_with_blocked(&[]);
    let report = daemon.dir.path().join("exec-mask");
    let script = daemon.dir.path().join("report-mask");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nexec grep '^SigBlk:' /proc/$$/status > '{}'\n",
            report.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The daemon is gone once the script runs, so how the request ends says
    // nothing; the report is the answer.
    let _ = daemon.panes().hand_off(&script);
    let deadline = Instant::now() + READY_WITHIN;
    let line = loop {
        match std::fs::read_to_string(&report) {
            Ok(line) if line.ends_with('\n') => break line,
            _ => {
                assert!(
                    Instant::now() < deadline,
                    "the handoff never ran the script"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let mask = u64::from_str_radix(line.trim_start_matches("SigBlk:").trim(), 16)
        .unwrap_or_else(|e| panic!("unreadable mask {line:?}: {e}"));
    assert_ne!(
        mask & (1 << (libc::SIGTERM - 1)),
        0,
        "the new image started with SIGTERM unblocked, so a SIGTERM before it is caught \
         kills the process and every pane in it; SigBlk was {line:?}"
    );
}

/// A process-directed SIGTERM goes to whichever thread the kernel picks, and a
/// thread-directed one to that thread, so every thread that can take it has
/// to end up in the same clean shutdown. The control listener is the thread
/// that used to start before SIGTERM was blocked, and took its default action;
/// Linux lets the test aim at it.
#[cfg(target_os = "linux")]
#[test]
fn sigterm_to_the_control_listener_writes_everything_down_and_exits_cleanly() {
    use std::os::unix::process::ExitStatusExt as _;

    const MARKER: &[u8] = b"tty7_written_down";

    let mut daemon = Daemon::start_with_blocked(&[]);
    let mut session = daemon
        .panes()
        .spawn(
            None,
            size(),
            Some(ShellSpec {
                program: "/bin/sh".into(),
                args: Vec::new(),
                args_are_tty7_defaults: false,
            }),
            None,
            None,
        )
        .expect("spawn a pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session
        .input(b"echo tty7_written_''down\r")
        .expect("the shell takes input");
    collect_until(&mut session, MARKER);

    // What the snapshot keeper may have written on its own is not the answer.
    match std::fs::remove_file(
        daemon
            .dir
            .path()
            .join("scrollback")
            .join(format!("{pane_id}.bin")),
    ) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => panic!("clear the pane's earlier snapshot: {e}"),
    }
    let listener = thread_named(daemon.pid(), "tty7-control-li")
        .expect("the daemon runs a control listener thread");
    let sent = unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            daemon.pid() as libc::c_long,
            listener as libc::c_long,
            libc::SIGTERM as libc::c_long,
        )
    };
    assert_eq!(sent, 0, "tgkill: {}", std::io::Error::last_os_error());

    let status = daemon.await_exit();
    assert_eq!(
        (status.code(), status.signal()),
        (Some(0), None),
        "SIGTERM killed the daemon outright instead of stopping it; nothing was written down"
    );
    let snapshot = daemon
        .snapshot_of(pane_id)
        .expect("the pane's screen is written down on SIGTERM");
    assert!(
        windows_contain(&snapshot, MARKER),
        "the written-down screen is missing what the pane showed"
    );
}

/// A launcher can leave the daemon a soft limit with one descriptor to spare
/// and room under the hard limit. Catching SIGTERM takes two (a socket pair,
/// see `daemon::sigterm`), so the limit has to be raised before it is caught.
/// Caught first, the catch fails and SIGTERM stays at its default: the
/// raised limit lets the daemon serve, and its stop then kills it with
/// nothing written down.
///
/// Linux only: how many descriptors a process needs on its way to `main` is
/// the loader's business, and four (the three standard ones, and one for the
/// loader to open each library with) is enough for Linux's.
#[cfg(target_os = "linux")]
#[test]
fn a_daemon_launched_with_one_descriptor_to_spare_still_stops_cleanly() {
    use std::os::unix::process::ExitStatusExt as _;

    let mut daemon = Daemon::start(&[], Some(4));
    let sent = unsafe { libc::kill(daemon.pid(), libc::SIGTERM) };
    assert_eq!(sent, 0, "kill: {}", std::io::Error::last_os_error());
    let status = daemon.await_exit();
    assert_eq!(
        (status.code(), status.signal()),
        (Some(0), None),
        "SIGTERM killed the daemon outright: it was not caught, though the daemon serves"
    );
}

/// The thread of `pid` called `name`, as `/proc` spells it: Linux keeps the
/// first 15 bytes of a thread's name.
#[cfg(target_os = "linux")]
fn thread_named(pid: libc::pid_t, name: &str) -> Option<libc::pid_t> {
    let tasks = std::path::Path::new("/proc")
        .join(pid.to_string())
        .join("task");
    std::fs::read_dir(tasks).ok()?.flatten().find_map(|task| {
        let comm = std::fs::read_to_string(task.path().join("comm")).ok()?;
        if comm.trim_end() == name {
            task.file_name().to_str()?.parse().ok()
        } else {
            None
        }
    })
}
