//! What a verb that stays on the line does when the server at the other end
//! goes away: a server that is restarted, a machine link that drops, an
//! observer the server let go of.
//!
//! The server is played by this file, so it can hang up at the very moment a
//! test is about. It answers on the same two sockets the real one does.
#![cfg(unix)]

use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tty7_core::core::cli_agent::{AgentSessionState, AgentStatus};
use tty7_core::core::machine::{Machine, PaneRecord};
use tty7_core::daemon::control::{
    CONTROL_VERSION, ControlClientMsg, ControlHelloOk, ControlReply, ControlRequest,
    ControlServerMsg, PaneAgentState, ReplyOk, WireError, WireErrorKind,
};
use tty7_core::daemon::protocol::{
    ClientMsg, DaemonMsg, PROTOCOL_VERSION, PaneProcs, ProcEntry, WinSize,
};

const PANE: u64 = 7;
/// Far longer than anything here takes. A test that gets this far has hung.
const PATIENCE: Duration = Duration::from_secs(60);

/// What the pane is doing when a line is typed into it.
#[derive(Clone, Copy, PartialEq)]
enum Typed {
    /// The command starts, prints a line, and the server is gone.
    StartsAndHangsUp,
    /// The same, except that the server says why it lets the observer go.
    StartsAndLetsGo,
    /// The server is gone before it has said it took the line.
    HangsUpFirst,
}

/// One run of the server: what it says about [`PANE`].
#[derive(Clone)]
struct Image {
    instance: &'static str,
    /// The pane's own process: its pid, and the stamp of when it started.
    root: Option<(u32, u64)>,
    /// Something runs in front of that process.
    busy: bool,
    live: bool,
    status: Option<AgentStatus>,
    /// Takes connections and says nothing.
    mute: bool,
    /// Answers every `AgentStates` with an error of its own.
    refuses: bool,
    /// Hangs up on an observer instead of telling it the pane's state, and
    /// says this first.
    observers_get: Option<&'static str>,
    hangs_up_on_observers: bool,
    typed: Typed,
}

impl Default for Image {
    fn default() -> Image {
        Image {
            instance: "one",
            root: Some((4100, 11)),
            busy: false,
            live: true,
            status: Some(AgentStatus::Working),
            mute: false,
            refuses: false,
            observers_get: None,
            hangs_up_on_observers: false,
            typed: Typed::StartsAndHangsUp,
        }
    }
}

#[derive(Default)]
struct Seen {
    /// Control connections taken.
    connections: usize,
    /// `AgentStates` requests, counted before they are answered.
    asked: usize,
    typed: Vec<Vec<u8>>,
}

struct Shared {
    image: Mutex<Image>,
    seen: Mutex<Seen>,
    changed: Condvar,
    /// Every connection there is, to be hung up on together.
    open: Mutex<Option<Vec<UnixStream>>>,
    observers: Mutex<Vec<UnixStream>>,
}

/// The config directory both the servers and the CLI of one test use.
struct Home {
    dir: tempfile::TempDir,
}

struct Server {
    shared: Arc<Shared>,
    sockets: [PathBuf; 2],
}

impl Home {
    fn new() -> Home {
        Home {
            dir: tempfile::tempdir().expect("a config dir"),
        }
    }

    fn serve(&self, image: Image) -> Server {
        let shared = Arc::new(Shared {
            image: Mutex::new(image),
            seen: Mutex::default(),
            changed: Condvar::new(),
            open: Mutex::new(Some(Vec::new())),
            observers: Mutex::default(),
        });
        let sockets = ["daemon.sock", "control.sock"].map(|name| self.dir.path().join(name));
        listen(&sockets[0], &shared, serve_panes);
        listen(&sockets[1], &shared, serve_control);
        Server { shared, sockets }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("TTY7_") {
                cmd.env_remove(name);
            }
        }
        cmd.args(args)
            .env("HOME", self.dir.path())
            .env("TTY7_CONFIG_DIR", self.dir.path())
            .env("TTY7_DATA_DIR", self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn start(&self, args: &[&str]) -> Child {
        self.cli(args).spawn().expect("run tty7")
    }

    fn run(&self, args: &[&str]) -> Output {
        ended(self.start(args))
    }
}

fn listen(socket: &Path, shared: &Arc<Shared>, serve: fn(UnixStream, &Arc<Shared>)) {
    let listener = UnixListener::bind(socket).expect("bind");
    let shared = shared.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            {
                let mut open = shared.open.lock().unwrap();
                // The server is stopped, and this connection was only made to
                // have the listener notice.
                let Some(open) = open.as_mut() else { return };
                open.push(stream.try_clone().expect("clone"));
            }
            let shared = shared.clone();
            std::thread::spawn(move || serve(stream, &shared));
        }
    });
}

