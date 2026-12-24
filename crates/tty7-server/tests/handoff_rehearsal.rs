//! A rehearsal of handing a running daemon over from another build: the one a
//! machine runs today to this one, and back.
//!
//! `handoff.rs` hands this build over to itself. What a first live upgrade
//! does is different: the old image is a build of its own, with its own idea
//! of what crosses and how, and only its side of the exec runs its code. So
//! these run a real daemon of that build, put real shells in real ptys, hand
//! over to this build, and ask the shells.
//!
//! They are `#[ignore]`d: they need the other build, named by
//! `TTY7_HANDOFF_FROM` (a copy of the `tty7-server` the machine runs, say).
//! `TTY7_HANDOFF_TO` names the build to hand over to, and the one the way back
//! starts from, by default the one cargo built alongside this test.
//! `scripts/test.sh --handoff-from <file> rehearsal` runs them in its
//! sandbox. Naming the build to hand over to as the other one too rehearses
//! this build's own handoff.
//!
//! What is checked, pane by pane:
//! - the panes keep their ids, the daemon its pid, and a new image answers;
//! - a value only a pane's shell holds is still there, and what the shell
//!   printed before the handoff is in the pane's replay after it;
//! - a pane writing numbered lines throughout replays them from the first,
//!   repeats none, and loses none that this build hands over. One another
//!   build hands over may lose one short run at the handoff (see
//!   [`lost_in_flight`]). Each line carries its number twice, so the head of
//!   a line the handoff cut, spliced to the tail of a later one, does not
//!   read as a line that was never written;
//! - a foreground job keeps its pid and its place in the pane's process tree,
//!   and Ctrl-C still reaches it;
//! - both endpoints, the pane one and the control one, answer again, and a
//!   client attached at the exec sees its connection end;
//! - the new image's threads, and a pane opened afterwards, do not have
//!   SIGTERM blocked. On Linux each thread's mask, and the new pane's shell's,
//!   is read from /proc. Everywhere, a child of the new pane's shell dies of a
//!   SIGTERM it sends itself, and the daemon stops when sent one, so at least
//!   one of its threads takes it; macOS has no way to read another process's
//!   mask, so there these two are what is checked. Whether the old image
//!   blocked it in its threads (as upstream's 26.10.0 does on Linux), and
//!   whether the shells it started still do, is reported on Linux, not
//!   required: a build of this tree blocks it in none.
//!
//! Not covered: native-SSH panes (which an old image closes before the exec),
//! panes opened or closed while the handoff runs, a new image that cannot
//! take over a pane, and the windows of either build reconnecting. Nor, coming
//! from another build, a new image that drops a few lines from the end of a
//! ring it was handed (past the last one the window had been sent), or the
//! first few it reads itself: from outside, that looks like lines in flight.

// Linux and macOS, the two systems tty7's server runs a local daemon on that
// hands over: Windows has no `exec`.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tty7_core::client::{ControlClient, PaneClient, PaneSession};
use tty7_core::daemon::control::ControlHello;
use tty7_core::daemon::protocol::{DaemonMsg, DaemonVersion, FEATURE_HANDOFF, ShellSpec, WinSize};

const FROM_ENV: &str = "TTY7_HANDOFF_FROM";
const TO_ENV: &str = "TTY7_HANDOFF_TO";
const READY_WITHIN: Duration = Duration::from_secs(30);
const STOP_WITHIN: Duration = Duration::from_secs(30);
const STREAM_WITHIN: Duration = Duration::from_secs(30);
#[cfg(target_os = "linux")]
const SIGTERM_BIT: u64 = 1 << (15 - 1);

/// The other build, which the test cannot build itself.
fn older_build() -> PathBuf {
    let path = std::env::var_os(FROM_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            panic!(
                "{FROM_ENV} names no build to hand over from: point it at a tty7-server \
             of another build, such as a copy of the one a machine runs"
            )
        });
    assert!(
        path.is_file(),
        "{FROM_ENV}={} is not a file",
        path.display()
    );
    path
}

