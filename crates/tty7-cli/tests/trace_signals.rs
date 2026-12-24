//! What becomes of a signal that is sent to `tty7 trace`, or to the terminal
//! or the group that it runs in: the child hears of it, once where that can be
//! told, `trace` waits for it, says how the session ended, and ends as it did.
//!
//! The server is played by this file, so that it can also stop answering.
//! Every `trace` here is the leader of a process group of its own.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tty7_core::core::agent_session::{AgentSessionEventKind, AgentSessionId, SessionOutcome};
use tty7_core::core::machine::{Machine, Workspace};
use tty7_core::daemon::control::{
    AgentSessionReport, AgentSessionReportAck, CONTROL_VERSION, ControlClientMsg, ControlHelloOk,
    ControlReply, ControlRequest, ControlServerMsg, ReplyOk, feature,
};
use tty7_core::daemon::protocol::PROTOCOL_VERSION;

/// Far longer than anything here takes. A test that gets this far has hung.
const PATIENCE: Duration = Duration::from_secs(40);
/// Past the time in which a further signal counts as the same request to stop.
const A_WHILE: Duration = Duration::from_millis(1300);

/// How long [`Silent::AtTheFirstEvent`] lasts: past the time for which output is
/// read that may still come once the child has ended.
const HOLD: Duration = Duration::from_secs(2);

/// When the server takes what it is sent and says nothing.
#[derive(Clone, Copy, PartialEq)]
enum Silent {
    Never,
    /// For [`HOLD`], and then it goes on.
    AtTheFirstEvent,
    /// For a tenth of a second.
    AtEveryEvent,
    AfterTheStart,
    FromTheBeginning,
}

#[derive(Default)]
struct Seen {
    greeted: bool,
    reports: Vec<AgentSessionReport>,
}

struct Server {
    dir: tempfile::TempDir,
    workspace: String,
    seen: Arc<(Mutex<Seen>, Condvar)>,
}

impl Server {
    fn new(silent: Silent) -> Server {
        let dir = tempfile::tempdir().expect("a config dir");
        let workspace: Workspace =
            serde_json::from_value(serde_json::json!({ "name": "here" })).expect("a workspace");
        let machine = Machine {
            workspaces: vec![workspace],
            ..Machine::default()
        };
        let server = Server {
            workspace: machine.workspaces[0].id.to_string(),
            seen: Arc::default(),
            dir,
        };
        let listener = UnixListener::bind(server.dir.path().join("control.sock")).expect("bind");
        let seen = server.seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (machine, seen) = (machine.clone(), seen.clone());
                std::thread::spawn(move || serve(stream, silent, &machine, &seen));
            }
        });
        server
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("TTY7_") {
                cmd.env_remove(name);
            }
        }
        cmd.env("HOME", self.dir.path())
            .env("TTY7_CONFIG_DIR", self.dir.path())
            .env("TTY7_DATA_DIR", self.dir.path())
            .current_dir(self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn trace(&self, options: &[&str], script: &str) -> Command {
        let mut cmd = self.cli();
        cmd.args(["trace", "--workspace", &self.workspace])
            .args(options)
            .args(["--", "sh", "-c", script]);
        cmd
    }

    /// Starts it, and waits until the script has said that it is ready.
    fn start(&self, options: &[&str], script: &str) -> Traced {
        Traced::new(self.trace(options, script)).ready()
    }

    /// How the session was reported to have ended, once it was.
    fn outcome(&self) -> SessionOutcome {
        self.reported("the end of the session", |report| match report {
            AgentSessionReport::End { outcome, .. } => Some(*outcome),
            _ => None,
        })
    }

    fn started(&self) {
        self.reported("the start of the session", |report| {
            matches!(report, AgentSessionReport::Start { .. }).then_some(())
        })
    }

    fn reported<T>(&self, what: &str, find: impl Fn(&AgentSessionReport) -> Option<T>) -> T {
        self.saw(what, |seen| seen.reports.iter().find_map(&find))
    }

    fn saw<T>(&self, what: &str, find: impl Fn(&Seen) -> Option<T>) -> T {
        let (seen, changed) = &*self.seen;
        let (seen, _) = changed
            .wait_timeout_while(seen.lock().unwrap(), PATIENCE, |seen| find(seen).is_none())
            .unwrap();
        find(&seen).unwrap_or_else(|| panic!("never told of {what}: {:?}", seen.reports))
    }

    fn has_an_end(&self) -> bool {
        let seen = self.seen.0.lock().unwrap();
        seen.reports
            .iter()
            .any(|report| matches!(report, AgentSessionReport::End { .. }))
    }

    /// The prompts there were, as [`SAYS`] makes them.
    fn prompts(&self) -> Vec<String> {
        let seen = self.seen.0.lock().unwrap();
        let text = |report: &AgentSessionReport| match report {
            AgentSessionReport::Event {
                event: AgentSessionEventKind::Prompt { text },
                ..
            } => Some(text.clone()),
            _ => None,
        };
        seen.reports.iter().filter_map(text).collect()
    }
}