impl Server {
    /// Waits until the CLI has asked for the agent states `times` over.
    fn asked(&self, times: usize) {
        self.seen("the CLI never asked", |seen| seen.asked >= times);
    }

    fn seen(&self, or: &str, enough: impl Fn(&Seen) -> bool) {
        let (seen, timeout) = self
            .shared
            .changed
            .wait_timeout_while(self.shared.seen.lock().unwrap(), PATIENCE, |seen| {
                !enough(seen)
            })
            .unwrap();
        drop(seen);
        assert!(!timeout.timed_out(), "{or}");
    }

    fn now(&self, change: impl FnOnce(&mut Image)) {
        change(&mut self.shared.image.lock().unwrap());
    }

    /// Gone, with every connection to it and both its sockets.
    fn stop(self) {
        let open = self.shared.open.lock().unwrap().take();
        for socket in &self.sockets {
            let _ = UnixStream::connect(socket);
            std::fs::remove_file(socket).expect("the socket was there");
        }
        for stream in open.into_iter().flatten() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn hang_up(shared: &Shared) {
    for stream in shared.open.lock().unwrap().iter().flatten() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

fn serve_control(mut stream: UnixStream, shared: &Arc<Shared>) {
    let Ok(ControlClientMsg::Hello(_)) = ControlClientMsg::read(&mut stream) else {
        return;
    };
    shared.seen.lock().unwrap().connections += 1;
    shared.changed.notify_all();
    if shared.image.lock().unwrap().mute {
        let _ = ControlClientMsg::read(&mut stream);
        return;
    }
    let hello = ControlServerMsg::HelloOk(ControlHelloOk {
        control_version: CONTROL_VERSION,
        protocol_version: PROTOCOL_VERSION,
        build: "fake".into(),
        separator: '/',
        home: "/".into(),
        features: Vec::new(),
        instance: shared.image.lock().unwrap().instance.into(),
    });
    if hello.encode(&mut stream).is_err() {
        return;
    }
    while let Ok(ControlClientMsg::Request { req_id, req }) = ControlClientMsg::read(&mut stream) {
        let image = shared.image.lock().unwrap().clone();
        let reply = match req {
            ControlRequest::AgentStates => {
                shared.seen.lock().unwrap().asked += 1;
                shared.changed.notify_all();
                if image.refuses {
                    ControlReply::Err(WireError::new(WireErrorKind::Other, "not today"))
                } else {
                    ControlReply::Ok(ReplyOk::AgentStates(
                        image
                            .status
                            .map(|status| PaneAgentState {
                                pane_id: PANE,
                                agent: None,
                                state: AgentSessionState {
                                    status,
                                    activity: 3,
                                    ..AgentSessionState::default()
                                },
                            })
                            .into_iter()
                            .collect(),
                    ))
                }
            }
            ControlRequest::MachineGet => {
                let pane: PaneRecord =
                    serde_json::from_value(serde_json::json!({ "id": PANE, "live": image.live }))
                        .expect("a pane record");
                ControlReply::Ok(ReplyOk::MachineTree(Box::new(Machine {
                    panes: vec![pane],
                    ..Machine::default()
                })))
            }
            ControlRequest::PaneProcs { .. } => {
                let mut procs = Vec::new();
                if let Some((pid, started)) = image.root {
                    procs.push(ProcEntry {
                        pid,
                        name: "sh".into(),
                        started: Some(started),
                        ..ProcEntry::default()
                    });
                    if image.busy {
                        procs.push(ProcEntry {
                            pid: pid + 1,
                            name: "make".into(),
                            depth: 1,
                            ..ProcEntry::default()
                        });
                    }
                }
                ControlReply::Ok(ReplyOk::PaneProcs(PaneProcs {
                    procs,
                    ..PaneProcs::default()
                }))
            }
            other => ControlReply::Err(WireError::new(WireErrorKind::Other, format!("{other:?}"))),
        };
        if (ControlServerMsg::Response { req_id, reply })
            .encode(&mut stream)
            .is_err()
        {
            return;
        }
    }
}

fn serve_panes(mut stream: UnixStream, shared: &Arc<Shared>) {
    while let Ok(msg) = ClientMsg::read(&mut stream) {
        let image = shared.image.lock().unwrap().clone();
        match msg {
            ClientMsg::Observe { .. } => {
                let _ = DaemonMsg::Size(WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 16,
                })
                .encode(&mut stream);
                if let Some(why) = image.observers_get {
                    let _ = DaemonMsg::Error(why.into()).encode(&mut stream);
                }
                if image.hangs_up_on_observers {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return;
                }
                let observer = stream.try_clone().expect("clone");
                shared.observers.lock().unwrap().push(observer);
                let _ = DaemonMsg::Prompt {
                    active: true,
                    at_prompt: true,
                    last_exit: Some(0),
                }
                .encode(&mut stream);
            }
            ClientMsg::SendInput { pane_id, bytes } => {
                shared.seen.lock().unwrap().typed.push(bytes);
                shared.changed.notify_all();
                if image.typed == Typed::HangsUpFirst {
                    hang_up(shared);
                    return;
                }
                for observer in shared.observers.lock().unwrap().iter_mut() {
                    let _ = DaemonMsg::Prompt {
                        active: true,
                        at_prompt: false,
                        last_exit: Some(0),
                    }
                    .encode(observer);
                    let _ = DaemonMsg::Output(b"\x1b]133;C\x07halfway there\r\n".to_vec())
                        .encode(observer);
                    if image.typed == Typed::StartsAndLetsGo {
                        let _ =
                            DaemonMsg::Error("the observer fell behind".into()).encode(observer);
                    }
                }
                let _ = DaemonMsg::InputAck { pane_id }.encode(&mut stream);
                hang_up(shared);
                return;
            }
            // A command that is over as soon as it is started. Nothing this
            // client still has to say gets through.
            ClientMsg::Spawn { .. } => {
                let _ = DaemonMsg::Spawned { pane_id: PANE }.encode(&mut stream);
                let _ = stream.shutdown(std::net::Shutdown::Read);
                let _ = DaemonMsg::Exited { code: Some(3) }.encode(&mut stream);
                return;
            }
            _ => return,
        }
    }
}

fn ended(mut child: Child) -> Output {
    let until = Instant::now() + PATIENCE;
    while child.try_wait().expect("ask after tty7").is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            panic!("tty7 did not end: {:?}", child.wait_with_output());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().expect("tty7's output")
}

/// The report on stdout, of a tty7 that ended with `code` and by no signal.
#[track_caller]
fn report(out: &Output, code: i32) -> serde_json::Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("no JSON ({e}): {out:?}"))
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn an_exec_that_loses_its_stream_does_not_say_the_pane_exited() {
    for (typed, why) in [
        (Typed::StartsAndHangsUp, "closed the pane connection"),
        (Typed::StartsAndLetsGo, "the observer fell behind"),
    ] {
        let home = Home::new();
        let _server = home.serve(Image {
            typed,
            ..Image::default()
        });
        let out = home.run(&["exec", "%7", "--json", "--", "make"]);
        let json = report(&out, 1);
        assert_eq!(json["pane_exited"], false, "{json}");
        assert_eq!(json["timed_out"], false, "{json}");
        assert_eq!(json["exit_code_known"], false, "{json}");
        assert_eq!(json["pane"], PANE, "{json}");
        assert_eq!(json["output"], "halfway there", "{json}");
        let error = json["error"].as_str().expect("why the stream ended");
        assert!(error.contains("pane %7 may still be running"), "{error}");
        assert!(error.contains(why), "{error}");
        let said = said(&out);
        assert!(said.contains(error), "{said}");
        assert!(!said.contains("exited"), "{said}");
    }
}

#[test]
fn an_exec_whose_line_went_unanswered_says_it_may_be_running() {
    let home = Home::new();
    let server = home.serve(Image {
        typed: Typed::HangsUpFirst,
        ..Image::default()
    });
    let out = home.run(&["exec", "%7", "--json", "--", "make"]);
    assert_eq!(server.shared.seen.lock().unwrap().typed, [b"make\r"]);
    let json = report(&out, 1);
    assert_eq!(json["pane_exited"], false, "{json}");
    let error = json["error"].as_str().expect("why the stream ended");
    assert!(error.contains("pane %7 may still be running"), "{error}");
}

#[test]
fn an_exec_cut_off_before_it_typed_says_so() {
    for (observers_get, why) in [
        (None, "closed the pane connection"),
        (Some("the observer fell behind"), "the observer fell behind"),
    ] {
        let home = Home::new();
        let server = home.serve(Image {
            observers_get,
            hangs_up_on_observers: true,
            ..Image::default()
        });
        let out = home.run(&["exec", "%7", "--json", "--", "make"]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(server.shared.seen.lock().unwrap().typed.is_empty());
        let said = said(&out);
        assert!(said.contains("nothing was typed"), "{said}");
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("exited"), "{said}");
    }
}

/// The goodbye after a command's end is a courtesy. The server not being there
/// for it is no reason to lose the exit code.
#[test]
fn a_run_passes_on_the_code_when_nobody_hears_its_goodbye() {
    let home = Home::new();
    let _server = home.serve(Image::default());
    let out = home.run(&["run", "--json", "--", "true"]);
    report(&out, 3);
}

/// Both ends of `tty7 … 2>&1 | head -1`: what cannot be said is not said, and
/// what is done about it is no crash.
#[test]
fn a_reader_that_hung_up_is_no_failure_of_ours() {
    let home = Home::new();
    let _server = home.serve(Image::default());

    // Hung up before there is anything to read.
    let nobody = || {
        let (reader, writer) = std::io::pipe().expect("a pipe");
        drop(reader);
        writer
    };

    // Asked for JSON, so that there is something to print.
    let mut cmd = home.cli(&["agents", "--json"]);
    let out = ended(cmd.stdout(nobody()).spawn().expect("run tty7"));
    assert_eq!(out.status.signal(), Some(libc::SIGPIPE), "{out:?}");
    assert_eq!(said(&out), "");

    let nowhere = Home::new();
    let mut cmd = nowhere.cli(&["agents"]);
    let out = ended(cmd.stderr(nobody()).spawn().expect("run tty7"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

/// How often a wait has asked for the states by the time it can tell its pane
/// from another: which process is the pane's, it asks before the second time.
const KNOWS_THE_PANE: usize = 2;

const WAIT: &[&str] = &[
    "wait",
    "%7",
    "--until",
    "done",
    "--json",
    "--interval",
    "50",
];

/// A server that is restarted keeps its panes when it can. The wait finds the
/// new one, sees the same process in the pane, and goes on.
#[test]
fn a_wait_goes_on_with_the_server_that_comes_back() {
    let home = Home::new();
    let first = home.serve(Image::default());
    let wait = home.start(WAIT);
    first.asked(KNOWS_THE_PANE);
    first.stop();
    // Longer than a wait that does not ask again would last.
    std::thread::sleep(Duration::from_millis(700));
    let second = home.serve(Image {
        instance: "two",
        ..Image::default()
    });
    second.asked(1);
    // From here on this one is known too, and losing only the connection to it
    // takes no second look at the pane's process.
    second.now(|image| image.root = None);
    hang_up(&second.shared);
    second.seen("the CLI never came back", |seen| seen.connections == 2);
    second.now(|image| image.status = Some(AgentStatus::Done));
    let out = ended(wait);
    let json = report(&out, 0);
    assert_eq!(json["status"], "done", "{json}");
    assert_eq!(json["matched"], true, "{json}");
    assert_eq!(json["stale"], false, "{json}");
}

/// The same server, on the far end of a link that dropped and came back. There
/// is no process to compare, and none is needed.
#[test]
fn a_wait_goes_on_when_only_the_connection_was_lost() {
    let home = Home::new();
    let first = home.serve(Image {
        root: None,
        ..Image::default()
    });
    let wait = home.start(WAIT);
    first.asked(KNOWS_THE_PANE);
    hang_up(&first.shared);
    first.seen("the CLI never came back", |seen| seen.connections == 2);
    first.now(|image| image.status = Some(AgentStatus::Done));
    let json = report(&ended(wait), 0);
    assert_eq!(json["status"], "done", "{json}");
}

/// Which process is the pane's is worth asking for again: a server that is
/// there again can know it, and the next one is told apart by it.
#[test]
fn a_wait_asks_again_for_the_process_it_was_not_told() {
    let home = Home::new();
    let first = home.serve(Image {
        root: None,
        ..Image::default()
    });
    let wait = home.start(WAIT);
    first.asked(KNOWS_THE_PANE);
    first.now(|image| image.root = Image::default().root);
    hang_up(&first.shared);
    first.seen("the CLI never came back", |seen| seen.connections == 2);
    let asked = first.shared.seen.lock().unwrap().asked;
    first.asked(asked + KNOWS_THE_PANE);
    first.stop();
    let _second = home.serve(Image {
        instance: "two",
        status: Some(AgentStatus::Done),
        ..Image::default()
    });
    let json = report(&ended(wait), 0);
    assert_eq!(json["status"], "done", "{json}");
}

/// A server that could not keep its panes gives their ids out anew. The `done`
/// is another pane's, and ours is over.
#[test]
fn a_wait_does_not_take_another_panes_state_for_its_own() {
    let home = Home::new();
    let first = home.serve(Image::default());
    let wait = home.start(WAIT);
    first.asked(KNOWS_THE_PANE);
    first.stop();
    let _second = home.serve(Image {
        instance: "two",
        root: Some((4200, 99)),
        status: Some(AgentStatus::Done),
        ..Image::default()
    });
    let json = report(&ended(wait), 1);
    assert_eq!(json["status"], "exit", "{json}");
    assert_eq!(json["matched"], false, "{json}");
}

/// The same, seen at once: the pane is not even there.
#[test]
fn a_wait_ends_when_the_server_comes_back_without_the_pane() {
    let home = Home::new();
    let first = home.serve(Image::default());
    let wait = home.start(&[
        "wait",
        "%7",
        "--until",
        "exit",
        "--json",
        "--interval",
        "50",
    ]);
    first.asked(KNOWS_THE_PANE);
    first.stop();
    let _second = home.serve(Image {
        instance: "two",
        root: None,
        live: false,
        ..Image::default()
    });
    let json = report(&ended(wait), 0);
    assert_eq!(json["status"], "exit", "{json}");
    assert_eq!(json["matched"], true, "{json}");
}

const WAIT_FREE: &[&str] = &[
    "wait",
    "%7",
    "--until",
    "free",
    "--json",
    "--interval",
    "50",
];

/// What the wait has seen before the restart still counts after it: something
/// did run here.
#[test]
fn a_wait_for_free_goes_on_with_the_server_that_comes_back() {
    let home = Home::new();
    let busy = Image {
        busy: true,
        ..Image::default()
    };
    let first = home.serve(busy.clone());
    let mut args = WAIT_FREE.to_vec();
    args.push("--changed");
    let wait = home.start(&args);
    first.asked(KNOWS_THE_PANE);
    first.stop();
    let _second = home.serve(Image {
        instance: "two",
        busy: false,
        ..busy
    });
    let json = report(&ended(wait), 0);
    assert_eq!(json["status"], "free", "{json}");
    assert_eq!(json["stale"], false, "{json}");
}

/// Neither "it is ours" nor "ours is gone" is known, so neither is said.
#[test]
fn a_wait_that_cannot_tell_the_panes_apart_says_so() {
    let no_telling = |out: Output| {
        let json = report(&out, 1);
        assert_eq!(json["status"], "unknown", "{json}");
        assert_eq!(json["matched"], false, "{json}");
        let error = json["error"].as_str().expect("the reason");
        assert!(error.contains("%7"), "{error}");
        assert!(said(&out).contains(error), "{out:?}");
    };

    // Which process is the pane's, one of the two servers does not say.
    let known = Image::default().root;
    for (before, after) in [(known, None), (None, known)] {
        let home = Home::new();
        let first = home.serve(Image {
            root: before,
            ..Image::default()
        });
        let wait = home.start(WAIT);
        first.asked(KNOWS_THE_PANE);
        first.stop();
        let _second = home.serve(Image {
            instance: "two",
            root: after,
            status: Some(AgentStatus::Done),
            ..Image::default()
        });
        no_telling(ended(wait));
    }
}

/// Whether nobody is there or somebody who does not answer.
#[test]
fn a_waits_own_timeout_holds_while_the_server_is_away() {
    for mute in [false, true] {
        let home = Home::new();
        let first = home.serve(Image::default());
        let mut args = WAIT.to_vec();
        args.extend(["--timeout", "2"]);
        let began = Instant::now();
        let wait = home.start(&args);
        first.asked(KNOWS_THE_PANE);
        first.stop();
        let _second = mute.then(|| {
            home.serve(Image {
                mute,
                ..Image::default()
            })
        });
        let out = ended(wait);
        let took = began.elapsed();
        let json = report(&out, 124);
        assert_eq!(json["status"], "unknown", "{json}");
        assert_eq!(json["timed_out"], true, "{json}");
        assert_eq!(json["matched"], false, "{json}");
        assert!(json["error"].is_string(), "{json}");
        assert!(took >= Duration::from_secs(2), "{took:?}");
        // Not the time a wait gives a server to come back.
        assert!(took < Duration::from_secs(20), "{took:?}");
    }
}

/// An answer is an answer, also when it is an error: asking again would only
/// get the same one, later.
#[test]
fn a_wait_does_not_ask_again_what_the_server_refused() {
    let home = Home::new();
    let server = home.serve(Image {
        refuses: true,
        ..Image::default()
    });
    let out = home.run(WAIT);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(said(&out).contains("not today"), "{out:?}");
    let seen = server.shared.seen.lock().unwrap();
    assert_eq!((seen.connections, seen.asked), (1, 1));
}