/// The build to hand over to: `TTY7_HANDOFF_TO`, or this test's own.
fn this_build() -> PathBuf {
    std::env::var_os(TO_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_tty7-server")))
}

/// Whether what `from` does at a handoff is this build's doing.
fn is_this_build(from: &Path) -> bool {
    std::fs::read(from).unwrap() == std::fs::read(this_build()).unwrap()
}

struct Daemon {
    child: Child,
    dir: tempfile::TempDir,
}

impl Daemon {
    fn start(binary: &Path) -> Daemon {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let mut command = Command::new(binary);
        // Whatever this process was given, and whatever the other build
        // passes on to the image it execs, the daemon and its shells get no
        // `TTY7_` variable but these, which name the scratch directory, and a
        // home inside it: no configuration directory, home or control socket
        // of a daemon that is running for real. Other variables pass through;
        // `scripts/test.sh` runs this with fresh ones.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(|n| n.starts_with("TTY7_")) {
                command.env_remove(name);
            }
        }
        let child = command
            .arg("--daemon")
            .arg("--config-dir")
            .arg(dir.path())
            .env("TTY7_CONFIG_DIR", dir.path())
            .env("TTY7_DATA_DIR", dir.path())
            .env("TTY7_CONTROL_SOCK", dir.path().join("control.sock"))
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("start {} --daemon: {e}", binary.display()));
        let daemon = Daemon { child, dir };
        daemon.await_ready();
        daemon
    }

    fn panes(&self) -> PaneClient {
        PaneClient::at(self.dir.path().join("daemon.sock"))
    }

    fn control(&self) -> std::io::Result<ControlClient> {
        ControlClient::connect_at(
            &self.dir.path().join("control.sock"),
            &ControlHello::host_rpc("rehearsal", "rehearsal"),
        )
    }

    /// The pid the daemon records for itself. An `exec` keeps it.
    fn recorded_pid(&self) -> u32 {
        std::fs::read_to_string(self.dir.path().join("daemon.pid"))
            .expect("the daemon records its pid")
            .trim()
            .parse()
            .expect("a pid")
    }

    fn version(&self) -> DaemonVersion {
        self.panes()
            .version()
            .expect("the daemon answers its version")
    }

    fn await_ready(&self) {
        let deadline = Instant::now() + READY_WITHIN;
        while self.panes().version().is_err() || self.control().is_err() {
            assert!(
                Instant::now() < deadline,
                "the daemon did not open both endpoints within {READY_WITHIN:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for an image other than `instance` to answer on both endpoints.
    fn await_new_image(&self, instance: &str) -> DaemonVersion {
        let deadline = Instant::now() + READY_WITHIN;
        loop {
            if let Ok(version) = self.panes().version()
                && version.instance != instance
                && self.control().is_ok()
            {
                return version;
            }
            assert!(
                Instant::now() < deadline,
                "no new image answered on both endpoints within {READY_WITHIN:?}"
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

/// bash, as on the machines this rehearses: dash clears the signal mask it
/// starts with, and would hide one its daemon handed it.
fn interactive_shell() -> ShellSpec {
    ShellSpec {
        program: "/bin/bash".into(),
        args: vec!["--noprofile".into(), "--norc".into()],
        args_are_tty7_defaults: false,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Reads the pane until `marker` has appeared, and returns all it read.
fn collect_until(session: &mut PaneSession, marker: &[u8]) -> Vec<u8> {
    let mut seen: Vec<u8> = Vec::new();
    loop {
        match session.recv() {
            Ok(DaemonMsg::Output(bytes)) | Ok(DaemonMsg::Snapshot(bytes)) => {
                seen.extend_from_slice(&bytes);
                if contains(&seen, marker) {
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
                "the pane stream ended before {:?} appeared: {e}; saw {:?}",
                String::from_utf8_lossy(marker),
                String::from_utf8_lossy(&tail(&seen))
            ),
        }
    }
}

fn tail(bytes: &[u8]) -> Vec<u8> {
    bytes[bytes.len().saturating_sub(2000)..].to_vec()
}

fn spawn_shell(panes: &PaneClient) -> PaneSession {
    let session = panes
        .spawn(None, size(), Some(interactive_shell()), None, None)
        .expect("spawn an interactive pane");
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session
}

fn attach(panes: &PaneClient, pane_id: u64) -> PaneSession {
    let session = panes
        .attach(pane_id, size())
        .unwrap_or_else(|e| panic!("pane {pane_id} cannot be attached to: {e}"));
    session
        .set_recv_timeout(Some(STREAM_WITHIN))
        .expect("bound the stream reads");
    session
}

/// Every number that follows `prefix` in `bytes`, in order. Only whole ones:
/// a number at the very end may still be being written.
fn numbers_after(bytes: &[u8], prefix: &[u8]) -> Vec<u64> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = bytes[at..].windows(prefix.len()).position(|w| w == prefix) {
        let start = at + offset + prefix.len();
        let digits = bytes[start..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let end = start + digits;
        if digits > 0
            && end < bytes.len()
            && let Ok(n) = std::str::from_utf8(&bytes[start..end]).unwrap().parse()
        {
            found.push(n);
        }
        at = end.max(start);
    }
    found
}

/// What the counting pane writes, `tty7_seq_<n>_<n>` a line.
const SEQ_PREFIX: &[u8] = b"tty7_seq_";

/// The numbered lines in `bytes`, in order: [`SEQ_PREFIX`], the number twice,
/// and a `\r`. Where the handoff cut a line and spliced its head to the tail
/// of a later one (the end of a ring, then the first bytes the new image
/// read), either the two numbers differ, or there is only one, and the line is
/// not counted; or they match, and the number is one of the two lines', both
/// written. Read as one number, the halves could make a line that never was.
/// A line still being written, with no `\r` yet, is not counted either.
fn numbered_lines(bytes: &[u8]) -> Vec<u64> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = bytes[at..]
        .windows(SEQ_PREFIX.len())
        .position(|w| w == SEQ_PREFIX)
    {
        let start = at + offset + SEQ_PREFIX.len();
        at = start;
        let Some(len) = bytes[start..].iter().position(|&b| b == b'\r') else {
            break;
        };
        if let Some((a, b)) = std::str::from_utf8(&bytes[start..start + len])
            .ok()
            .and_then(|line| line.split_once('_'))
            && a == b
            && !a.is_empty()
            && a.bytes().all(|c| c.is_ascii_digit())
            && let Ok(n) = a.parse()
        {
            found.push(n);
        }
    }
    found
}

/// A numbered line, as the counting pane writes it.
fn numbered_line(n: u64) -> String {
    format!("tty7_seq_{n}_{n}\r")
}

/// The shell's pid, as the shell itself says it. Every marker waited for is
/// one only the shell can expand: the terminal echoes the command line back
/// as typed, `$$` and `$((6*7))` and all.
fn shell_pid(session: &mut PaneSession, tag: &str) -> u32 {
    let prefix = format!("tty7_{tag}_pid_");
    session
        .input(format!("echo {prefix}$$ tty7_{tag}_done_$((6*7))\r").as_bytes())
        .expect("the shell takes input");
    let seen = collect_until(session, format!("tty7_{tag}_done_42").as_bytes());
    numbers_after(&seen, prefix.as_bytes())
        .last()
        .copied()
        .expect("the shell printed its pid") as u32
}

/// Whether `pid` has ended: gone, or a zombie not yet reaped. Whether it is
/// there at all is asked of `kill(pid, 0)`; whether it is a zombie, of `ps`,
/// on Linux and macOS alike (a state that starts with `Z`). A `ps` that says
/// nothing of a process that is still there fails the test rather than
/// reading as the process gone.
fn has_ended(pid: u32) -> bool {
    let gone = || {
        let sent = unsafe { libc::kill(pid as libc::pid_t, 0) };
        sent != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    };
    if gone() {
        return true;
    }
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p"])
        .arg(pid.to_string())
        .output()
        .expect("ps runs");
    let state = String::from_utf8_lossy(&out.stdout);
    let state = state.trim();
    if state.is_empty() {
        // Gone since it was looked for, or `ps` failing.
        assert!(
            gone(),
            "ps says nothing of {pid}, which is still there: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        return true;
    }
    state.starts_with('Z')
}

/// At most this many numbered lines may go missing at the handoff of another
/// build: about sixty milliseconds of them, as the pane writes one every three
/// or so. Runs here lost one now and then, with upstream's build as the old
/// one and with this fork's before it stopped a pane's reader for a handoff.
const IN_FLIGHT_LIMIT: u64 = 20;

/// How far past the last line a window attached at the handoff read the
/// lost run may end: the run, and however far that window's reading had
/// fallen behind the old image's, together. On a busy machine (a CI runner)
/// the second is the larger, so this is looser than the run's own limit:
/// about three hundred milliseconds of lines.
const BEHIND_LIMIT: u64 = 100;

/// The numbers missing from `numbers`, which must otherwise count up one at
/// a time: at most one run, of at most [`IN_FLIGHT_LIMIT`], that ends no
/// earlier than `last_before`, the last number a window attached at the
/// handoff read, and at most [`BEHIND_LIMIT`] past it.
///
/// Those are the lines in flight: a build that copies a pane's ring before its
/// exec and goes on reading the pty until the exec leaves what it read in
/// between in neither ring. It was sent to the windows attached then,
/// though the last of it may still have been on its way when the exec closed
/// their connections, so the run can end past `last_before`. It cannot end
/// before it: the window read the lines after such a run from the old image,
/// so the replay has a hole. Panics on anything else.
fn lost_in_flight(numbers: &[u64], last_before: u64) -> Vec<u64> {
    let mut lost = Vec::new();
    let mut runs = 0;
    for w in numbers.windows(2) {
        assert!(
            w[1] > w[0],
            "the numbered lines repeat or go back at {} -> {} (the attached client last \
             read {last_before})",
            w[0],
            w[1]
        );
        if w[1] != w[0] + 1 {
            runs += 1;
            lost.extend(w[0] + 1..w[1]);
        }
    }
    assert!(
        runs <= 1 && lost.len() as u64 <= IN_FLIGHT_LIMIT,
        "numbered lines are missing away from the handoff or too many: {lost:?} in {runs} \
         run(s) (the attached client last read {last_before})"
    );
    assert!(
        lost.last().is_none_or(|&n| n >= last_before),
        "numbered lines are missing between lines a window was shown: {lost:?} (the \
         attached client last read {last_before})"
    );
    assert!(
        lost.last().is_none_or(|&n| n - last_before <= BEHIND_LIMIT),
        "numbered lines are missing well after the last one a window was shown: {lost:?} \
         (the attached client last read {last_before})"
    );
    lost
}

/// A pane that writes numbered lines throughout the handoff, read throughout
/// by a client that is attached when the exec happens.
struct Counting {
    pane: u64,
    reader: std::thread::JoinHandle<(Vec<u8>, std::io::Error)>,
}

impl Counting {
    fn start(panes: &PaneClient) -> Counting {
        let mut counting = spawn_shell(panes);
        let pane = counting.pane_id();
        counting
            .input(
                b"i=0; while [ $i -lt 1000000 ]; do i=$((i+1)); echo tty7_seq_${i}_$i; sleep 0.002; done\r",
            )
            .expect("the shell takes input");
        let mut seen = collect_until(&mut counting, numbered_line(50).as_bytes());
        let reader = std::thread::spawn(move || {
            loop {
                match counting.recv() {
                    Ok(DaemonMsg::Output(bytes) | DaemonMsg::Snapshot(bytes)) => {
                        seen.extend_from_slice(&bytes)
                    }
                    Ok(_) => {}
                    Err(e) => return (seen, e),
                }
            }
        });
        Counting { pane, reader }
    }

    /// From the first line to well past the handoff, each number is one more
    /// than the last. Where another build handed over, except for the lines in
    /// flight at the exec (see [`lost_in_flight`]): those are reported, and
    /// must stay that few. Anything repeated, or lost anywhere else, fails.
    fn assert_all_there(self, panes: &PaneClient, from_this_build: bool) {
        let (read_before, ended) = self.reader.join().expect("the reading client");
        // Cut off by the exec, not given up on after a wait.
        assert!(
            matches!(
                ended.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
            ),
            "the client attached at the exec was not cut off: {ended}"
        );
        let last_before = *numbered_lines(&read_before)
            .last()
            .expect("the attached client read numbered lines");
        let mut counting = attach(panes, self.pane);
        let past = numbered_line(last_before + 500);
        let seen = collect_until(&mut counting, past.as_bytes());
        let numbers = numbered_lines(&seen);
        let lost = lost_in_flight(&numbers, last_before);
        if !lost.is_empty() {
            eprintln!(
                "lost in flight at the handoff: {lost:?} (the attached client last read \
                 {last_before})"
            );
        }
        assert!(
            !from_this_build || lost.is_empty(),
            "this build lost {lost:?} at its handoff (the attached client last read {last_before})"
        );
        // The pane has written far less than a ring holds, so the replay keeps
        // every line from the first.
        assert_eq!(
            numbers.first(),
            Some(&1),
            "the replay does not start at the first line (the attached client last read \
             {last_before})"
        );
        counting.input(b"\x03").expect("interrupt the counter");
    }
}

/// Signals `pid` blocks, from `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn blocked_signals(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_else(|e| panic!("read /proc/{pid}/status: {e}"));
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .expect("a SigBlk line")
        .trim();
    u64::from_str_radix(mask, 16).expect("a hex mask")
}

/// How many of `pid`'s threads block SIGTERM, of how many.
#[cfg(target_os = "linux")]
fn threads_blocking_sigterm(pid: u32) -> (usize, usize) {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).expect("list the daemon's threads");
    let masks: Vec<u64> = tasks
        .filter_map(|t| t.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|tid| {
            let status = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/status")).ok()?;
            let mask = status
                .lines()
                .find_map(|l| l.strip_prefix("SigBlk:"))?
                .trim()
                .to_owned();
            u64::from_str_radix(&mask, 16).ok()
        })
        .collect();
    (
        masks.iter().filter(|m| *m & SIGTERM_BIT != 0).count(),
        masks.len(),
    )
}

fn alive_ids(panes: &PaneClient) -> BTreeSet<u64> {
    panes
        .list()
        .expect("the daemon lists its panes")
        .into_iter()
        .filter(|p| p.alive)
        .map(|p| p.pane_id)
        .collect()
}

fn proc_pids(panes: &PaneClient, pane_id: u64) -> BTreeSet<u32> {
    panes
        .procs(pane_id)
        .expect("the daemon lists the pane's processes")
        .procs
        .into_iter()
        .map(|p| p.pid)
        .collect()
}

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{}x{nanos}", std::process::id())
}

/// Puts a value in a new pane's shell that exists nowhere else.
fn pane_with_a_secret(panes: &PaneClient, secret: &str) -> u64 {
    let mut session = spawn_shell(panes);
    session
        .input(format!("tty7_secret={secret}; echo tty7_before_$tty7_secret\r").as_bytes())
        .expect("the shell takes input");
    collect_until(&mut session, format!("tty7_before_{secret}").as_bytes());
    session.pane_id()
}

/// Only the shell that ran [`pane_with_a_secret`] can expand it again; the
/// command line echoes back unexpanded. What it printed then can only have
/// come back in the pane's replay.
fn assert_secret_kept(panes: &PaneClient, pane_id: u64, secret: &str) {
    let mut session = attach(panes, pane_id);
    session
        .input(b"echo tty7_after_$tty7_secret\r")
        .expect("the shell still takes input");
    let seen = collect_until(&mut session, format!("tty7_after_{secret}").as_bytes());
    assert!(
        contains(&seen, format!("tty7_before_{secret}").as_bytes()),
        "pane {pane_id}'s replay lacks what its shell printed before the handoff: {:?}",
        String::from_utf8_lossy(&seen)
    );
}

/// The first live upgrade: the build a machine runs today hands every pane to
/// this one.
#[test]
#[ignore = "needs TTY7_HANDOFF_FROM: another build of tty7-server to hand over from"]
fn another_build_hands_every_pane_to_this_one() {
    let from = older_build();
    let to = this_build();
    let mut daemon = Daemon::start(&from);
    let panes = daemon.panes();
    let before = daemon.version();
    assert!(
        before.features.iter().any(|f| f == FEATURE_HANDOFF),
        "{} does not offer a handoff (features {:?})",
        from.display(),
        before.features
    );
    let pid = daemon.recorded_pid();

    // A value only one shell holds.
    let secret = nonce();
    let quiet = pane_with_a_secret(&panes, &secret);

    let counting = Counting::start(&panes);
    let counter = counting.pane;
    // And a client attached to it that reads nothing at all.
    let slow = panes
        .observe(counter, size())
        .expect("observe the counting pane");

    // A foreground job, its pid as it says it.
    let mut busy = spawn_shell(&panes);
    let job_pane = busy.pane_id();
    let shell = shell_pid(&mut busy, "busy");
    busy.input(b"sh -c 'echo tty7_job_$$ tty7_job_done_$((6*7)); exec sleep 600'\r")
        .expect("the shell takes input");
    let seen = collect_until(&mut busy, b"tty7_job_done_42");
    let job = *numbers_after(&seen, b"tty7_job_")
        .last()
        .expect("the job printed its pid") as u32;
    drop(busy);
    let tree_before = proc_pids(&panes, job_pane);
    assert!(
        tree_before.contains(&shell) && tree_before.contains(&job),
        "the pane's tree {tree_before:?} lacks its shell {shell} or its job {job}"
    );

    let ids_before = alive_ids(&panes);
    assert_eq!(ids_before, BTreeSet::from([quiet, counter, job_pane]));
    #[cfg(target_os = "linux")]
    {
        let (blocking, threads) = threads_blocking_sigterm(pid);
        eprintln!(
            "before: {blocking} of the daemon's {threads} threads block SIGTERM; \
             the busy pane's shell {}",
            if blocked_signals(shell) & SIGTERM_BIT != 0 {
                "blocks it"
            } else {
                "does not block it"
            }
        );
    }

    panes
        .hand_off(&to)
        .unwrap_or_else(|e| panic!("{} refused to hand over: {e}", from.display()));
    let after = daemon.await_new_image(&before.instance);
    eprintln!("handed over: {:?} -> {:?}", before.build, after.build);
    assert_eq!(
        daemon.recorded_pid(),
        pid,
        "the daemon was stopped and started, not replaced in place"
    );
    // An old image that blocked SIGTERM in its threads hands that mask on:
    // `exec` keeps the mask of the thread that calls it. The new image takes
    // the block off. (Elsewhere, the daemon stopping on SIGTERM at the end
    // says so.)
    #[cfg(target_os = "linux")]
    {
        let (blocking, threads) = threads_blocking_sigterm(pid);
        assert_eq!(
            blocking, 0,
            "after the handoff {blocking} of the daemon's {threads} threads block SIGTERM"
        );
    }

    assert_eq!(alive_ids(&panes), ids_before, "the panes did not all cross");
    assert_secret_kept(&panes, quiet, &secret);

    counting.assert_all_there(&panes, is_this_build(&from));
    drop(slow);

    // The job: the same process, in the same tree, and Ctrl-C still reaches it.
    assert_eq!(
        proc_pids(&panes, job_pane),
        tree_before,
        "the busy pane's processes changed"
    );
    assert!(
        !has_ended(std::process::id()),
        "ps does not see this test running, so it cannot say when the job ends"
    );
    let mut busy = attach(&panes, job_pane);
    busy.input(b"\x03").expect("interrupt the job");
    let deadline = Instant::now() + READY_WITHIN;
    while !has_ended(job) {
        assert!(
            Instant::now() < deadline,
            "Ctrl-C did not end the foreground job {job}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    busy.input(b"echo tty7_back_$((6*7))\r")
        .expect("the shell takes input");
    collect_until(&mut busy, b"tty7_back_42");

    // A pane opened now is this build's, and starts with SIGTERM unblocked.
    // The shells that crossed keep the mask their old image gave them.
    let mut fresh = spawn_shell(&panes);
    assert!(
        fresh.pane_id() > *ids_before.last().unwrap(),
        "pane ids went back after the handoff"
    );
    #[cfg(target_os = "linux")]
    {
        let fresh_shell = shell_pid(&mut fresh, "fresh");
        eprintln!(
            "SIGTERM blocked: in a shell that crossed {}, in a new one {}",
            blocked_signals(shell) & SIGTERM_BIT != 0,
            blocked_signals(fresh_shell) & SIGTERM_BIT != 0
        );
        assert_eq!(
            blocked_signals(fresh_shell) & SIGTERM_BIT,
            0,
            "a shell started after the handoff has SIGTERM blocked"
        );
    }
    // Asked of the shell itself, which works the same on both systems and
    // from outside the daemon: its children start with the mask it was given (an interactive shell
    // ignores SIGTERM itself, a child it starts does not), and one that sends
    // itself SIGTERM dies of it unless SIGTERM is blocked.
    fresh
        .input(
            b"bash --norc --noprofile -c 'kill -TERM $$; echo tty7_survived_$((6*7))'; \
              echo tty7_fresh_done_$((6*7))\r",
        )
        .expect("the shell takes input");
    let seen = collect_until(&mut fresh, b"tty7_fresh_done_42");
    assert!(
        !contains(&seen, b"tty7_survived_42"),
        "a shell started after the handoff starts its children with SIGTERM blocked: {:?}",
        String::from_utf8_lossy(&tail(&seen))
    );

    for id in alive_ids(&panes) {
        let _ = panes.kill(id);
    }

    // And the daemon stops when sent SIGTERM: one of its threads takes it,
    // and its handler, not the default action, is what ends it.
    let sent = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(
        sent,
        0,
        "SIGTERM could not be sent to {pid}: {}",
        std::io::Error::last_os_error()
    );
    let deadline = Instant::now() + STOP_WITHIN;
    let status = loop {
        if let Some(status) = daemon.child.try_wait().expect("wait for the daemon") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon did not stop within {STOP_WITHIN:?} of SIGTERM after the handoff"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(
        (status.code(), status.signal()),
        (Some(0), None),
        "SIGTERM ended the daemon by its default action, not its handler: {status}"
    );
}

/// A handoff the other build cannot carry out leaves it serving every pane.
#[test]
#[ignore = "needs TTY7_HANDOFF_FROM: another build of tty7-server to hand over from"]
fn another_build_that_cannot_exec_keeps_serving() {
    let from = older_build();
    let daemon = Daemon::start(&from);
    let panes = daemon.panes();
    let before = daemon.version();
    let secret = nonce();
    let pane = pane_with_a_secret(&panes, &secret);

    // Refused before anything is given up: not there at all.
    let missing = daemon.dir.path().join("no-such-server");
    assert!(
        panes.hand_off(&missing).is_err(),
        "a missing file was taken"
    );

    // Refused by the exec itself: an executable file whose interpreter is not
    // there, so `execve` fails after the panes were made ready to cross.
    let broken = daemon.dir.path().join("broken-server");
    std::fs::write(&broken, "#!/nonexistent/interpreter\n").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        panes.hand_off(&broken).is_err(),
        "a failed exec was reported as done"
    );

    daemon.await_ready();
    assert_eq!(
        daemon.version().instance,
        before.instance,
        "another image answers"
    );
    assert_eq!(alive_ids(&panes), BTreeSet::from([pane]));
    assert_secret_kept(&panes, pane, &secret);
    let _ = panes.kill(pane);
}

/// Back again: this build hands its panes to the other one, the way back if
/// this build has to be given up.
#[test]
#[ignore = "needs TTY7_HANDOFF_FROM: another build of tty7-server to hand over from"]
fn this_build_hands_every_pane_back_to_another() {
    let other = older_build();
    let daemon = Daemon::start(&this_build());
    let panes = daemon.panes();
    let before = daemon.version();
    let pid = daemon.recorded_pid();
    let secret = nonce();
    let pane = pane_with_a_secret(&panes, &secret);
    let counting = Counting::start(&panes);
    let counter = counting.pane;

    panes
        .hand_off(&other)
        .expect("this build hands over to the other");
    let after = daemon.await_new_image(&before.instance);
    eprintln!("handed back: {:?} -> {:?}", before.build, after.build);
    assert_eq!(daemon.recorded_pid(), pid);
    assert_eq!(alive_ids(&panes), BTreeSet::from([pane, counter]));
    assert_secret_kept(&panes, pane, &secret);
    counting.assert_all_there(&panes, true);
    for id in [pane, counter] {
        let _ = panes.kill(id);
    }
}

#[test]
fn lines_in_flight_are_one_short_run_beside_the_handoff() {
    assert_eq!(lost_in_flight(&[1, 2, 3, 4], 3), Vec::<u64>::new());
    assert_eq!(lost_in_flight(&[1, 2, 3, 5, 6], 4), vec![4]);
    assert_eq!(lost_in_flight(&[7, 8, 12, 13], 11), vec![9, 10, 11]);
    // The last of them never reached the window.
    assert_eq!(lost_in_flight(&[1, 2, 3, 5, 6], 3), vec![4]);
    assert_eq!(lost_in_flight(&[1, 2, 3, 7, 8], 2), vec![4, 5, 6]);
}

#[test]
#[should_panic(expected = "between lines a window was shown")]
fn a_hole_before_the_last_line_shown_is_not_in_flight() {
    lost_in_flight(&[1, 2, 4, 5, 6], 5);
}

#[test]
#[should_panic(expected = "well after the last one a window was shown")]
fn lines_lost_well_after_the_last_line_shown_are_not_in_flight() {
    let numbers: Vec<u64> = (1..=130).chain([135, 136]).collect();
    lost_in_flight(&numbers, 2);
}

/// The ring the old image handed over ends partway through line 999's first
/// number, and the first bytes the new image read start partway through line
/// 1001's: `tty7_seq_99` and `1_1001`. Read as one number, that line is 991,
/// one that goes back; its two numbers differ, so it is not counted.
#[test]
fn a_line_spliced_at_the_seam_is_not_counted() {
    let seen = b"tty7_seq_998_998\r\ntty7_seq_991_1001\r\ntty7_seq_1002_1002\r\n";
    assert_eq!(numbered_lines(seen), vec![998, 1002]);
    // Nor is a line still being written.
    assert_eq!(numbered_lines(b"tty7_seq_5_5\r\ntty7_seq_6_"), vec![5]);
}

/// A window that had fallen behind the old image by more lines than the run
/// is long still sees the run as in flight.
#[test]
fn a_window_well_behind_still_sees_lines_in_flight() {
    let numbers: Vec<u64> = (1..=60).chain(62..=70).collect();
    assert_eq!(lost_in_flight(&numbers, 10), vec![61]);
}

#[test]
#[should_panic(expected = "repeat or go back")]
fn a_repeated_line_is_not_in_flight() {
    lost_in_flight(&[1, 2, 3, 3, 4], 3);
}

#[test]
#[should_panic(expected = "missing away from the handoff")]
fn a_second_run_of_lost_lines_is_not_in_flight() {
    lost_in_flight(&[1, 3, 4, 6], 3);
}

#[test]
#[should_panic(expected = "missing away from the handoff")]
fn lines_lost_far_from_the_handoff_are_not_in_flight() {
    lost_in_flight(&[1, 2, 500, 501], 499);
}