fn serve(
    mut stream: UnixStream,
    silent: Silent,
    machine: &Machine,
    (seen, changed): &(Mutex<Seen>, Condvar),
) {
    let Ok(ControlClientMsg::Hello(_)) = ControlClientMsg::read(&mut stream) else {
        return;
    };
    seen.lock().unwrap().greeted = true;
    changed.notify_all();
    if silent == Silent::FromTheBeginning {
        let _ = ControlClientMsg::read(&mut stream);
        return;
    }
    let hello = ControlServerMsg::HelloOk(ControlHelloOk {
        control_version: CONTROL_VERSION,
        protocol_version: PROTOCOL_VERSION,
        build: "fake".into(),
        separator: '/',
        home: "/".into(),
        features: vec![feature::AGENT_SESSIONS.into()],
        instance: "one".into(),
    });
    if hello.encode(&mut stream).is_err() {
        return;
    }
    let mut held = false;
    while let Ok(message) = ControlClientMsg::read(&mut stream) {
        let ControlClientMsg::Request { req_id, req } = message else {
            continue;
        };
        let reply = match req {
            ControlRequest::MachineGet => ReplyOk::MachineTree(Box::new(machine.clone())),
            ControlRequest::AgentSessionReport { report } => {
                let start = match &report {
                    AgentSessionReport::Start { id, .. } => Some(*id),
                    _ => None,
                };
                seen.lock().unwrap().reports.push(report);
                changed.notify_all();
                match silent {
                    _ if start.is_some() => {}
                    Silent::AfterTheStart => continue,
                    Silent::AtTheFirstEvent if !held => {
                        held = true;
                        std::thread::sleep(HOLD);
                    }
                    Silent::AtEveryEvent => std::thread::sleep(Duration::from_millis(100)),
                    _ => {}
                }
                ReplyOk::AgentSessionReport(AgentSessionReportAck {
                    id: start.flatten().unwrap_or_else(AgentSessionId::new),
                    revision: 1,
                    created: start.is_some(),
                    applied: true,
                })
            }
            other => panic!("trace does not ask for {other:?}"),
        };
        let message = ControlServerMsg::Response {
            req_id,
            reply: ControlReply::Ok(reply),
        };
        if message.encode(&mut stream).is_err() {
            return;
        }
    }
}

/// A `trace` that runs, with everything in its group ended when this goes.
struct Traced {
    child: Child,
    out: BufReader<Box<dyn Read>>,
    reaped: bool,
}

impl Traced {
    fn new(mut cmd: Command) -> Traced {
        cmd.process_group(0);
        Traced::with_its_own_group(cmd)
    }

    fn with_its_own_group(mut cmd: Command) -> Traced {
        let mut child = cmd.spawn().expect("run tty7 trace");
        let out: Box<dyn Read> = match child.stdout.take() {
            Some(out) => Box::new(out),
            None => Box::new(std::io::empty()),
        };
        Traced {
            child,
            out: BufReader::new(out),
            reaped: false,
        }
    }

