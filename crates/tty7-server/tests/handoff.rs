//! The daemon replaces its own binary and the shells never notice.
//!
//! Everything else about a handoff can be checked in a unit test — the blob
//! round-trips, the flags parse, the ids keep climbing. None of that answers
//! the only question that matters, which is whether the process on the other
//! end of the pty is still the same process afterwards. So this runs a real
//! daemon, puts a real shell in a real pty, and asks the shell.
//!
//! The proof is a variable. `tty7_kept=…` lives in that shell's memory and
//! nowhere else: no file has it, the daemon has never seen it, and a shell
//! started after the handoff would answer with an empty string. Getting the
//! value back is something only the original process can do.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tty7_core::client::{PaneClient, PaneSession};
use tty7_core::daemon::protocol::{DaemonMsg, ShellSpec, WinSize};

#[cfg(target_os = "linux")]
mod silent_mount;

const READY_WITHIN: Duration = Duration::from_secs(30);
const STREAM_WITHIN: Duration = Duration::from_secs(30);

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn start() -> Daemon {
        Self::start_with(|_, _| {}).expect("start tty7-server --daemon")
    }

    /// `prepare` gets the command and the daemon's directory before it runs.
    fn start_with(prepare: impl FnOnce(&mut Command, &Path)) -> std::io::Result<Daemon> {
        let dir = tempfile::TempDir::new().unwrap();
        let mut cmd = Command::new(Self::binary());
        cmd.arg("--daemon")
            .arg("--config-dir")
            .arg(dir.path())
            .env("HOME", dir.path())
            .env_remove("HISTFILE")
            .env("TTY7_DATA_DIR", dir.path())
            .env("TTY7_CONTROL_SOCK", dir.path().join("control.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare(&mut cmd, dir.path());
        let child = cmd.spawn()?;
        let daemon = Daemon { child, dir };
        daemon.await_ready();
        Ok(daemon)
    }

    fn binary() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_tty7-server"))
    }

    fn panes(&self) -> PaneClient {
        PaneClient::at(self.dir.path().join("daemon.sock"))
    }

    /// The pid the daemon records for itself. An `exec` keeps it; stopping and
    /// starting cannot.
    fn recorded_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.dir.path().join("daemon.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// A fresh uuid per program image: it is minted on first use and lives in
    /// memory, so it survives anything except being replaced. Together with the
    /// pid it pins down exactly what happened — same pid and a new instance is
    /// an `exec` and nothing else.
    fn instance(&self) -> String {
        self.panes()
            .version()
            .expect("the daemon answers its version")
            .instance
    }

    fn await_ready(&self) {
        let deadline = Instant::now() + READY_WITHIN;
        loop {
            if self.panes().version().is_ok() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not open its pane endpoint within {READY_WITHIN:?}"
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

fn interactive_shell() -> ShellSpec {
    ShellSpec {
        program: "/bin/sh".into(),
        args: Vec::new(),
        args_are_tty7_defaults: false,
    }
}

fn windows_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn collect_until(session: &mut PaneSession, marker: &[u8]) -> Vec<u8> {
    let mut seen: Vec<u8> = Vec::new();
    loop {
        match session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                let from = seen.len().saturating_sub(marker.len());
                seen.extend_from_slice(&bytes);
                if windows_contain(&seen[from..], marker) {
                    return seen;
                }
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

#[test]
fn a_handoff_keeps_the_process_the_pty_and_the_shell_that_is_on_it() {
    let daemon = Daemon::start();
    let panes = daemon.panes();
    let before_pid = daemon.recorded_pid().expect("the daemon records its pid");
    let before_instance = daemon.instance();

    let mut session = panes
        .spawn(None, size(), Some(interactive_shell()), None, None)
        .expect("spawn an interactive pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");

    // Put something in this shell's memory that exists nowhere else, and print
    // a marker so we know the shell has read its input before we hand over.
    session
        .input(b"tty7_kept=survivor; echo tty7_before_$tty7_kept\r")
        .expect("the shell takes input");
    collect_until(&mut session, b"tty7_before_survivor");
    drop(session);

    panes
        .hand_off(&Daemon::binary())
        .expect("the daemon hands over");
    daemon.await_ready();

    assert_eq!(
        daemon.recorded_pid(),
        Some(before_pid),
        "an exec keeps the process; a different pid here would mean the daemon stopped and \
         started, which is the thing this is supposed to avoid"
    );
    assert_ne!(
        daemon.instance(),
        before_instance,
        "and a *new image* has to be what is answering — without this the test would pass just \
         as well if the handoff had quietly done nothing at all"
    );

    let mut session = panes
        .attach(pane_id, size())
        .expect("the pane is still there under the same id");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");

    // The replay is the ring the previous image was holding.
    let replayed = collect_until(&mut session, b"tty7_before_survivor");
    assert!(
        windows_contain(&replayed, b"tty7_before_survivor"),
        "the pane came back without the output it had before the handoff"
    );

    // And the variable. Only the shell that ran the first line can answer this;
    // the command line echoes back unexpanded, so the expansion in the output
    // is unambiguous.
    session
        .input(b"echo tty7_after_$tty7_kept\r")
        .expect("the shell still takes input");
    collect_until(&mut session, b"tty7_after_survivor");

    session.kill().expect("kill the pane");
}

#[test]
fn a_handoff_to_something_that_will_not_exec_leaves_the_daemon_serving() {
    let daemon = Daemon::start();
    let panes = daemon.panes();
    let before_pid = daemon.recorded_pid().expect("the daemon records its pid");
    let before_instance = daemon.instance();

    let mut session = panes
        .spawn(None, size(), Some(interactive_shell()), None, None)
        .expect("spawn an interactive pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session
        .input(b"echo tty7_still_here\r")
        .expect("the shell takes input");
    collect_until(&mut session, b"tty7_still_here");

    let err = panes
        .hand_off(Path::new("/nonexistent/tty7-that-is-not-there"))
        .expect_err("a binary that cannot be executed must be reported, not assumed");
    assert!(
        err.to_string().contains("cannot become"),
        "a missing binary is refused before anything is given up; the refusal was {err}"
    );

    // The state is staged before the exec and the exec is the last step, so a
    // failure at that step has to cost nothing at all.
    assert_eq!(daemon.recorded_pid(), Some(before_pid));
    assert_eq!(
        daemon.instance(),
        before_instance,
        "nothing was replaced, so the same image has to still be answering"
    );
    session
        .input(b"echo tty7_unharmed\r")
        .expect("the pane still has its shell");
    collect_until(&mut session, b"tty7_unharmed");
    assert_eq!(
        session.pane_id(),
        pane_id,
        "the pane the caller was holding is the pane it still holds"
    );

    session.kill().expect("kill the pane");
}

/// Panes that go on writing numbered lines, with a good deal of screen to hand
/// over already. Whether the handoff happens or fails at its last step, every
/// line is in the pane's replay after it, once.
#[test]
fn a_handoff_loses_no_line_of_a_pane_that_goes_on_writing() {
    let daemon = Daemon::start();
    let panes = daemon.panes();
    let before_instance = daemon.instance();
    // Told to stop by a file: a Ctrl-C now and then ends a loop's `sleep` alone.
    let stop = |round: u32| daemon.dir.path().join(format!("stop-{round}"));
    let count_on = |session: &mut PaneSession, from: u64, round: u32| {
        let script = format!(
            "i={from}; while :; do i=$((i+1)); echo tty7_line_$i; [ $((i%300)) -ne 0 ] || \
             {{ [ ! -e '{}' ] || break; [ $i -lt 60000 ] || sleep 0.02; }}; done; \
             echo tty7_last_$i; echo tty7_over_$(({round}))\r",
            stop(round).display()
        );
        session
            .input(script.as_bytes())
            .expect("the shell takes input");
    };
    let ids: Vec<u64> = (0..6)
        .map(|_| {
            let mut session = panes
                .spawn(None, size(), Some(interactive_shell()), None, None)
                .expect("spawn an interactive pane");
            session
                .set_recv_timeout(Some(STREAM_WITHIN))
                .expect("bound the stream reads");
            count_on(&mut session, 0, 1);
            // Past the lines that come without a pause.
            collect_until(&mut session, b"tty7_line_60000\r");
            session.pane_id()
        })
        .collect();
    let assert_every_line = |round: u32, when: &str| {
        std::fs::write(stop(round), "").unwrap();
        for &id in &ids {
            let mut session = panes.attach(id, size()).expect("the pane is there");
            session
                .set_recv_timeout(Some(STREAM_WITHIN))
                .expect("bound the stream reads");
            let seen = collect_until(&mut session, format!("tty7_over_{round}\r").as_bytes());
            let mut seen = String::from_utf8_lossy(&seen).into_owned();
            // macOS writes the `\r` of a line again if the terminal had no room
            // left for the `\n` after it.
            if cfg!(target_os = "macos") {
                seen = seen.replace("\r\r\n", "\r\n");
            }
            let numbers = |label: &str| -> Vec<u64> {
                seen.split("\r\n")
                    .filter_map(|line| line.rsplit_once(label)?.1.parse().ok())
                    .collect()
            };
            let lines = numbers("tty7_line_");
            if let Some((line, n)) = lines.iter().zip(1..).find(|(line, n)| *line != n) {
                let before = seen.find(&format!("tty7_line_{}\r", n - 1));
                let there: String = seen[before.unwrap_or(0)..].chars().take(100).collect();
                panic!("{when}, pane {id}: line {line} came where {n} was due: {there:?}");
            }
            // What the shell itself counted: none is missing at the end either.
            let last = *numbers("tty7_last_").last().expect("the shell's count");
            assert_eq!(lines.len() as u64, last, "{when}, pane {id}");
            count_on(&mut session, last, round + 1);
            // The shell has it: what is still queued in the daemon goes with a
            // handoff.
            let next = format!("tty7_line_{}\r", last + 1);
            collect_until(&mut session, next.as_bytes());
        }
    };

    // An executable that the kernel then cannot run: the exec itself fails,
    // with every pane written down and its reader stopped.
    let unrunnable = daemon.dir.path().join("unrunnable");
    std::fs::write(&unrunnable, "#!/nonexistent/interpreter\n").unwrap();
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&unrunnable, executable).unwrap();
    let err = panes.hand_off(&unrunnable).expect_err("nothing to run");
    assert!(err.to_string().contains("could not exec"), "{err}");
    assert_eq!(daemon.instance(), before_instance);
    assert_every_line(1, "after a handoff that failed");

    panes
        .hand_off(&Daemon::binary())
        .expect("the daemon hands over");
    daemon.await_ready();
    assert_ne!(daemon.instance(), before_instance, "a new image answers");
    assert_every_line(2, "after the handoff");
}

/// A pane in a directory whose name is not UTF-8 is listed, crosses a handoff,
/// and takes the name across as it is: a pane opened afterwards by the text
/// the new image gives a client for it starts in the directory itself.
///
/// Linux only: APFS refuses such a name.
#[cfg(target_os = "linux")]
#[test]
fn a_pane_in_a_directory_that_is_not_utf8_crosses_with_its_directory() {
    use std::os::unix::ffi::OsStrExt as _;

    let daemon = Daemon::start();
    let panes = daemon.panes();
    let before_instance = daemon.instance();
    let work = tempfile::TempDir::new().unwrap();
    let odd = work.path().join(std::ffi::OsStr::from_bytes(b"d\xff"));
    std::fs::create_dir(&odd).expect("a directory whose name is not UTF-8");
    std::fs::write(odd.join("only_in_there"), b"").unwrap();
    let as_text = PathBuf::from(odd.to_string_lossy().into_owned());

    let mut session = panes
        .spawn(
            Some(work.path().to_path_buf()),
            size(),
            Some(interactive_shell()),
            None,
            None,
        )
        .expect("spawn an interactive pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session.input(b"cd d*\r").expect("the shell takes input");
    let cwd_of = |id: u64| {
        let listed = panes.list().expect("the daemon lists its panes");
        listed.into_iter().find(|p| p.pane_id == id)?.cwd
    };
    // This shell does not report its directory; the daemon looks for itself,
    // when the pane prints something and not on every read.
    let deadline = Instant::now() + STREAM_WITHIN;
    while cwd_of(pane_id).as_ref() != Some(&as_text) {
        assert!(Instant::now() < deadline, "the daemon never saw the `cd`");
        std::thread::sleep(Duration::from_millis(100));
        session.input(b"\r").expect("the shell takes input");
    }
    drop(session);

    panes
        .hand_off(&Daemon::binary())
        .expect("the daemon hands over");
    daemon.await_ready();
    assert_ne!(daemon.instance(), before_instance, "a new image answers");
    let told = cwd_of(pane_id).expect("the pane crossed, and its directory with it");
    assert_eq!(told, as_text);

    let mut session = panes
        .spawn(Some(told), size(), Some(interactive_shell()), None, None)
        .expect("spawn a pane beside it");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session
        .input(b"echo in:$(ls):\r")
        .expect("the shell takes input");
    collect_until(&mut session, b"in:only_in_there:");
    session.kill().expect("kill the pane");
}

/// Whether a bash that ran a command, and was then closed from outside, left
/// it in its history file. bash writes that file as it exits, so this is
/// whether it was given the time to.
///
/// `cross` hands the daemon over to a new image in between.
fn a_closed_bash_leaves_its_history(cross: bool) -> bool {
    let daemon = Daemon::start();
    let panes = daemon.panes();
    let bash = ShellSpec {
        program: "/bin/bash".into(),
        args: Vec::new(),
        args_are_tty7_defaults: false,
    };
    let mut session = panes
        .spawn(None, size(), Some(bash), None, None)
        .expect("spawn a bash pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    // Wait for a prompt, not for output: bash keeps no history while it runs
    // what comes before one, and a hangup it takes there saves nothing.
    session
        .input(b"echo tty7_typed\rPS1='tty7_prompt_$((40 + 2)) '\r")
        .expect("the shell takes input");
    collect_until(&mut session, b"tty7_prompt_42");
    drop(session);

    if cross {
        let before = daemon.instance();
        panes
            .hand_off(&Daemon::binary())
            .expect("the daemon hands over");
        daemon.await_ready();
        assert_ne!(daemon.instance(), before, "a new image is answering");
    }

    panes.kill(pane_id).expect("close the pane");
    let history = daemon.dir.path().join(".bash_history");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&history).is_ok_and(|h| h.contains("echo tty7_typed")) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Closing a pane hangs its shell up and gives it a moment to act on that
/// before killing it, which is when bash and zsh write their history. A pane
/// that came through a handoff gets that moment too: the new image did not
/// start its shell, and used to kill it with no wait at all, so the shells
/// open the longest lost everything typed in them.
#[test]
fn a_shell_closed_after_a_handoff_still_writes_its_history() {
    // The moment is a fixed one, which a machine too busy to run the shell in
    // it can use up; a shell that is not given any loses every time.
    let kept = |cross| (0..3).any(|_| a_closed_bash_leaves_its_history(cross));
    assert!(
        kept(false),
        "PRECONDITION: a bash closed in the daemon that started it writes its history"
    );
    assert!(
        kept(true),
        "closed after a handoff, the shell was killed before it could write its history"
    );
}

/// A pane that is being closed when the daemon hands over is in neither
/// image's hands: the old one stops at the exec, and the new one is not told
/// of it. The handoff waits for the close, so that a shell that ignores its
/// hangup is still killed.
#[test]
fn a_pane_closed_just_before_a_handoff_does_not_outlive_it() {
    let daemon = Daemon::start();
    let panes = daemon.panes();
    let mut session = panes
        .spawn(None, size(), Some(interactive_shell()), None, None)
        .expect("spawn a pane");
    let pane_id = session.pane_id();
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    // `sleep` rather than the shell: it does not mind losing its terminal.
    session
        .input(b"trap '' HUP; echo tty7_pid_$$.; exec sleep 600\r")
        .expect("the shell takes input");
    let mut seen = Vec::new();
    let pid: libc::pid_t = loop {
        // The command comes back as it was typed first, without a number.
        seen.extend(collect_until(&mut session, b"."));
        let text = String::from_utf8_lossy(&seen);
        if let Some(pid) = text.split("tty7_pid_").find_map(|after| {
            let (pid, _) = after.split_once('.')?;
            pid.parse().ok()
        }) {
            break pid;
        }
    };
    let running = || {
        let stat = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .expect("ps");
        let stat = String::from_utf8_lossy(&stat.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    };
    assert!(running(), "PRECONDITION: the program in the pane runs");

    let before = daemon.instance();
    panes.kill(pane_id).expect("close the pane");
    let deadline = Instant::now() + STREAM_WITHIN;
    while panes
        .list()
        .expect("list the panes")
        .iter()
        .any(|pane| pane.pane_id == pane_id)
    {
        assert!(Instant::now() < deadline, "the pane was never closed");
    }
    panes
        .hand_off(&Daemon::binary())
        .expect("the daemon hands over");
    daemon.await_ready();
    assert_ne!(daemon.instance(), before, "a new image is answering");

    let outlived = running();
    if outlived {
        // SAFETY: a signal to a process this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(!outlived, "the closed pane's program outlived the handoff");
}

/// A file tree that reads a directory on a mount whose server is gone holds a
/// thread of the daemon that no signal ends, and the exec would wait for it
/// with nobody served. The restart is refused instead, says where the thread
/// is, and costs nothing; once the mount is gone, it goes ahead.
///
/// The thread sleeps as one that waits for a key does, not as one that waits
/// for a disk: only once it is to be ended does it turn out that it cannot be.
#[cfg(target_os = "linux")]
#[test]
fn a_file_tree_stuck_on_a_dead_mount_refuses_a_handoff() {
    use tty7_core::client::ControlClient;
    use tty7_core::daemon::control::{ControlHello, ControlRequest};

    let mut mounted = None;
    let started = Daemon::start_with(|cmd, dir| {
        let at = silent_mount::place_in(dir);
        mounted = Some((silent_mount::mounted_for(cmd, &at), at));
    });
    let (mounted, at) = mounted.expect("prepared");
    let daemon = match started {
        Ok(daemon) => daemon,
        Err(e) if silent_mount::not_allowed_here(&e) => {
            eprintln!("skipping: this machine lets nobody mount anything: {e}");
            return;
        }
        Err(e) => panic!("start tty7-server --daemon: {e}"),
    };
    // Goes before the daemon does: killed while a thread waits for the mount,
    // the daemon would not end.
    let mount = mounted();
    let panes = daemon.panes();
    let before = daemon.instance();
    let mut session = panes
        .spawn(None, size(), Some(interactive_shell()), None, None)
        .expect("spawn an interactive pane");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    let hand_off = || {
        // In a thread of its own: on a daemon that hangs there is no answer.
        let (told, answer) = std::sync::mpsc::channel();
        let panes = daemon.panes();
        std::thread::spawn(move || told.send(panes.hand_off(&Daemon::binary())));
        answer
            .recv_timeout(Duration::from_secs(8))
            .expect("the daemon neither hands over nor refuses to")
    };

    let tree = ControlClient::connect_at(
        &daemon.dir.path().join("control.sock"),
        &ControlHello::host_rpc("tree", "test"),
    )
    .expect("control handshake");
    let dir = at.join("project");
    let listing = || ControlRequest::ReadDir {
        dir: dir.to_str().unwrap().into(),
        root: None,
    };
    tree.request(listing())
        .expect("PRECONDITION: the mount answers");
    mount.fall_silent();
    std::thread::scope(|scope| {
        let asked = scope.spawn(|| {
            // Longer than all the waits below together.
            tree.request_with_deadline(listing(), &[], Duration::from_secs(120))
        });
        mount.await_unanswered(1);

        for _ in 0..2 {
            let refused = hand_off().expect_err("a thread is stuck").to_string();
            assert!(refused.contains(dir.to_str().unwrap()), "{refused}");
        }
        assert_eq!(daemon.instance(), before, "the same image goes on");
        session
            .input(b"echo tty7_un$((0))harmed\r")
            .expect("the pane still has its shell");
        collect_until(&mut session, b"tty7_un0harmed");
        assert!(!asked.is_finished(), "PRECONDITION: it was stuck all along");

        drop(mount);
        let answer = asked.join().unwrap();
        assert!(answer.is_err(), "nobody answered: {answer:?}");
    });
    hand_off().expect("nothing is stuck any more");
    daemon.await_ready();
    assert_ne!(daemon.instance(), before, "a new image answers");
    let ids: Vec<u64> = panes.list().unwrap().iter().map(|p| p.pane_id).collect();
    assert_eq!(ids, [session.pane_id()]);
}
