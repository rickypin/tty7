//! Manual skeleton for real Pi/Claude hook checks.
//!
//! CI never depends on real agent binaries. These tests are ignored by
//! default; set `TTY7_REAL_AGENT_TESTS=1` and invoke with `--run-ignored` on a
//! machine with the agent installed. A missing binary skips instead of failing.
#![cfg(unix)]

use std::process::{Command, Stdio};

fn real_tests_enabled() -> bool {
    std::env::var("TTY7_REAL_AGENT_TESTS").is_ok_and(|value| matches!(value.trim(), "1" | "true"))
}

fn has_binary(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name} >/dev/null 2>&1"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn prepare_real_test(binary: &str, scenario: &str) -> bool {
    if !real_tests_enabled() {
        return false;
    }
    if !has_binary(binary) {
        eprintln!("skipping {scenario}: `{binary}` is not installed");
        return false;
    }
    true
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_pi_hook() {
    if !prepare_real_test("pi", "real Pi hook") {
        return;
    }
    // Manual skeleton: in a disposable daemon and pane, install the Pi bridge,
    // run a Pi parent and a child process, and verify the child row appears
    // under the pane while the parent pane's AgentSessionState stays intact.
    // The default suite covers the same route with synthetic payloads and a
    // fake foreground process in agent_hook_sessions.rs.
    eprintln!("real Pi hook prerequisites present; follow the manual checklist");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_claude_hook() {
    if !prepare_real_test("claude", "real Claude hook") {
        return;
    }
    // Manual skeleton: same as the Pi check for Claude main, subagent
    // (agent_id/agent_type/isSidechain), and a traced child.
    eprintln!("real Claude hook prerequisites present; follow the manual checklist");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_hook_bridge_no_duplicate() {
    if !prepare_real_test("pi", "real hook bridge duplicate check") {
        return;
    }
    // Manual skeleton: run an untraced parent and a traced child with the same
    // bridge, verifying only the untraced child reports and no duplicate rows
    // or pane state changes occur.
    eprintln!("real hook bridge prerequisites present; follow the manual checklist");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_claude_permission_decision() {
    if !prepare_real_test("claude", "real Claude permission decision") {
        return;
    }
    // Manual checklist (CI uses synthetic payloads in
    // agent_hook_sessions::synthetic_claude_decision_hook_*):
    // 1. In a disposable config dir, start tty7-server --daemon and a pane.
    // 2. Install Claude hooks from tty7 settings.
    // 3. In the pane run Claude and trigger a permission prompt that stays
    //    Waiting on the synthetic virtual row.
    // 4. From a decision-enabled client allow it and confirm the hook stdout
    //    lets Claude continue; trigger another and deny it; confirm Claude
    //    still asks normally when the daemon is stopped or the request times
    //    out (fail-open with no decision).
    // 5. Confirm no keystrokes were injected into the pane and the pane's
    //    agent state was not changed by the decision reply itself.
    eprintln!("real Claude prerequisites present; follow the manual checklist");
}

#[test]
#[ignore = "manual real-agent check; set TTY7_REAL_AGENT_TESTS=1"]
fn real_agent_codex_permission_decision() {
    if !prepare_real_test("codex", "real Codex permission decision") {
        return;
    }
    // Same manual checklist as Claude, using Codex's PermissionRequest hook
    // and its question PreToolUse payload. Verify allow/deny stdout shapes are
    // accepted by the installed Codex version and that an old daemon (no
    // agent-decisions feature) leaves Codex in its normal prompt flow.
    eprintln!("real Codex prerequisites present; follow the manual checklist");
}