    fn ready(mut self) -> Traced {
        assert_eq!(self.line(), "ready");
        self
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.out.read_line(&mut line).expect("a line of output");
        line.trim_end().to_string()
    }

    fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    /// Sends a signal to `trace` and to nobody else.
    fn signal(&self, signal: libc::c_int) {
        assert_eq!(unsafe { libc::kill(self.pid(), signal) }, 0);
    }

    fn signal_the_group(&self, signal: libc::c_int) {
        assert_eq!(unsafe { libc::killpg(self.pid(), signal) }, 0);
    }

    /// Whether `trace` has ended. It is not reaped here, so that its pid, and
    /// with it the group, stays its own.
    fn is_over(&self) -> bool {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        let waited = unsafe { libc::waitid(libc::P_PID, self.child.id() as _, &mut info, options) };
        assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
        unsafe { info.si_pid() != 0 }
    }

    /// Waits until `trace` has ended, and says how long that took.
    fn over(&self) -> Duration {
        let from = Instant::now();
        while !self.is_over() {
            assert!(from.elapsed() < PATIENCE, "trace never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        from.elapsed()
    }

    fn status(mut self) -> ExitStatus {
        self.over();
        self.reap()
    }

    /// Ends the group first: once `trace` is reaped, its pid can be another's.
    fn reap(&mut self) -> ExitStatus {
        self.end_what_is_left();
        self.reaped = true;
        self.child.wait().expect("reap trace")
    }

    fn end_what_is_left(&self) {
        unsafe { libc::killpg(self.pid(), libc::SIGKILL) };
    }

    /// All that was said on stderr, by the child too.
    fn complaint(&mut self) -> String {
        let mut said = String::new();
        let mut stderr = self.child.stderr.take().expect("piped stderr");
        stderr.read_to_string(&mut said).expect("read stderr");
        said
    }
}

impl Drop for Traced {
    fn drop(&mut self) {
        if !self.reaped {
            self.reap();
        }
    }
}

/// Says that it is ready, and stays until a signal ends it. Not with one long
/// `sleep`: a shell that gets the signal while it is starting that waits for
/// all of it before it looks at its traps.
fn waits(traps: &str) -> String {
    format!("{traps}; echo ready; while :; do sleep 0.05; done")
}

/// `say TEXT`: one line of Pi's stream, a prompt.
const SAYS: &str = r#"
    say() { echo "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":\"$1\"}}"; }
"#;

/// Whether there is such a process. One that nobody has reaped counts.
fn is_there(pid: libc::pid_t) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn a_signal_to_the_group_ends_the_session_with_what_the_child_makes_of_it() {
    for options in [&[][..], &["--adapter", "pi"]] {
        let server = Server::new(Silent::Never);
        let traced = server.start(options, &waits("trap 'exit 7' INT"));
        traced.signal_the_group(libc::SIGINT);
        assert_eq!(traced.status().code(), Some(7), "{options:?}");
        assert_eq!(server.outcome(), SessionOutcome::Failed, "{options:?}");
    }
}

#[test]
fn a_signal_to_trace_alone_is_passed_on() {
    for (signal, name) in [
        (libc::SIGINT, "INT"),
        (libc::SIGQUIT, "QUIT"),
        (libc::SIGTERM, "TERM"),
        (libc::SIGHUP, "HUP"),
    ] {
        let server = Server::new(Silent::Never);
        let traced = server.start(&[], &waits(&format!("trap 'exit {}' {name}", 40 + signal)));
        traced.signal(signal);
        assert_eq!(traced.status().code(), Some(40 + signal), "{name}");
        assert_eq!(server.outcome(), SessionOutcome::Failed, "{name}");
    }
}

/// A shell script stops at Ctrl-C only if what it ran was ended by it.
#[test]
fn trace_ends_of_the_signal_that_ended_the_child() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let server = Server::new(Silent::Never);
        let traced = server.start(&[], "echo ready; exec sleep 60");
        traced.signal(signal);
        let status = traced.status();
        assert_eq!(status.signal(), Some(signal), "{status:?}");
        assert_eq!(server.outcome(), SessionOutcome::Cancelled);
    }

