//! `tty7 bot` as a bot calls it: the real command, with no server anywhere.

use std::io::Write as _;
use std::io::{BufRead as _, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Home {
        Home(tempfile::tempdir().expect("a directory"))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tty7"));
        command.args(args).env_clear();
        // Windows does not start a program without it.
        for name in ["SystemRoot", "LLVM_PROFILE_FILE"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        for name in ["HOME", "USERPROFILE", "APPDATA", "TTY7_CONFIG_DIR"] {
            command.env(name, self.0.path());
        }
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("it runs")
    }

    fn run_with(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("it runs");
        let mut pipe = child.stdin.take().expect("a pipe");
        pipe.write_all(stdin.as_bytes()).expect("it reads");
        drop(pipe);
        child.wait_with_output().expect("it ends")
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.run(&all);
        assert!(out.status.success(), "{args:?}: {}", said(&out));
        serde_json::from_slice(&out.stdout).expect("JSON")
    }
}

fn said(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_bot_says_what_it_has_to_without_a_server() {
    let home = Home::new();
    let quiet = home.run(&["bot", "report", "invoice", "--text", "- one is in"]);
    assert!(quiet.status.success(), "{}", said(&quiet));
    assert!(quiet.stdout.is_empty(), "nothing for its log");

    let ask = [
        "bot",
        "report",
        "invoice",
        "--kind",
        "ask",
        "--key",
        "ask:7",
        "--text",
        "Three are missing",
        "--option",
        "Stopped",
        "--option",
        "On its way",
        "--because",
        "the daily check",
    ];
    let first = home.json(&ask);
    assert_eq!(first["bot"], "invoice");
    assert_eq!(first["key"], "ask:7");
    assert_eq!(first["filed"], "new");
    let again = home.json(&ask);
    assert_eq!(again["filed"], "unchanged");
    assert_eq!(again["id"], first["id"]);

    home.json(&[
        "bot",
        "state",
        "invoice",
        "--name",
        "发票",
        "--next",
        "Apple on the 30th",
        "--stale-after",
        "90m",
    ]);
    let listed = home.json(&["bot", "ls"]);
    let bot = &listed["bots"][0];
    assert_eq!(bot["name"], "发票");
    assert_eq!(bot["open"], 1);
    assert_eq!(bot["overdue"], false);
    assert_eq!(bot["stale_after_secs"], 5400);

    let done = home.json(&[
        "bot",
        "done",
        "invoice",
        "--key",
        "ask:7",
        "--outcome",
        "ok",
    ]);
    assert_eq!(done["filed"], "changed");
    let shown = home.json(&["bot", "show", "invoice"]);
    let messages = shown["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["text"], "- one is in");
    assert_eq!(messages[1]["options"][1], "On its way");
    assert_eq!(messages[1]["outcome"], "ok");

    let human = home.run(&["bot", "show", "invoice"]);
    let human = String::from_utf8(human.stdout).expect("text");
    assert!(human.starts_with("发票 (invoice), heard "), "{human}");
    assert!(human.contains("\n  done: ok\n"), "{human}");

    assert_eq!(home.json(&["bot", "rm", "invoice"])["removed"], true);
    assert_eq!(home.json(&["bot", "ls"])["bots"], serde_json::json!([]));
}

#[test]
fn stdin_takes_the_same_as_the_options() {
    let home = Home::new();
    for (args, stdin) in [
        (
            ["bot", "report", "b", "--stdin-json"],
            r#"{"kind":"ask","key":"k","text":"Why?","options":["a","b"],"because":"c",
                "facts":[{"label":"Total","value":"5"}],"advice":"Fine.","ref":"v1"}"#,
        ),
        (
            ["bot", "state", "b", "--stdin-json"],
            r#"{"name":"B","next":"n","url":"http://localhost/","stale_after":"2h",
                "paused":false,"rules":[{"key":"r","text":"Leave X","quote":"leave it"}]}"#,
        ),
        (
            ["bot", "done", "b", "--stdin-json"],
            r#"{"key":"k","outcome":"o"}"#,
        ),
    ] {
        let out = home.run_with(&args, stdin);
        assert!(out.status.success(), "{args:?}: {}", said(&out));
    }
    let shown = home.json(&["bot", "show", "b"]);
    assert_eq!(shown["name"], "B");
    assert_eq!(shown["url"], "http://localhost/");
    assert_eq!(shown["stale_after_secs"], 7200);
    assert_eq!(shown["paused"], false);
    assert_eq!(shown["rules"][0]["quote"], "leave it");
    let message = &shown["messages"][0];
    assert_eq!(message["facts"][0]["value"], "5");
    assert_eq!(message["advice"], "Fine.");
    assert_eq!(message["ref"], "v1");
    assert_eq!(shown["messages"][0]["because"], "c");
    assert_eq!(shown["messages"][0]["outcome"], "o");
}

/// The three exit codes that the documentation promises.
#[test]
fn the_exit_code_tells_whether_to_try_again() {
    let home = Home::new();
    let exit = |out: Output| (out.status.code(), said(&out));
    for args in [
        &["bot", "report", "Invoice", "--text", "x"][..],
        &["bot", "report", "invoice"],
        &["bot", "report", "invoice", "--text", " "],
        &["bot", "report", "invoice", "--text", "x", "--option", "y"],
        // Nothing could ever end it.
        &["bot", "report", "invoice", "--text", "x", "--kind", "ask"],
        &["bot", "report", "invoice", "--text", "x", "--stdin-json"],
        &["bot", "state", "invoice", "--url", "file:///etc"],
        &["bot", "state", "invoice", "--stale-after", "5"],
        &["bot", "done", "invoice", "--key", "k"],
        &["bot", "done", "invoice", "--key", ""],
        &["bot", "report", "invoice", "--text", "x", "--fact", "y"],
        &["bot", "ack", "invoice", "1-a"],
        &["bot", "ack", "invoice"],
        &["bot", "show", "invoice"],
        &["bot", "rm", "invoice"],
    ] {
        let (code, why) = exit(home.run(args));
        assert_eq!(code, Some(2), "{args:?}: {why}");
        assert!(!why.is_empty(), "{args:?}");
    }
    for stdin in [
        r#"{"text":"x","option":["y"]}"#,
        r#"{"text":"x","facts":[{"label":"a","value":"b","unit":"c"}]}"#,
        r#"["x"]"#,
        r#"{"text":"x"} {"text":"y"}"#,
        "",
    ] {
        let out = home.run_with(&["bot", "report", "invoice", "--stdin-json"], stdin);
        assert_eq!(exit(out).0, Some(2), "{stdin}");
    }
    let bots = home.0.path().join("bots");
    assert!(!bots.exists(), "nothing was made of them");

    let ok = home.run(&["bot", "report", "invoice", "--text", "x"]);
    assert_eq!(exit(ok).0, Some(0));
    damage(&bots.join("invoice/messages.json"));
    let (code, why) = exit(home.run(&["bot", "report", "invoice", "--text", "y"]));
    assert_eq!(code, Some(1), "{why}");
    assert!(why.contains("messages.json"), "{why}");
    let listed = home.json(&["bot", "ls"]);
    assert!(listed["bots"][0]["error"].is_string(), "{listed}");
}

/// What the app leaves for the bot, wherever it runs.
fn put(home: &Home, id: &str, what: &str) {
    let path = home.0.path().join("bots/b/inbox").join(id);
    std::fs::write(path, format!(r#"{{"version":2,"at_ms":5,{what}}}"#)).expect("written");
}

#[test]
fn what_the_user_says_comes_until_it_is_acknowledged() {
    let home = Home::new();
    assert_eq!(
        home.json(&["bot", "inbox", "b"])["items"],
        serde_json::json!([])
    );
    let listed = home.json(&["bot", "ls"]);
    assert_eq!(listed["bots"][0]["listens"], true);

    let answer = r#""kind":"answer","key":"k","seq":7,"ref":"v1","option":"Yes""#;
    put(&home, "5-a.json", answer);
    put(
        &home,
        "6-b.json",
        r#""kind":"forget","rule":"r","text":"Leave X""#,
    );
    let both = serde_json::json!([
        {"id": "5-a", "at_ms": 5, "kind": "answer", "key": "k", "ref": "v1", "option": "Yes"},
        {"id": "6-b", "at_ms": 5, "kind": "forget", "rule": "r"},
    ]);
    assert_eq!(home.json(&["bot", "inbox", "b"])["items"], both);
    let human = home.run(&["bot", "inbox", "b"]);
    let human = String::from_utf8(human.stdout).expect("text");
    assert!(human.contains("id 5-a, key k\n  Yes\n"), "{human}");

    let acked = |ids: &[&str]| {
        let args = [&["bot", "ack", "b"], ids].concat();
        home.json(&args)["acknowledged"].clone()
    };
    assert_eq!(acked(&["5-a"]), 1);
    assert_eq!(acked(&["5-a", "6-b"]), 1);
    assert_eq!(acked(&["6-b"]), 0);
    let shown = home.json(&["bot", "show", "b"]);
    assert_eq!(shown["waiting"], serde_json::json!([]));
    assert_eq!(shown["taken"], both);
}

#[test]
fn following_gives_each_once_and_ends_with_its_reader() {
    let home = Home::new();
    home.json(&["bot", "inbox", "b"]);
    put(&home, "1-a.json", r#""kind":"say","text":"one\ntwo""#);
    let mut child = home
        .command(&["bot", "inbox", "b", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("it runs");
    let mut lines = BufReader::new(child.stdout.take().expect("a pipe")).lines();
    let mut next = || -> Value {
        let line = lines.next().expect("a line").expect("read");
        serde_json::from_str(&line).expect("JSON")
    };
    assert_eq!(next()["text"], "one\ntwo");
    put(&home, "2-a.json", r#""kind":"pause""#);
    let second = next();
    assert_eq!(second["id"], "2-a", "and not the first one again");
    assert_eq!(second["kind"], "pause");

    // It is a new bot then, and listens as well.
    home.json(&["bot", "rm", "b"]);
    home.json(&["bot", "state", "b"]);
    let until = Instant::now() + Duration::from_secs(20);
    while home.json(&["bot", "show", "b"])["listens"] != true {
        assert!(Instant::now() < until, "it does not listen");
        std::thread::sleep(Duration::from_millis(50));
    }

    drop(lines);
    // On Windows it finds out by writing.
    #[cfg(not(unix))]
    put(&home, "3-a.json", r#""kind":"resume""#);
    ends(child);
}

/// It is a socket that a program in Node gives its children for a stdout.
#[cfg(unix)]
#[test]
fn following_ends_with_a_reader_at_a_socket() {
    let home = Home::new();
    home.json(&["bot", "inbox", "b"]);
    put(&home, "1-a.json", r#""kind":"pause""#);
    let (ours, its) = std::os::unix::net::UnixStream::pair().expect("a pair");
    let child = home
        .command(&["bot", "inbox", "b", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::os::fd::OwnedFd::from(its)))
        .spawn()
        .expect("it runs");
    let mut ours = BufReader::new(ours);
    let mut next = || {
        let mut line = String::new();
        ours.read_line(&mut line).expect("a line");
        line
    };
    assert!(next().contains("1-a"));
    put(&home, "2-a.json", r#""kind":"resume""#);
    assert!(next().contains("2-a"), "it goes on while somebody reads");

    drop(ours);
    ends(child);
}

/// Nobody reads what `child` prints any more, and it finds that out.
fn ends(mut child: Child) {
    let until = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        match child.try_wait().expect("asked") {
            Some(ended) => break ended,
            None if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                panic!("it went on with nobody there");
            }
        }
    };
    assert!(ended.success(), "{ended}");
}

#[test]
fn following_without_a_word_is_refused() {
    let home = Home::new();
    let out = home.run(&["--quiet", "bot", "inbox", "b", "--follow"]);
    assert_eq!(out.status.code(), Some(2), "{}", said(&out));
}

fn damage(path: &Path) {
    std::fs::write(path, "{").expect("written");
}

#[test]
fn another_machine_is_refused() {
    let home = Home::new();
    let out = home.run(&["-m", "devbox", "bot", "report", "invoice", "--text", "x"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(said(&out).contains("devbox"), "{}", said(&out));
    assert!(!home.0.path().join("bots").exists());
}
