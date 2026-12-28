//! `tty7 bot` as a bot calls it: the real command, with no server anywhere.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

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
            r#"{"kind":"ask","key":"k","text":"Why?","options":["a","b"],"because":"c"}"#,
        ),
        (
            ["bot", "state", "b", "--stdin-json"],
            r#"{"name":"B","next":"n","url":"http://localhost/","stale_after":"2h"}"#,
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
        &["bot", "show", "invoice"],
        &["bot", "rm", "invoice"],
    ] {
        let (code, why) = exit(home.run(args));
        assert_eq!(code, Some(2), "{args:?}: {why}");
        assert!(!why.is_empty(), "{args:?}");
    }
    for stdin in [
        r#"{"text":"x","option":["y"]}"#,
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