    // One that `trace` never got is told by the exit code alone.
    let server = Server::new(Silent::Never);
    let status = server.start(&[], "echo ready; kill -TERM $$").status();
    assert_eq!(status.code(), Some(128 + libc::SIGTERM), "{status:?}");
    assert_eq!(server.outcome(), SessionOutcome::Cancelled);
}

/// Longer than `trace` has for the rest, which counts from the child's end.
#[test]
fn a_child_that_takes_its_time_to_stop_is_waited_for() {
    let server = Server::new(Silent::Never);
    let traced = server.start(&[], &waits("trap 'sleep 6; exit 5' TERM"));
    // Two at once are one request: `timeout` signals its child, and then the
    // group its child is in.
    traced.signal(libc::SIGTERM);
    traced.signal_the_group(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(5));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

#[test]
fn a_second_signal_ends_the_wait_for_a_child_that_does_not_stop() {
    for options in [&[][..], &["--adapter", "pi"], &["--json"]] {
        let server = Server::new(Silent::Never);
        let mut traced = server.start(options, "trap '' INT; echo ready; echo $$; sleep 60");
        let child: libc::pid_t = traced.line().parse().expect("the pid of the child");
        traced.signal_the_group(libc::SIGINT);
        std::thread::sleep(A_WHILE);
        assert!(!traced.is_over(), "one signal is not enough: {options:?}");
        assert!(!server.has_an_end(), "{options:?}");

        traced.signal_the_group(libc::SIGINT);
        assert!(traced.over() < Duration::from_secs(5), "{options:?}");
        assert!(is_there(child), "the child is let be");
        traced.end_what_is_left();
        let said = traced.complaint();
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.contains(&format!("(pid {child})")), "{said}");
        let status = traced.status();
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
        assert_eq!(server.outcome(), SessionOutcome::Unknown, "{options:?}");
    }
}

/// The second one is for the child too, and it may be what the child was
/// waiting for.
#[test]
fn a_child_that_stops_at_the_second_signal_still_says_how_it_ended() {
    let server = Server::new(Silent::Never);
    let traced = server.start(
        &[],
        "n=0; trap 'n=$((n+1)); [ $n = 2 ] && { sleep 0.2; exit 9; }' TERM
         echo ready; while :; do sleep 0.05; done",
    );
    traced.signal(libc::SIGTERM);
    std::thread::sleep(A_WHILE);
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(9));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

/// `nohup`, and what a script starts in the background.
#[test]
fn a_signal_that_was_ignored_from_the_start_stays_ignored() {
    let server = Server::new(Silent::Never);
    let mut cmd = server.trace(&[], "echo ready; read -r go; exit 6");
    cmd.stdin(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            for signal in [libc::SIGINT, libc::SIGHUP] {
                libc::signal(signal, libc::SIG_IGN);
            }
            Ok(())
        })
    };
    let mut traced = Traced::new(cmd).ready();
    for _ in 0..2 {
        traced.signal_the_group(libc::SIGINT);
        traced.signal_the_group(libc::SIGHUP);
        std::thread::sleep(A_WHILE);
    }
    assert!(!traced.is_over());
    let mut stdin = traced.child.stdin.take().expect("piped stdin");
    stdin.write_all(b"go\n").expect("let it end");
    assert_eq!(traced.status().code(), Some(6));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

