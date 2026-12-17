//! Manual real-agent verification skeletons (`tty7-rf4.8`).
//!
//! These tests are `#[ignore]` and run only when `TTY7_REAL_AGENT_TESTS=1`.
//! They skip when the required agent binary is not on `PATH`. Default CI uses
//! the synthetic fixture and fake-agent tests instead; the full manual
//! checklist is in `docs/agents/virtual-agent-sessions.mdx`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Scratch {
    _root: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    neutral: PathBuf,
    project: PathBuf,
}

impl Scratch {
    fn new() -> Scratch {
        let root = tempfile::tempdir().expect("scratch dir");
        let home = root.path().join("home");
        let config = root.path().join("config");
        let neutral = root.path().join("neutral");
        let project = root.path().join("project");
        for dir in [&home, &config, &neutral, &project] {
            std::fs::create_dir_all(dir).expect("create scratch dir");
        }
        Scratch {
            _root: root,
            home,
            config,
            neutral,
            project,
        }
    }

    fn trace(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tty7"));
        cmd.arg("trace")
            .args(args)
            .current_dir(&self.neutral)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("TTY7_CONFIG_DIR", &self.config)
            .env("TTY7_DATA_DIR", &self.config)
            .env_remove("TTY7_PANE")
            .env_remove("TTY7_WS")
            .env_remove("TTY7_SOCKET");
        cmd.output().expect("run tty7 trace")
    }
}

fn gate(env_name: &str) -> Option<PathBuf> {
    if std::env::var("TTY7_REAL_AGENT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set TTY7_REAL_AGENT_TESTS=1 to run real-agent tests");
        return None;
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(env_name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let candidate = dir.join(format!("{env_name}.exe"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    eprintln!("skipped: {env_name} is not on PATH");
    None
}

fn assert_trace_ran(agent: &str, out: &Output, stdout_marker: &str) {
    assert!(
        out.status.success(),
        "{agent} trace failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(stdout_marker),
        "{agent} trace produced unexpected stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn trace_pi(scratch: &Scratch, pi: &Path, extra: &[&str], prompt: &str) -> Output {
    let mut args = vec!["--agent", "pi"];
    args.extend_from_slice(extra);
    args.push("--");
    let pi = pi.to_string_lossy().into_owned();
    args.push(&pi);
    args.extend_from_slice(&["-p", "--mode", "json", prompt]);
    scratch.trace(&args)
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_pi_trace() {
    let Some(pi) = gate("pi") else {
        return;
    };
    let scratch = Scratch::new();
    let out = trace_pi(&scratch, &pi, &["--name", "pi manual"], "say hi");
    assert_trace_ran("pi", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_claude_trace() {
    let Some(claude) = gate("claude") else {
        return;
    };
    let scratch = Scratch::new();
    let claude = claude.to_string_lossy().into_owned();
    let out = scratch.trace(&[
        "--agent",
        "claude",
        "--name",
        "claude manual",
        "--",
        &claude,
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "say hello",
    ]);
    assert_trace_ran("claude", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_codex_trace() {
    let Some(codex) = gate("codex") else {
        return;
    };
    let scratch = Scratch::new();
    let codex = codex.to_string_lossy().into_owned();
    let out = scratch.trace(&[
        "--agent",
        "codex",
        "--name",
        "codex manual",
        "--",
        &codex,
        "exec",
        "--json",
        "say hello",
    ]);
    assert_trace_ran("codex", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_ptrek_isolated_identity() {
    let Some(pi) = gate("pi") else {
        return;
    };
    let scratch = Scratch::new();
    let project = scratch.project.to_string_lossy().into_owned();
    let out = trace_pi(
        &scratch,
        &pi,
        &[
            "--parent",
            "%1",
            "--project",
            &project,
            "--name",
            "ptrek isolated",
        ],
        "say hi",
    );
    assert_trace_ran("ptrek", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_hook_bridge_no_duplicate() {
    let Some(pi) = gate("pi") else {
        return;
    };
    let scratch = Scratch::new();
    let out = trace_pi(&scratch, &pi, &["--name", "hook suppression"], "say hi");
    assert_trace_ran("hook bridge", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_gemini_trace() {
    let Some(gemini) = gate("gemini") else {
        return;
    };
    let scratch = Scratch::new();
    let gemini = gemini.to_string_lossy().into_owned();
    let out = scratch.trace(&[
        "--agent",
        "gemini",
        "--name",
        "gemini manual",
        "--",
        &gemini,
        "-p",
        "--output-format",
        "stream-json",
        "say hi",
    ]);
    assert_trace_ran("gemini", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_qwen_trace() {
    let Some(qwen) = gate("qwen") else {
        return;
    };
    let scratch = Scratch::new();
    let qwen = qwen.to_string_lossy().into_owned();
    let out = scratch.trace(&[
        "--agent",
        "qwen",
        "--name",
        "qwen manual",
        "--",
        &qwen,
        "-p",
        "--output-format",
        "stream-json",
        "say hi",
    ]);
    assert_trace_ran("qwen", &out, "{");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_opencode_trace() {
    let Some(opencode) = gate("opencode") else {
        return;
    };
    let scratch = Scratch::new();
    let opencode = opencode.to_string_lossy().into_owned();
    let out = scratch.trace(&[
        "--agent",
        "opencode",
        "--name",
        "opencode manual",
        "--",
        &opencode,
        "run",
        "--format",
        "json",
        "say hi",
    ]);
    assert_trace_ran("opencode", &out, "{");
}