/// What `trace` does with signals is its own business: the child starts with
/// the signals of whoever ran `trace`.
#[test]
#[cfg(target_os = "linux")]
fn the_child_starts_with_the_signals_that_trace_was_started_with() {
    let signals = |cmd: &mut Command| {
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR1);
                libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                Ok(())
            })
        };
        let out = cmd.output().expect("run it");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).expect("text")
    };
    let look = ["grep", "^Sig[BIC]", "/proc/self/status"];
    for options in [&[][..], &["--adapter", "pi"]] {
        let server = Server::new(Silent::Never);
        let mut wrapped = server.cli();
        wrapped
            .args(["trace", "--workspace", &server.workspace])
            .args(options)
            .arg("--")
            .args(look);
        let direct = signals(Command::new(look[0]).args(&look[1..]));
        assert_eq!(direct.lines().count(), 3, "{direct}");
        assert_eq!(signals(&mut wrapped), direct, "{options:?}");
    }
}

/// A server that has stopped answering cannot hold up a `trace` that was told
/// to stop, whichever question it was asked last.
#[test]
fn a_server_that_says_nothing_does_not_keep_trace() {
    for silent in [Silent::AfterTheStart, Silent::FromTheBeginning] {
        // Left alone after the one signal, and told again.
        for again in [false, true] {
            let server = Server::new(silent);
            let traced = server.start(&["--adapter", "pi"], "echo ready; exec sleep 60");
            if silent == Silent::AfterTheStart {
                server.started();
            }
            traced.signal(libc::SIGTERM);
            if again {
                std::thread::sleep(A_WHILE);
                assert!(!traced.is_over(), "it says how the session ended first");
                traced.signal(libc::SIGTERM);
            }
            let within = Duration::from_secs(if again { 2 } else { 8 });
            assert!(traced.over() < within, "told again: {again}");
            let status = traced.status();
            assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        }
    }
}

/// Whoever told it to stop learns what runs on, whatever the server does.
#[test]
fn a_child_that_is_left_running_is_told_of_without_the_server() {
    for silent in [Silent::AfterTheStart, Silent::FromTheBeginning] {
        for json in [false, true] {
            let server = Server::new(silent);
            let options = ["--adapter", "pi", "--json"];
            let mut traced = server.start(
                &options[..if json { 3 } else { 2 }],
                "trap '' TERM; echo ready; echo $$; exec sleep 60",
            );
            let child: libc::pid_t = traced.line().parse().expect("the pid of the child");
            traced.signal(libc::SIGTERM);
            std::thread::sleep(A_WHILE);
            traced.signal(libc::SIGTERM);
            // Told of before anything else, so before the third one.
            std::thread::sleep(A_WHILE + Duration::from_secs(1));
            traced.signal(libc::SIGTERM);
            assert!(traced.over() < Duration::from_secs(2), "json: {json}");
            assert!(is_there(child));
            traced.end_what_is_left();
            let said = traced.complaint();
            assert_eq!(said.lines().count(), 1, "{said}");
            assert!(said.contains(&format!("(pid {child})")), "{said}");
            if json {
                let said: serde_json::Value = serde_json::from_str(&said).expect("JSON");
                assert_eq!(said["reported"], silent == Silent::AfterTheStart, "{said}");
            }
            let status = traced.status();
            assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
        }
    }
}

/// Nobody reads what `trace` says. That keeps neither the end of the session
/// back nor `trace`.
#[test]
fn a_complaint_that_nobody_reads_does_not_keep_trace() {
    let (unread, mut full) = std::io::pipe().expect("a pipe");
    unsafe { libc::fcntl(full.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    for size in [4096, 1] {
        while full.write(&[b' '; 4096][..size]).is_ok() {}
    }
    unsafe { libc::fcntl(full.as_raw_fd(), libc::F_SETFL, 0) };

    let server = Server::new(Silent::Never);
    let mut cmd = server.trace(&[], "trap '' TERM; echo ready; exec sleep 60");
    cmd.stderr(full);
    let traced = Traced::new(cmd).ready();
    traced.signal(libc::SIGTERM);
    std::thread::sleep(A_WHILE);
    traced.signal(libc::SIGTERM);
    assert_eq!(server.outcome(), SessionOutcome::Unknown);
    let status = traced.status();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    drop(unread);
}

/// Time runs out for output that may still come, and not for what is read.
#[test]
fn what_the_child_said_last_is_told_by_a_slow_server_too() {
    let server = Server::new(Silent::AtTheFirstEvent);
    let last = "for i in 1 2 3 4 5; do say $i; sleep 0.05; done; exit 7";
    let traced = server.start(
        &["--adapter", "pi"],
        &format!("{SAYS}{}", waits(&format!("trap '{last}' TERM"))),
    );
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(7));
    assert_eq!(server.prompts(), ["1", "2", "3", "4", "5"]);
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

/// The time that is left is for the end of the session too.
#[test]
fn what_the_child_leaves_behind_can_go_on_writing() {
    let server = Server::new(Silent::Never);
    let writes = "i=0; while :; do i=$((i+1)); say $i; done";
    let mut cmd = server.trace(
        &["--adapter", "pi"],
        &format!("{SAYS} trap 'exit 7' TERM; ({writes}) & {}", waits(":")),
    );
    cmd.stdout(Stdio::null());
    let traced = Traced::new(cmd);
    server.reported("some output", |report| {
        matches!(report, AgentSessionReport::Event { .. }).then_some(())
    });
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(7));
    assert!(server.has_an_end());
}

/// Also when it has said a lot at once, which would take the server longer.
#[test]
fn what_the_child_said_at_once_does_not_take_all_of_the_time() {
    let server = Server::new(Silent::AtEveryEvent);
    let traced = server.start(
        &["--adapter", "pi"],
        &format!(
            "{SAYS} i=0; while [ $i -lt 200 ]; do i=$((i+1)); say $i; done > said; {}",
            waits("trap 'cat said; exit 7' TERM")
        ),
    );
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(7));
    assert!(server.has_an_end());
    let told = server.prompts().len();
    assert!((1..200).contains(&told), "{told}");
}

/// Nor when that is one record, which is taken for one only at the end, since no
/// newline follows it.
#[test]
fn a_last_record_with_a_lot_in_it_does_not_take_all_of_the_time() {
    let server = Server::new(Silent::AtEveryEvent);
    let tool = |n| format!(r#"{{"type":"tool_use","id":"{n}","name":"Read","input":{{}}}}"#);
    let tools: Vec<String> = (0..200).map(tool).collect();
    let record = format!(
        r#"{{"type":"assistant","message":{{"content":[{}]}}}}"#,
        tools.join(",")
    );
    std::fs::write(server.dir.path().join("said"), record).expect("write the record");
    let traced = server.start(
        &["--adapter", "claude"],
        &waits("trap 'cat said; exit 7' TERM"),
    );
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(7));
    assert!(server.has_an_end());
    let seen = server.seen.0.lock().unwrap();
    // The start and the end are there too.
    let told = seen.reports.len() - 2;
    assert!((1..200).contains(&told), "{told}");
}

/// The time that runs out in a request does not change what `trace` says.
#[test]
fn a_server_that_says_nothing_does_not_change_how_trace_ends() {
    // Told twice, so that it does not take all of its time.
    let stop = |traced: &Traced| {
        traced.signal(libc::SIGTERM);
        std::thread::sleep(A_WHILE);
        traced.signal(libc::SIGTERM);
    };

    #[cfg(target_os = "linux")]
    {
        let server = Server::new(Silent::FromTheBeginning);
        let script = waits("trap 'exit 0' TERM");
        let mut cmd = server.trace(&["--adapter", "pi"], &script);
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full");
        cmd.stdout(full.expect("open /dev/full"));
        let mut traced = Traced::new(cmd);
        let mut said = String::new();
        let stderr = traced.child.stderr.take().expect("piped stderr");
        BufReader::new(stderr).read_line(&mut said).expect("stderr");
        assert!(said.contains("writing to stdout"), "{said}");
        stop(&traced);
        assert_eq!(traced.status().code(), Some(1));
    }

    let server = Server::new(Silent::FromTheBeginning);
    let mut traced = server.start(
        &["--adapter", "pi"],
        "echo ready; echo $$; while :; do sleep 0.05; echo more; done",
    );
    let child: libc::pid_t = traced.line().parse().expect("the pid of the child");
    traced.out = BufReader::new(Box::new(std::io::empty()));
    while is_there(child) {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop(&traced);
    let status = traced.status();
    assert_eq!(status.signal(), Some(libc::SIGPIPE), "{status:?}");
}

/// Something the child started can outlive it with its stdout open.
#[test]
fn what_the_child_leaves_behind_does_not_keep_a_trace_that_was_told_to_stop() {
    let server = Server::new(Silent::Never);
    let traced = server.start(
        &["--adapter", "pi"],
        &format!("trap '' INT; sleep 60 & {}", waits("trap 'exit 7' INT")),
    );
    traced.signal_the_group(libc::SIGINT);
    assert!(traced.over() < Duration::from_secs(5));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
    assert_eq!(traced.status().code(), Some(7));
}

/// The same with a signal that comes only once the child has ended.
#[test]
fn what_the_child_leaves_behind_does_not_keep_a_trace_that_is_told_to_stop_later() {
    let server = Server::new(Silent::Never);
    let mut traced = server.start(
        &["--adapter", "pi"],
        "sleep 60 & echo ready; echo $$; exit 7",
    );
    let child: libc::pid_t = traced.line().parse().expect("the pid of the child");
    while is_there(child) {
        std::thread::sleep(Duration::from_millis(5));
    }
    traced.signal(libc::SIGINT);
    assert_eq!(traced.status().code(), Some(7));
    assert!(server.has_an_end());
}

/// Without a signal it is all read, as long as that takes.
#[test]
fn what_the_child_leaves_behind_is_read_to_the_end_otherwise() {
    let server = Server::new(Silent::Never);
    let script = "(sleep 2; echo late) & echo ready; exit 4";
    let mut traced = server.start(&["--adapter", "pi"], script);
    assert_eq!(traced.line(), "late");
    assert_eq!(traced.status().code(), Some(4));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

/// `tty7 trace -- agent | jq`: Ctrl-C ends `jq` first.
#[test]
fn a_reader_that_is_gone_does_not_end_trace_before_the_child() {
    let gone = |script: &str| {
        let server = Server::new(Silent::Never);
        let mut traced = server.start(&["--adapter", "pi"], script);
        traced.out = BufReader::new(Box::new(std::io::empty()));
        let status = traced.status();
        (status, server.outcome())
    };
    let writes = "i=0; while [ $i -lt 200 ]; do echo more || exit 9; sleep 0.02; i=$((i+1)); done";

    let (status, outcome) = gone(&format!("trap '' PIPE; echo ready; {writes}"));
    assert_eq!(status.code(), Some(9), "{status:?}");
    assert_eq!(outcome, SessionOutcome::Failed);

    let (status, outcome) = gone(&format!("echo ready; {writes}"));
    assert_eq!(status.signal(), Some(libc::SIGPIPE), "{status:?}");
    assert_eq!(outcome, SessionOutcome::Cancelled);
}

/// With as much read as `trace` keeps for the server, which does not answer.
#[test]
fn a_child_hears_of_the_reader_that_is_gone_without_the_server() {
    let server = Server::new(Silent::FromTheBeginning);
    let mut cmd = server.trace(
        &["--adapter", "pi"],
        &format!("{SAYS} echo ready; echo $$; while read -r n; do say $n; done"),
    );
    cmd.stdin(Stdio::piped());
    let mut traced = Traced::new(cmd).ready();
    let child: libc::pid_t = traced.line().parse().expect("the pid of the child");
    let mut stdin = traced.child.stdin.take().expect("piped stdin");
    // `TRACE_EVENT_CHANNEL_CAPACITY`. Each is read by itself, since the next
    // one is written only once it is out.
    for n in 0..64 {
        writeln!(stdin, "{n}").expect("ask for a line");
        assert!(traced.line().contains(&format!("\"{n}\"")));
    }
    traced.out = BufReader::new(Box::new(std::io::empty()));
    let from = Instant::now();
    while is_there(child) {
        assert!(from.elapsed() < Duration::from_secs(10), "it still writes");
        let _ = writeln!(stdin, "more");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn output_that_cannot_be_written_does_not_end_the_child() {
    // What was lost shows in the exit code of a child that knows nothing of it.
    for (its_own, code, outcome) in [
        (0, 1, SessionOutcome::Succeeded),
        (3, 3, SessionOutcome::Failed),
    ] {
        let server = Server::new(Silent::Never);
        let mut cmd = server.trace(
            &["--adapter", "pi"],
            &format!(
                "for i in 1 2 3 4 5; do echo more || exit 9; sleep 0.05; done; exit {its_own}"
            ),
        );
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full");
        cmd.stdout(full.expect("open /dev/full"));
        let mut traced = Traced::new(cmd);
        let said = traced.complaint();
        assert_eq!(said.matches("writing to stdout").count(), 1, "{said}");
        assert_eq!(traced.status().code(), Some(code));
        assert_eq!(server.outcome(), outcome);
    }
}

/// With no child there is nothing to wait for.
#[test]
fn a_command_that_could_not_be_started_leaves_signals_as_they_were() {
    let server = Server::new(Silent::FromTheBeginning);
    let mut cmd = server.cli();
    cmd.args(["trace", "--workspace", &server.workspace, "--"])
        .arg(server.dir.path().join("no-such-program"));
    let traced = Traced::new(cmd);
    // It asks the server, which does not answer, only once there is no child.
    server.saw("the attempt", |seen| seen.greeted.then_some(()));
    traced.signal(libc::SIGTERM);
    assert!(traced.over() < Duration::from_secs(1));
    let status = traced.status();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
}

/// A `trace` with a terminal of its own, and the other end of that terminal.
fn on_a_terminal(mut cmd: Command) -> (Traced, std::fs::File) {
    let (mut master, mut slave) = (-1, -1);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    cmd.stdin(slave.try_clone().expect("clone"))
        .stdout(slave.try_clone().expect("clone"))
        .stderr(slave);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    let master = std::fs::File::from(master);
    let mut traced = Traced::with_its_own_group(cmd);
    traced.out = BufReader::new(Box::new(master.try_clone().expect("clone")));
    (traced.ready(), master)
}

/// The terminal sends it to the child as well, which must not get two.
#[test]
fn ctrl_c_reaches_the_child_once() {
    let server = Server::new(Silent::Never);
    // `wait` is over at once when a signal comes. During a `sleep`, two would
    // count as one.
    let script = "n=0; trap 'n=$((n+1))' INT; trap 'exit $((50+n))' TERM
                  sleep 60 & echo ready; while :; do wait $!; done";
    let (traced, mut terminal) = on_a_terminal(server.trace(&[], script));
    // macOS lets the leader of a session end only once its terminal has shown
    // all there is, here the ^C, so somebody has to read it, as a terminal does.
    let mut screen = terminal.try_clone().expect("clone");
    std::thread::spawn(move || std::io::copy(&mut screen, &mut std::io::sink()));
    terminal.write_all(b"\x03").expect("type Ctrl-C");
    std::thread::sleep(Duration::from_millis(500));
    traced.signal(libc::SIGTERM);
    assert_eq!(traced.status().code(), Some(51));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}

/// The kernel tells the leader of the session alone, which is `trace` here.
#[test]
fn a_terminal_that_goes_away_reaches_the_child_too() {
    let server = Server::new(Silent::Never);
    let (mut traced, terminal) =
        on_a_terminal(server.trace(&["--adapter", "pi"], &waits("trap 'echo bye; exit 8' HUP")));
    traced.out = BufReader::new(Box::new(std::io::empty()));
    drop(terminal);
    assert_eq!(traced.status().code(), Some(8));
    assert_eq!(server.outcome(), SessionOutcome::Failed);
}
