use std::io;
use std::io::{BufRead as _, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::core::agent_hook_route::{HookBackground, HookLaunch, hook_subagent_id};
use crate::core::agent_session::{
    clip_chars_with_mark, normalize_activity_summary, normalize_reply,
};
use crate::core::cli_agent::{AGENT_EVENT_SENTINEL, CLIAgent};
use crate::core::regular_file;
use crate::core::tool_operation::ToolOperation;
use crate::host::Host;

pub const TTY7_ENV_MARKER: &str = "TTY7";
pub const TTY7_TRACED_ENV: &str = "TTY7_TRACED";

const GROK_HOOK_ENV: &str = "GROK_HOOK_EVENT";

/// A tool report carries the tool's whole output. One cut short is no JSON any
/// more: it would lose its event, and with it the ids that say whose it is.
const MAX_STDIN: u64 = 8 * 1024 * 1024;

fn trace_value_suppresses(value: &std::ffi::OsStr) -> bool {
    let value = value.to_string_lossy();
    let value = value.trim();
    value == "1" || value.eq_ignore_ascii_case("true")
}

fn traced_hook_suppressed() -> bool {
    std::env::var_os(TTY7_TRACED_ENV).is_some_and(|value| trace_value_suppresses(&value))
}

pub fn run_agent_hook(agent: &str, event: &str) {
    let input_capability_event =
        event == crate::core::agent_input::AGENT_SESSION_INPUT_CAPABILITY_EVENT;
    // Traced agents suppress their hook reports (the trace wrapper owns the
    // lifecycle), but the input-channel capability must still reach the
    // daemon or the UI would never learn the host can consume a queue.
    if traced_hook_suppressed() && !input_capability_event {
        return;
    }
    detach_console();
    if std::env::var_os(TTY7_ENV_MARKER).is_none() {
        return;
    }
    let agent = effective_agent(agent, std::env::var_os(GROK_HOOK_ENV).is_some());
    let mut input = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().take(MAX_STDIN).read_to_string(&mut input);
    }
    let input = hook_payload(agent, input, |k| std::env::var(k).ok());
    if input_capability_event {
        if matches!(agent, "pi" | "omp" | "prime-agent") {
            report_input_capability(&input);
        }
        return;
    }
    let Some(event) = effective_event(agent, event, &input) else {
        return;
    };
    let body = build_hook_body(agent, event, &input);
    if body_requests_decision(&body) {
        match report_decision_to_daemon(&body) {
            Ok(decision) => {
                if let Some(decision) = decision.filter(|decision| covers(*decision, &body)) {
                    write_decision_stdout(agent, event, decision);
                }
                return;
            }
            Err(()) => {
                report_to_terminal(event, &body);
                return;
            }
        }
    }
    if report_to_daemon(&body) {
        return;
    }
    report_to_terminal(event, &body);
}

/// The way for a report the daemon did not take.
fn report_to_terminal(event: &str, body: &str) {
    if let Some(body) = tty_body(event, body) {
        write_to_controlling_tty(&hook_sequence(&body));
    }
}

fn body_requests_decision(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("decision_via_hook").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// Whether an answer can stand for what `body` asked. Allow cannot where the
/// body says that it does not hold the whole operation, whoever gave it: a
/// daemon that knows nothing of operations offers Allow for the summary. The
/// agent then asks where it runs, as it does without an answer.
fn covers(decision: crate::core::agent_session::AgentSessionDecision, body: &str) -> bool {
    use crate::core::agent_session::AgentSessionDecision;
    match decision {
        AgentSessionDecision::Deny => true,
        AgentSessionDecision::Allow => serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|body| body["operation"]["complete"] == true),
    }
}

/// Report a decision-capable hook event and wait for the owning daemon's
/// answer. An old daemon answers `InputAck` (fail-open), as does a new daemon
/// that refused the request over a limit or found no matching virtual session.
fn report_decision_to_daemon(
    body: &str,
) -> Result<Option<crate::core::agent_session::AgentSessionDecision>, ()> {
    let Some(pane) = std::env::var(crate::daemon::pane::TTY7_PANE_ENV)
        .ok()
        .and_then(|p| p.trim().parse::<u64>().ok())
    else {
        return Err(());
    };
    crate::client::PaneClient::local()
        .report_agent_event_decision(pane, std::process::id(), body)
        .map_err(|_| ())
}

/// Claude Code / Codex hook stdout for a decision. Any shape an agent does not
/// understand is a failure for that hook, which keeps the agent in its normal
/// approval flow.
fn decision_stdout(
    agent: &str,
    event: &str,
    decision: crate::core::agent_session::AgentSessionDecision,
) -> Option<String> {
    use crate::core::agent_session::AgentSessionDecision;
    let normalized = crate::core::agent_session::normalize_agent_key(agent);
    let agent = normalized.as_str();
    let deny_message = "Denied by tty7 user.";
    let value = match (agent, event) {
        ("claude" | "codex", "permission-request") => {
            let mut decision_obj = serde_json::Map::new();
            decision_obj.insert(
                "behavior".into(),
                serde_json::Value::String(decision.as_str().into()),
            );
            if decision == AgentSessionDecision::Deny {
                decision_obj.insert(
                    "message".into(),
                    serde_json::Value::String(deny_message.into()),
                );
            }
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": serde_json::Value::Object(decision_obj),
                }
            })
        }
        ("claude" | "codex", "question-asked") => {
            let mut out = serde_json::Map::new();
            out.insert(
                "hookEventName".into(),
                serde_json::Value::String("PreToolUse".into()),
            );
            out.insert(
                "permissionDecision".into(),
                serde_json::Value::String(decision.as_str().into()),
            );
            if decision == AgentSessionDecision::Deny {
                out.insert(
                    "permissionDecisionReason".into(),
                    serde_json::Value::String(deny_message.into()),
                );
            }
            serde_json::json!({ "hookSpecificOutput": serde_json::Value::Object(out) })
        }
        _ => return None,
    };
    Some(value.to_string())
}

fn write_decision_stdout(
    agent: &str,
    event: &str,
    decision: crate::core::agent_session::AgentSessionDecision,
) {
    let Some(output) = decision_stdout(agent, event, decision) else {
        return;
    };
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(output.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

/// Tell the local daemon this host can consume its session's input queue.
/// Silently inert when the environment names no virtual session, the daemon
/// is old, or the feature was not negotiated — never an error the agent sees.
fn report_input_capability(input: &str) {
    use crate::core::agent_input::{
        AGENT_SESSION_ID_ENV, AGENT_SESSION_INPUT_ENV, AGENT_SESSION_INPUT_PROTOCOL_VERSION,
    };
    if std::env::var(AGENT_SESSION_INPUT_ENV).as_deref() != Ok("1") {
        return;
    }
    let Some(raw_id) = std::env::var(AGENT_SESSION_ID_ENV).ok() else {
        return;
    };
    let Ok(id) = raw_id
        .trim()
        .parse::<crate::core::agent_session::AgentSessionId>()
    else {
        return;
    };
    let payload: serde_json::Value =
        serde_json::from_str(input).unwrap_or_else(|_| serde_json::json!({}));
    let version = payload
        .get("version")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(AGENT_SESSION_INPUT_PROTOCOL_VERSION);
    if version != AGENT_SESSION_INPUT_PROTOCOL_VERSION {
        return;
    }
    let Ok(client) =
        crate::client::ControlClient::connect(&crate::daemon::control::ControlHello::host_rpc(
            format!("agent-hook-{}", std::process::id()),
            "local",
        ))
    else {
        return;
    };
    if client.supports_agent_session_input() {
        let _ = client.agent_session_input_capability(id, version);
    }
    client.close();
}

/// Hand the report to the daemon that owns this pane, over its socket.
///
/// The tty is the channel of last resort. The agent draws on it too, and a
/// tty write is not atomic — on macOS the kernel parks a writer mid-write
/// whenever the output queue is full, which is exactly when an agent is busy
/// redrawing — so the agent's output can land inside the sequence, break it,
/// and leave the rest of it on screen as text. The socket has no such
/// neighbour. It only works where the daemon runs, though: a hook the
/// environment points at no daemon, at a daemon that predates this message,
/// or at a pane it does not run in (see `DaemonPane::report_agent_event`)
/// falls back to the tty.
fn report_to_daemon(body: &str) -> bool {
    let Some(pane) = std::env::var(crate::daemon::pane::TTY7_PANE_ENV)
        .ok()
        .and_then(|p| p.trim().parse::<u64>().ok())
    else {
        return false;
    };
    crate::client::PaneClient::local()
        .report_agent_event(pane, std::process::id(), body)
        .is_ok()
}

#[cfg(not(unix))]
fn detach_console() {
    use windows_sys::Win32::System::Console::FreeConsole;
    unsafe {
        FreeConsole();
    }
}

#[cfg(unix)]
fn detach_console() {}

/// The event's payload: what the agent wrote on stdin, or — for jcode, which
/// leaves stdin closed and describes the event in its environment instead —
/// the JSON mirror it exports as `JCODE_HOOK_PAYLOAD` (`session_id`, `cwd`,
/// and the event's own fields).
fn hook_payload(agent: &str, stdin: String, env: impl Fn(&str) -> Option<String>) -> String {
    if agent == "jcode"
        && stdin.trim().is_empty()
        && let Some(payload) = env("JCODE_HOOK_PAYLOAD").filter(|p| !p.trim().is_empty())
    {
        return payload;
    }
    stdin
}

fn effective_agent(agent: &str, ran_by_grok: bool) -> &str {
    if ran_by_grok { "grok" } else { agent }
}

// The tools that stop a turn to ask the user a question: Claude's
// `AskUserQuestion` and Codex's `request_user_input`. Neither goes through a
// permission prompt, so their `PreToolUse` is the only sign the turn is now
// waiting on the user.
use crate::core::pending_prompt::QUESTION_TOOLS;

/// The installed name of a tool call's failure. It goes out as `tool-complete`
/// with the failure in `call`, so that a daemon that knows no failures still
/// sees the call end.
///
/// That is for a subagent. The pane's own agent has it go out as `tool-end`,
/// which leaves the pane's status alone but for a request that the call made.
const TOOL_FAILED: &str = "tool-failed";

/// The installed name of a turn that the user ended: by refusing a request, or
/// with a key. It goes out as `stop`, which every daemon knows, and says besides
/// that nobody has to be told.
const INTERRUPTED: &str = "interrupted";

fn effective_event<'a>(agent: &str, event: &'a str, stdin_json: &str) -> Option<&'a str> {
    let event = match event {
        "tool_execution_start" => "tool-start",
        "tool_execution_end" => "tool-end",
        "agent_settled" => "stop",
        _ => event,
    };
    // `tool-start` is not an event of its own for Claude/Codex: it fires
    // before every tool call, and only the ones that ask the user something
    // change the status. A subagent's are for its own page, and Pi's for
    // virtual sessions; those leave the pane's status alone. So does one of
    // Claude in the pane. It says which calls there are, for a request to be
    // told from the calls that end meanwhile, and is nothing without an id.
    if event == "tool-start" {
        let payload = serde_json::from_str::<serde_json::Value>(stdin_json).ok();
        if let Some(tool) = payload
            .as_ref()
            .and_then(|payload| payload.get("tool_name"))
            .and_then(|t| t.as_str())
            && QUESTION_TOOLS.contains(&tool)
        {
            return Some("question-asked");
        }
        let subagent = matches!(agent, "claude" | "codex")
            && payload.as_ref().is_some_and(|payload| {
                payload
                    .get("agent_id")
                    .or_else(|| payload.get("agentId"))
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| !id.trim().is_empty())
                    || payload
                        .get("is_sidechain")
                        .or_else(|| payload.get("isSidechain"))
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false)
            });
        let own = agent == "claude"
            && payload
                .as_ref()
                .is_some_and(|payload| payload_str(payload, &["tool_use_id"]).is_some());
        if matches!(agent, "pi" | "omp" | "prime-agent") || subagent || own {
            return Some("tool-start");
        }
        return None;
    }
    // A failed call matters to a subagent's own page, and to the request it
    // made. The status of the pane's own agent never heard of one, and a report
    // of it must not start to change that in any other way.
    if event == TOOL_FAILED {
        return serde_json::from_str::<serde_json::Value>(stdin_json)
            .is_ok_and(|payload| {
                payload_str(&payload, &["agent_id", "agentId"]).is_some()
                    || agent == "claude" && payload_str(&payload, &["tool_use_id"]).is_some()
            })
            .then_some(TOOL_FAILED);
    }
    // Grok runs Claude's hooks as well, and may mean something else by these.
    if matches!(event, INTERRUPTED | "tool-batch-end") && agent != "claude" {
        return None;
    }
    // This one holds what every call returned. If it cannot be read, being cut
    // short, it does not say whose calls are over.
    if event == "tool-batch-end" && serde_json::from_str::<serde_json::Value>(stdin_json).is_err() {
        return None;
    }
    // Antigravity has no turn-start event, only `PreInvocation` before every
    // model call. The first call of a turn starts it; later ones are the same
    // turn still working, and must not count as new prompts. `Stop` with
    // `fullyIdle: false` ends one execution loop while more are queued.
    if agent == "antigravity"
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdin_json)
    {
        if event == "prompt-submit"
            && payload
                .get("invocationNum")
                .and_then(|n| n.as_u64())
                .unwrap_or(0)
                > 0
        {
            return Some("tool-complete");
        }
        if event == "stop" && payload.get("fullyIdle").and_then(|v| v.as_bool()) == Some(false) {
            return None;
        }
    }
    // Qoder, its China build and CodeBuddy also emit SessionStart after
    // compacting the active turn. Preserve its status until a real turn or
    // session boundary arrives.
    if matches!(agent, "qodercli" | "qoderclicn" | "codebuddy")
        && event == "session-start"
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdin_json)
        && payload.get("source").and_then(|value| value.as_str()) == Some("compact")
    {
        return None;
    }
    if matches!(agent, "copilot" | "grok" | "droid" | "gemini") && event == "notification" {
        let blocks = stdin_json.contains("elicitation_dialog")
            || (matches!(agent, "copilot" | "droid") && stdin_json.contains("permission_prompt"))
            // Gemini's only notification kind so far, but naming it keeps a
            // future non-blocking one from being read as a block.
            || (agent == "gemini" && stdin_json.contains("ToolPermission"));
        return blocks.then_some("permission-request");
    }
    // Phase 2c/2d hook sentinels. The Pi bridge normally emits the mapped
    // sentinel itself, but direct `agent-hook pi ...` invocations and older
    // bridge builds can pass the SDK event names; map them before building the
    // body so the daemon never sees an unknown event and drops to the tty.
    if event == "session_shutdown" {
        return Some("session-end");
    }
    if matches!(agent, "pi" | "omp" | "prime-agent") && event == "before_agent_start" {
        return Some("prompt-submit");
    }
    if event == "ui_prompt_start"
        && let Ok(payload) = serde_json::from_str::<serde_json::Value>(stdin_json)
    {
        let confirm = payload
            .get("kind")
            .and_then(|value| value.as_str())
            .is_some_and(|kind| {
                kind.eq_ignore_ascii_case("confirm") || kind.eq_ignore_ascii_case("permission")
            });
        return Some(if confirm {
            "permission-request"
        } else {
            "question-asked"
        });
    }
    Some(event)
}

/// What the daemon gets when Claude runs its hooks with `input`: nothing when
/// tty7 installs none for that event, or when that one says nothing.
#[cfg(all(test, unix))]
pub(crate) fn claude_hook_report(input: &serde_json::Value) -> Option<String> {
    let name = input["hook_event_name"].as_str()?;
    let (_, event) = CLAUDE_HOOK_EVENTS.iter().find(|(hook, _)| *hook == name)?;
    let input = input.to_string();
    let event = effective_event("claude", event, &input)?;
    Some(build_hook_body("claude", event, &input))
}

#[cfg(test)]
fn build_hook_sequence(agent: &str, event: &str, stdin_json: &str) -> Vec<u8> {
    hook_sequence(&build_hook_body(agent, event, stdin_json))
}

/// The report as it goes out on the tty: the body wrapped in the OSC 777
/// notification the daemon's reader looks for.
fn hook_sequence(body: &str) -> Vec<u8> {
    format!("\x1b]777;notify;{AGENT_EVENT_SENTINEL};{body}\x07").into_bytes()
}

fn payload_str<'a>(payload: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
    })
}

fn pid_value(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number.as_u64().filter(|pid| *pid > 0),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok().filter(|pid| *pid > 0),
        _ => None,
    }
}

fn hook_agent_pid_from(
    agent: &str,
    payload: &serde_json::Value,
    env: impl FnOnce() -> Option<String>,
) -> Option<u64> {
    for key in [
        "agent_pid",
        "agentPid",
        "CLAUDE_PID",
        "claude_pid",
        "claudePid",
    ] {
        if let Some(pid) = payload.get(key).and_then(pid_value) {
            return Some(pid);
        }
    }
    if agent == "claude" {
        return env().and_then(|value| pid_value(&serde_json::Value::String(value)));
    }
    None
}

fn hook_agent_pid(agent: &str, payload: &serde_json::Value) -> Option<u64> {
    hook_agent_pid_from(agent, payload, || std::env::var("CLAUDE_PID").ok())
}

fn safe_tool_input_summary(payload: &serde_json::Value) -> Option<String> {
    let raw = payload
        .get("tool_input")
        .or_else(|| payload.get("toolInput"))
        .or_else(|| payload.get("args"))?;
    let parsed;
    let input = match raw {
        serde_json::Value::String(text) => {
            parsed = serde_json::from_str::<serde_json::Value>(text).ok()?;
            &parsed
        }
        value @ serde_json::Value::Object(_) => value,
        _ => return None,
    };
    for key in [
        "command",
        "file_path",
        "notebook_path",
        "path",
        "url",
        "pattern",
        "query",
        "description",
    ] {
        let Some(value) = input.get(key) else {
            continue;
        };
        let summary = match value {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Array(parts) => parts
                .iter()
                .map(|part| part.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?
                .join(" "),
            _ => continue,
        };
        if !summary.trim().is_empty() {
            return Some(summary);
        }
    }
    None
}

fn hook_is_sidechain(payload: &serde_json::Value) -> Option<bool> {
    payload
        .get("is_sidechain")
        .or_else(|| payload.get("isSidechain"))
        .and_then(|value| value.as_bool())
}

/// What a tool report says about its call beyond the tool and the summary.
fn hook_call(
    agent: &str,
    event: &str,
    payload: &serde_json::Value,
    summary: Option<&str>,
) -> Option<crate::core::agent_session::ActivityCall> {
    let text = |keys: &[&str]| payload_str(payload, keys).map(str::to_string);
    let description = payload
        .get("tool_input")
        .and_then(|input| payload_str(input, &["description"]))
        // For a tool without anything better the description is the summary.
        .filter(|description| Some(normalize_activity_summary(description).as_str()) != summary)
        .map(str::to_string);
    // Claude has an event for a call that failed, so the other one says that it
    // did not.
    let failed = match event {
        TOOL_FAILED => Some(true),
        "tool-complete" if agent == "claude" => Some(false),
        "tool-end" => payload.get("is_error").and_then(|failed| failed.as_bool()),
        _ => None,
    };
    crate::core::agent_session::ActivityCall {
        id: text(&["tool_use_id"]),
        description,
        failed,
        error: (failed == Some(true)).then(|| text(&["error"])).flatten(),
        duration_ms: payload.get("duration_ms").and_then(|ms| ms.as_u64()),
    }
    .normalized()
}

/// The subagent a finished launch started, from the launching tool's result.
fn claude_launch(payload: &serde_json::Value) -> Option<HookLaunch> {
    if !matches!(payload_str(payload, &["tool_name"])?, "Agent" | "Task") {
        return None;
    }
    let result = payload.get("tool_response")?;
    let input = payload
        .get("tool_input")
        .unwrap_or(&serde_json::Value::Null);
    let text = |key: &str| {
        payload_str(result, &[key])
            .or_else(|| payload_str(input, &[key]))
            .map(str::to_string)
    };
    HookLaunch {
        agent_id: payload_str(result, &["agentId"])?.to_string(),
        name: text("description"),
        task: text("prompt"),
        running: payload_str(result, &["status"]) == Some("async_launched"),
        finished: payload_str(result, &["status"]) == Some("completed"),
    }
    .normalized()
}

/// What Claude still has running in the background when its turn ends, by id:
/// some of its subagents (`web-fetch`) never report an end of their own. What
/// cannot be a subagent or have one is left out. `None` when Claude does not
/// say, or not in a way that can be passed on whole.
fn claude_background(payload: &serde_json::Value) -> Option<HookBackground> {
    // Claude writes the list right before it runs the hook, and the hook may
    // go on to wait for the transcript.
    let at_ms = crate::daemon::agent_sessions::system_now_ms();
    let ids = payload
        .get("background_tasks")?
        .as_array()?
        .iter()
        .filter(|task| {
            !matches!(
                payload_str(task, &["type"]),
                Some("shell" | "monitor" | "MCP task")
            )
        })
        .map(|task| hook_subagent_id(payload_str(task, &["id"])?))
        .collect::<Option<_>>()?;
    Some(HookBackground { ids, at_ms })
}

/// The name Codex gave a subagent, for the subagent's own start. The start says
/// which file the subagent's thread is recorded in, and the first line of that
/// file who it is. The task is not to be had: Codex records it encrypted.
fn codex_launch(payload: &serde_json::Value) -> Option<HookLaunch> {
    let agent_id = payload_str(payload, &["agent_id"])?;
    let first = first_line(Path::new(payload_str(payload, &["transcript_path"])?))?;
    let meta = first.get("payload")?;
    if payload_str(&first, &["type"]) != Some("session_meta")
        || payload_str(meta, &["id"]) != Some(agent_id)
    {
        return None;
    }
    let spawn = meta
        .pointer("/source/subagent/thread_spawn")
        .unwrap_or(&serde_json::Value::Null);
    let text = |key: &str| payload_str(meta, &[key]).or_else(|| payload_str(spawn, &[key]));
    let name = text("agent_path")
        .and_then(|path| path.rsplit('/').find(|part| !part.is_empty()))
        .or_else(|| text("agent_nickname"))?;
    HookLaunch {
        agent_id: agent_id.to_string(),
        name: Some(name.to_string()),
        task: None,
        running: true,
        finished: false,
    }
    .normalized()
}

/// The first line of a JSON lines file. The instructions an agent runs with are
/// in it, so it is long, but not without limit.
fn first_line(path: &Path) -> Option<serde_json::Value> {
    const MAX: u64 = 4 * 1024 * 1024;
    // Opening a pipe would wait for whoever writes to it.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut line = Vec::new();
    std::io::BufReader::new(std::fs::File::open(path).ok()?.take(MAX))
        .read_until(b'\n', &mut line)
        .ok()?;
    serde_json::from_slice(&line).ok()
}

/// What a subagent hands back: its last message when it stops, or the report it
/// passes to the tool that ends it. For Pi, what a turn came to.
fn subagent_reply(event: &str, payload: &serde_json::Value) -> Option<String> {
    let text = match event {
        "stop" => payload_str(payload, &["reply"])?,
        "subagent-stop" => payload_str(payload, &["last_assistant_message"])?,
        "tool-complete" if payload_str(payload, &["tool_name"])? == "SubagentHandback" => {
            payload_str(payload.get("tool_input")?, &["message"])?
        }
        _ => return None,
    };
    let text = normalize_reply(text);
    (!text.trim().is_empty()).then_some(text)
}

fn add_hook_child_fields(
    agent: &str,
    event: &str,
    payload: &serde_json::Value,
    body: &mut serde_json::Value,
) {
    use crate::core::agent_session::{
        MAX_AGENT_SESSION_SUMMARY_BYTES, normalize_prompt, normalize_tool_name,
        sanitize_single_line,
    };

    if let Some(mode) = payload_str(payload, &["mode"]) {
        let mode = sanitize_single_line(mode, 128);
        if !mode.is_empty() {
            body["mode"] = serde_json::Value::String(mode);
        }
    }
    if let Some(pid) = hook_agent_pid(agent, payload) {
        body["agent_pid"] = serde_json::json!(pid);
    }
    if let Some(agent_id) = payload_str(payload, &["agent_id", "agentId"]) {
        // Identity fields are never clipped: clipping two distinct overlong
        // ids together would collide their virtual sessions. The daemon
        // rejects an overlong agent_id at parse time and acknowledges the
        // report without falling back to the tty.
        let agent_id = sanitize_single_line(agent_id, usize::MAX);
        if !agent_id.is_empty() {
            body["agent_id"] = serde_json::Value::String(agent_id);
        }
    }
    if let Some(agent_type) = payload_str(payload, &["agent_type", "agentType"])
        // What Codex calls a subagent nobody gave a type.
        .filter(|kind| agent != "codex" || *kind != "default")
    {
        let agent_type = sanitize_single_line(agent_type, MAX_AGENT_SESSION_SUMMARY_BYTES);
        if !agent_type.is_empty() {
            body["agent_type"] = serde_json::Value::String(agent_type);
        }
    }
    if let Some(sidechain) = hook_is_sidechain(payload) {
        body["is_sidechain"] = serde_json::Value::Bool(sidechain);
        body["isSidechain"] = serde_json::Value::Bool(sidechain);
    }
    if let Some(tool_name) = payload_str(payload, &["tool_name", "toolName", "name"]) {
        let tool_name = normalize_tool_name(tool_name);
        if !tool_name.is_empty() {
            body["tool_name"] = serde_json::Value::String(tool_name);
        }
    }
    let explicit_tool_summary = payload_str(payload, &["tool_summary", "toolSummary"]);
    let explicit_summary = payload_str(payload, &["summary"]);
    let derived_tool_summary = if explicit_tool_summary.is_none() && explicit_summary.is_none() {
        safe_tool_input_summary(payload)
    } else {
        None
    };
    let tool_summary = explicit_tool_summary
        .or(derived_tool_summary.as_deref())
        .map(normalize_activity_summary)
        .filter(|summary| !summary.is_empty());
    let summary = explicit_summary
        .or_else(|| {
            if tool_summary.is_some() {
                None
            } else {
                payload_str(
                    payload,
                    &[
                        "last_reply",
                        "lastReply",
                        "last_assistant_message",
                        "lastAssistantMessage",
                    ],
                )
            }
        })
        .map(normalize_activity_summary)
        .filter(|summary| !summary.is_empty());
    if let Some(tool_summary) = &tool_summary {
        body["tool_summary"] = serde_json::Value::String(tool_summary.clone());
        if summary.is_none() {
            body["summary"] = serde_json::Value::String(tool_summary.clone());
        }
    }
    if let Some(summary) = &summary {
        body["summary"] = serde_json::Value::String(summary.clone());
        if tool_summary.is_none() {
            body["tool_summary"] = serde_json::Value::String(summary.clone());
        }
    }
    // More about a subagent, for the page the user reads it on. The pane's own
    // agent shows all of this in the pane, so nothing of its is sent along, but
    // for which of its calls Claude means and whether that failed. A Pi cannot
    // tell which of the two it is: a Pi that another one started is told apart
    // by the daemon, which drops this for the pane's own.
    let pi = matches!(agent, "pi" | "omp" | "prime-agent");
    if pi || matches!(agent, "claude" | "codex") {
        let subagent = pi || body.get("agent_id").is_some();
        if (subagent || agent == "claude")
            && matches!(
                event,
                "tool-start" | "tool-complete" | "tool-end" | TOOL_FAILED
            )
            && let Some(call) = hook_call(agent, event, payload, tool_summary.as_deref())
            && (subagent || call.id.is_some())
            && let Ok(call) = serde_json::to_value(match subagent {
                true => call,
                false => crate::core::agent_session::ActivityCall {
                    id: call.id,
                    failed: call.failed,
                    ..Default::default()
                },
            })
        {
            body["call"] = call;
        }
        if subagent && let Some(reply) = subagent_reply(event, payload) {
            body["reply"] = serde_json::Value::String(reply);
        }
        // Claude's is told by whoever launched it, the pane's agent or a
        // subagent of its own; Codex's by the subagent itself.
        let launched = match (agent, event) {
            ("claude", "tool-complete") => claude_launch(payload),
            ("codex", "subagent-start") => codex_launch(payload),
            _ => None,
        };
        if let Some(launched) = launched
            && let Ok(launched) = serde_json::to_value(launched)
        {
            body["launched"] = launched;
        }
        if (agent, event) == ("claude", "stop")
            && !subagent
            && let Some(background) = claude_background(payload)
            && let Ok(background) = serde_json::to_value(background)
        {
            body["background"] = background;
        }
    }
    // Pi's `before_agent_start` carries the user's prompt. It is clipped and
    // sanitized here, before it can reach the socket or the tty fallback.
    // Claude's `UserPromptSubmit` keeps its existing pane behavior of not
    // forwarding the prompt text.
    let carries_prompt = matches!(
        event,
        "before_agent_start" | "before-agent-start" | "beforeAgentStart"
    ) || (pi && event == "prompt-submit");
    if carries_prompt && let Some(prompt) = payload_str(payload, &["prompt"]) {
        let prompt = normalize_prompt(prompt);
        if !prompt.is_empty() {
            body["prompt"] = serde_json::Value::String(prompt);
        }
    }
}

/// The report itself, as JSON — see `cli_agent::parse_agent_event_body`.
fn build_hook_body(agent: &str, event: &str, stdin_json: &str) -> String {
    let payload: serde_json::Value =
        serde_json::from_str(stdin_json).unwrap_or(serde_json::json!({}));
    let mut body = serde_json::json!({
        "v": 1,
        "agent": agent,
        "event": match event {
            TOOL_FAILED if payload_str(&payload, &["agent_id", "agentId"]).is_none() => "tool-end",
            TOOL_FAILED => "tool-complete",
            INTERRUPTED => "stop",
            _ => event,
        },
    });
    if event == INTERRUPTED {
        body["interrupted"] = serde_json::Value::Bool(true);
    }
    for (key, alias) in [
        ("session_id", "sessionId"),
        // Cursor names it after the conversation; only its `sessionStart`
        // repeats the same id as `session_id`.
        ("session_id", "conversation_id"),
        ("message", "message"),
        ("notification_type", "notificationType"),
        ("cwd", "cwd"),
        // Goose spells the working directory its own way.
        ("cwd", "working_dir"),
        // What started a session — see `cli_agent::AgentEvent::source`.
        ("source", "source"),
    ] {
        if let Some(v) = payload
            .get(key)
            .or_else(|| payload.get(alias))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
        {
            body[key] = serde_json::Value::String(v.to_string());
        }
    }
    if let Some(message) = body.get_mut("message")
        && let Some(text) = message.as_str()
    {
        *message = clip_chars_with_mark(text, MESSAGE_MAX).into();
    }
    // Antigravity names the session after the conversation, in camelCase.
    // Scoped to it: the alias table is last-write-wins, and another agent's
    // unrelated `conversationId` must not replace its real session id.
    if agent == "antigravity"
        && body.get("session_id").is_none()
        && let Some(id) = payload
            .get("conversationId")
            .or_else(|| payload.get("conversation_id"))
            .or_else(|| payload.get("session_id"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
    {
        body["session_id"] = serde_json::Value::String(id.to_string());
    }
    // Cursor puts `cwd` only on its tool events; the rest carry the workspace
    // roots instead, and the first of those is where the session runs.
    // Antigravity's `workspacePaths` is the same list under its own name.
    if body.get("cwd").is_none()
        && let Some(root) = payload
            .get("workspace_roots")
            .or_else(|| payload.get("workspacePaths"))
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .and_then(|r| r.as_str())
            .filter(|r| !r.is_empty())
    {
        body["cwd"] = serde_json::Value::String(root.to_string());
    }
    add_hook_child_fields(agent, event, &payload, &mut body);
    if agent == "claude" {
        claude_readout(event, &payload, &mut body);
    }
    let mut has_prompt = false;
    if let Some(prompt) =
        crate::core::pending_prompt::from_hook_payload(event, &payload, fresh_prompt_id)
        && let Ok(prompt) = serde_json::to_value(prompt)
    {
        body["prompt"] = prompt;
        has_prompt = true;
    }
    // Claude Code and Codex block on PermissionRequest/PreToolUse hooks and
    // read structured JSON from stdout. Give those reports a fresh random
    // request id the daemon can bind to one pending decision; other agents and
    // prompt-less synthetic events keep the old observational behavior.
    // Only a real tool input can carry an agent decision (and only then can
    // the agent act on allow/deny stdout). Synthetic/legacy reports that name
    // a tool but omit the input stay observational and never block the hook.
    let has_tool_input = crate::core::tool_operation::tool_input(&payload).is_some();
    if has_prompt
        && has_tool_input
        && crate::core::agent_session::agent_supports_hook_decisions(agent)
        && matches!(event, "permission-request" | "question-asked")
    {
        body["request_id"] = serde_json::Value::String(fresh_decision_request_id());
        body["decision_via_hook"] = serde_json::Value::Bool(true);
        // The decision covers the whole input, so whoever takes it is shown
        // the whole input, and not only the prompt's summary.
        if let Some(operation) = ToolOperation::from_hook_payload(&payload)
            && let Ok(operation) = serde_json::to_value(operation)
        {
            body["operation"] = operation;
        }
    }
    body.to_string()
}

/// A random, unguessable id for one pending decision. Uses the OS RNG so a
/// prompt/content cannot predict or collide with another request.
fn fresh_decision_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// An id for a prompt whose payload names none. Each hook is a process of
/// its own, so its pid and the time it ran tell two prompts apart, the same
/// question asked twice included.
fn fresh_prompt_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("tty7-{nanos:x}-{:x}", std::process::id())
}

/// The longest body the tty fallback sends with its prompt still in. The
/// daemon drops an OSC payload past 8 KiB (`osc::MAX_PAYLOAD`), the whole
/// event with it, and every byte is one the agent's own drawing can cut in
/// on. A prompt that does not fit is left out; the status still goes through.
const TTY_BODY_MAX: usize = 4 * 1024;

/// The report as the tty fallback sends it. A subagent's task, its calls and
/// its answer never go that way, nor does all that a request asks to run: the
/// terminal is on screen, and nothing that reads a report from it has a use
/// for them. What does go is what the pane itself shows: a question or a
/// request for permission, and the summaries of the pane's own agent, which
/// for a launch is the subagent's name. A failed call does not go at all:
/// whoever reads the terminal takes a report for the pane's own, whose status
/// never heard of one. Nor does the end of all calls, for the same reason, or
/// the start of one of the pane's own, which says nothing without its id.
fn tty_body<'a>(event: &str, body: &'a str) -> Option<std::borrow::Cow<'a, str>> {
    if matches!(event, TOOL_FAILED | "tool-batch-end") {
        return None;
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body) else {
        return Some(body.into());
    };
    let Some(fields) = value.as_object_mut() else {
        return Some(body.into());
    };
    if event == "tool-start" && fields["agent"] == "claude" && !fields.contains_key("agent_id") {
        return None;
    }
    let private: &[&str] = if fields.contains_key("agent_id") {
        &[
            "launched",
            "background",
            "reply",
            "call",
            "operation",
            "summary",
            "tool_summary",
        ]
    } else {
        &["launched", "background", "reply", "call", "operation"]
    };
    let mut cut = false;
    for key in private {
        cut |= fields.remove(*key).is_some();
    }
    let body = if cut {
        std::borrow::Cow::from(value.to_string())
    } else {
        body.into()
    };
    if body.len() <= TTY_BODY_MAX {
        return Some(body);
    }
    if let Some(fields) = value.as_object_mut() {
        fields.remove("prompt");
    }
    Some(value.to_string().into())
}

/// How much of the end of a transcript is read for the latest reply. One
/// assistant entry is a few KiB; this is room for a long tool result after it.
const TRANSCRIPT_TAIL: u64 = 512 * 1024;

/// How long `Stop` waits for its turn's reply to reach the transcript, and
/// how often it looks meanwhile.
const TRANSCRIPT_CATCH_UP: std::time::Duration = std::time::Duration::from_millis(600);
const TRANSCRIPT_POLL: std::time::Duration = std::time::Duration::from_millis(40);

/// What Claude Code says about its settings, for the composer's toolbar:
/// permission mode, model, the effort level.
///
/// Worked out here, in the hook, because the hook runs where the agent runs —
/// on a remote host its transcript and settings are only readable there.
fn claude_readout(event: &str, payload: &serde_json::Value, body: &mut serde_json::Value) {
    let str_of = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(mode) = str_of(payload.get("permission_mode")) {
        body["permission_mode"] = mode.into();
    }
    // A new session names its model. After that only a finished turn says
    // which it is: the model that wrote the reply `Stop` carries. Any other
    // reply in the transcript may be from before a `/model`, or from before
    // a resume under another `--model` — and saying nothing beats that.
    let model = str_of(payload.get("model")).or_else(|| {
        if event != "stop" {
            return None;
        }
        let reply = str_of(payload.get("last_assistant_message"))?;
        let path = str_of(payload.get("transcript_path"))?;
        let prompt_id = str_of(payload.get("prompt_id"));
        turn_reply_model(Path::new(&path), &reply, prompt_id.as_deref())
    });
    if let Some(model) = &model {
        body["model"] = model.clone().into();
    }
    // Claude says the level it is running at, when it says it — and at the
    // end of a turn it says it whenever the model takes one, so a finished
    // turn without it ran on a model that does not: that is reported as an
    // empty level. So is one for a model Claude's own model catalog lists
    // without effort levels. Otherwise the environment wins over the settings
    // file, as it does for Claude — read only for a model this event names,
    // since the file may set it per model.
    let effort = str_of(payload.get("effort").and_then(|e| e.get("level"))).or_else(|| {
        let model = model.as_deref()?;
        if event == "stop" || catalog_says_no_effort(&claude_model_catalogs(), model) {
            return Some(String::new());
        }
        std::env::var("CLAUDE_CODE_EFFORT_LEVEL")
            .ok()
            .filter(|e| !e.is_empty())
            .or_else(|| configured_effort(&claude_settings(), Some(model)))
    });
    if let Some(effort) = effort {
        body["effort"] = effort.into();
    }
}

/// The effort level Claude's settings give a model: the one set for that
/// model if there is one, the general one otherwise.
fn configured_effort(settings: &serde_json::Value, model: Option<&str>) -> Option<String> {
    let level = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.get("effortLevel"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let per_model = settings.get("modelSettings");
    model
        .and_then(|m| {
            let per_model = per_model?;
            level(
                per_model
                    .get(m)
                    .or_else(|| per_model.get(m.trim_end_matches("[1m]"))),
            )
        })
        .or_else(|| level(Some(settings)))
}

fn claude_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".claude")))
}

fn claude_settings() -> serde_json::Value {
    claude_config_dir()
        .and_then(|d| std::fs::read(d.join("settings.json")).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(serde_json::json!({}))
}

/// The model catalogs Claude Code keeps in its cache, one per account it
/// has signed in with, as parsed JSON. None, if it has not fetched any.
fn claude_model_catalogs() -> Vec<serde_json::Value> {
    let Some(dir) = claude_config_dir().map(|d| d.join("cache").join("model-catalog")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| regular_file::read(&e.path(), MAX_CONFIG_BYTES).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect()
}

/// Whether Claude's model catalogs list `model` as taking no effort level —
/// Haiku, say. Only a model they list counts, and only when every catalog
/// that lists it agrees: a model they do not know may well take one.
fn catalog_says_no_effort(catalogs: &[serde_json::Value], model: &str) -> bool {
    let model = model.trim_end_matches("[1m]");
    let mut listed = catalogs
        .iter()
        .filter_map(|c| c.pointer("/catalog/config/models")?.as_array())
        .flatten()
        .filter(|m| m.get("id").and_then(|id| id.as_str()) == Some(model))
        .peekable();
    listed.peek().is_some()
        && listed.all(|m| {
            m.pointer("/thinking/effort_options")
                .and_then(|o| o.as_array())
                .is_none_or(|o| o.is_empty())
        })
}

/// The model that wrote `reply` to the prompt `prompt_id`, once the
/// transcript has it as its latest words. Claude Code runs `Stop` before
/// that write is always on disk, so this waits a little for it — reading
/// the tail again only once the transcript has grown.
fn turn_reply_model(path: &Path, reply: &str, prompt_id: Option<&str>) -> Option<String> {
    let deadline = std::time::Instant::now() + TRANSCRIPT_CATCH_UP;
    let mut read = None;
    loop {
        if let Some(model) =
            transcript_tail(path, &mut read).and_then(|t| reply_model_in(&t, reply, prompt_id))
        {
            return Some(model);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(TRANSCRIPT_POLL);
    }
}

/// The transcript's last [`TRANSCRIPT_TAIL`] bytes, unless it is still the
/// length `read` last saw — then nothing new is in it.
fn transcript_tail(path: &Path, read: &mut Option<u64>) -> Option<String> {
    use std::io::{Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if read.replace(len) == Some(len) {
        return None;
    }
    file.seek(SeekFrom::Start(len.saturating_sub(TRANSCRIPT_TAIL)))
        .ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    Some(String::from_utf8_lossy(&tail).into_owned())
}

/// The model of the transcript's latest main-thread words, when those words
/// are `reply` and come after the prompt `prompt_id` names — the same words
/// can close an earlier turn too. Subagents' entries are skipped — they may
/// run on a model of their own — and so are the notices Claude Code writes
/// as replies.
fn reply_model_in(jsonl: &str, reply: &str, prompt_id: Option<&str>) -> Option<String> {
    let mut words = None;
    let mut prompted = prompt_id.is_none();
    for line in jsonl.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let kind = entry.get("type").and_then(|t| t.as_str());
        if kind == Some("user") {
            if prompt_id.is_some() && entry.get("promptId").and_then(|p| p.as_str()) == prompt_id {
                prompted = true;
                words = None;
            }
            continue;
        }
        if kind != Some("assistant")
            || entry.get("isSidechain").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let model = message.get("model").and_then(|m| m.as_str());
        let text: String = message
            .get("content")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect();
        if let Some(model) = model.filter(|m| *m != "<synthetic>")
            && !text.trim().is_empty()
        {
            words = Some((model.to_string(), text));
        }
    }
    let (model, text) = words.filter(|_| prompted)?;
    (text.trim() == reply.trim()).then_some(model)
}

/// How much of an agent's message rides back to the terminal. It only ever
/// fills a status line, and every byte of the sequence is a byte another
/// writer on the same tty can cut in on.
const MESSAGE_MAX: usize = 200;

#[cfg(unix)]
fn write_to_controlling_tty(bytes: &[u8]) -> bool {
    if write_dev(std::path::Path::new("/dev/tty"), bytes) {
        return true;
    }
    if let Some(dev) = ancestor_tty_device() {
        return write_dev(&dev, bytes);
    }
    false
}

/// Write `bytes` to the terminal device at `path`.
///
/// The device is opened without waiting. A blocking open of a terminal whose
/// other end has gone — the pane closed while the agent was still running its
/// session-end hook — waits for a carrier that never comes, and on macOS it
/// waits holding the lock every lookup under `/dev` needs: the hook hangs, the
/// agent it belongs to cannot finish exiting, and every new terminal, `ps`
/// and `tty` on the machine hangs behind them. Once open, the device goes back
/// to blocking writes, so a full output queue delays the sequence rather than
/// cutting it short; a terminal with no other end fails the write instead.
#[cfg(unix)]
fn write_dev(path: &std::path::Path, bytes: &[u8]) -> bool {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
    else {
        return false;
    };
    let fd = tty.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return false;
    }
    tty.write_all(bytes).and_then(|_| tty.flush()).is_ok()
}

#[cfg(unix)]
fn ancestor_tty_device() -> Option<std::path::PathBuf> {
    use std::process::Command;
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..8 {
        if pid <= 1 {
            break;
        }
        let out = Command::new("ps")
            .args(["-o", "tty=", "-o", "ppid=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let line = String::from_utf8_lossy(&out.stdout);
        let mut fields = line.split_whitespace();
        let tty = fields.next().unwrap_or("");
        let ppid: i32 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(1);
        if !tty.is_empty() && tty != "??" && tty != "?" {
            return Some(std::path::PathBuf::from(format!("/dev/{tty}")));
        }
        pid = ppid;
    }
    None
}

#[cfg(not(unix))]
fn write_to_controlling_tty(bytes: &[u8]) -> bool {
    let procs = crate::daemon::winproc::snapshot();
    let ancestors = ancestor_pids(&procs);

    let name_of = |pid: u32| {
        procs
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.name.to_ascii_lowercase())
    };
    let shell = ancestors.iter().copied().find(|&pid| {
        procs
            .iter()
            .find(|p| p.pid == pid)
            .and_then(|p| name_of(p.parent))
            .is_some_and(|n| is_tty7_host_exe(&n))
    });

    if let Some(pid) = shell {
        if attach_and_write(pid, bytes) {
            return true;
        }
    }

    let mut any = false;
    for pid in ancestors {
        any |= attach_and_write(pid, bytes);
    }
    any
}

#[cfg(any(not(unix), test))]
fn is_tty7_host_exe(name: &str) -> bool {
    matches!(name, "tty7-app.exe" | "tty7-server.exe" | "tty7.exe")
}

#[cfg(not(unix))]
fn attach_and_write(pid: u32, bytes: &[u8]) -> bool {
    use windows_sys::Win32::System::Console::{AttachConsole, FreeConsole};
    unsafe {
        FreeConsole();
        if AttachConsole(pid) == 0 {
            return false;
        }
    }
    let ok = write_conout(bytes);
    unsafe {
        FreeConsole();
    }
    ok
}

#[cfg(not(unix))]
fn write_conout(bytes: &[u8]) -> bool {
    use std::io::Write as _;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONOUT$")
    {
        Ok(mut out) => out.write_all(bytes).and_then(|_| out.flush()).is_ok(),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn ancestor_pids(procs: &[crate::daemon::winproc::Proc]) -> Vec<u32> {
    let parent_of = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| p.parent);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cur = std::process::id();
    seen.insert(cur);
    for _ in 0..16 {
        match parent_of(cur) {
            Some(parent) if parent != 0 && seen.insert(parent) => {
                out.push(parent);
                cur = parent;
            }
            _ => break,
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum HookAgent {
    Claude,
    Codex,
    TraeCode,
    Copilot,
    OpenCode,
    Pi,
    Grok,
    OhMyPi,
    Gemini,
    Droid,
    Qwen,
    Goose,
    Kimi,
    QoderCLI,
    Crush,
    CodeBuddy,
    Cursor,
    PrimeAgent,
    Antigravity,
    QoderCLICn,
    Empryo,
    Jcode,
    Muse,
}

impl HookAgent {
    pub const ALL: [HookAgent; 23] = [
        HookAgent::Claude,
        HookAgent::Codex,
        HookAgent::TraeCode,
        HookAgent::Copilot,
        HookAgent::OpenCode,
        HookAgent::Pi,
        HookAgent::Grok,
        HookAgent::OhMyPi,
        HookAgent::Gemini,
        HookAgent::Droid,
        HookAgent::Qwen,
        HookAgent::Goose,
        HookAgent::Kimi,
        HookAgent::QoderCLI,
        HookAgent::QoderCLICn,
        HookAgent::Crush,
        HookAgent::CodeBuddy,
        HookAgent::Cursor,
        HookAgent::PrimeAgent,
        HookAgent::Antigravity,
        HookAgent::Empryo,
        HookAgent::Jcode,
        HookAgent::Muse,
    ];

    /// The hooks behind a detected agent process, if it has any.
    ///
    /// Process detection knows far more agents than hooks do — the ones with no
    /// arm here report status some other way, or not at all. The match is
    /// exhaustive on purpose: a newly detected agent has to say which it is.
    pub fn of_detected(agent: CLIAgent) -> Option<HookAgent> {
        match agent {
            CLIAgent::Claude => Some(HookAgent::Claude),
            CLIAgent::Codex => Some(HookAgent::Codex),
            CLIAgent::TraeCode => Some(HookAgent::TraeCode),
            CLIAgent::Copilot => Some(HookAgent::Copilot),
            CLIAgent::OpenCode => Some(HookAgent::OpenCode),
            CLIAgent::Pi => Some(HookAgent::Pi),
            CLIAgent::Grok => Some(HookAgent::Grok),
            CLIAgent::OhMyPi => Some(HookAgent::OhMyPi),
            CLIAgent::PrimeAgent => Some(HookAgent::PrimeAgent),
            CLIAgent::Antigravity => Some(HookAgent::Antigravity),
            CLIAgent::Empryo => Some(HookAgent::Empryo),
            CLIAgent::Jcode => Some(HookAgent::Jcode),
            CLIAgent::Muse => Some(HookAgent::Muse),
            CLIAgent::Gemini => Some(HookAgent::Gemini),
            CLIAgent::Droid => Some(HookAgent::Droid),
            CLIAgent::Qwen => Some(HookAgent::Qwen),
            CLIAgent::Goose => Some(HookAgent::Goose),
            CLIAgent::Kimi => Some(HookAgent::Kimi),
            CLIAgent::QoderCLI => Some(HookAgent::QoderCLI),
            CLIAgent::QoderCLICn => Some(HookAgent::QoderCLICn),
            CLIAgent::Crush => Some(HookAgent::Crush),
            CLIAgent::CodeBuddy => Some(HookAgent::CodeBuddy),
            CLIAgent::Cursor => Some(HookAgent::Cursor),
            CLIAgent::Aider
            | CLIAgent::Amp
            | CLIAgent::Auggie
            | CLIAgent::Hermes
            | CLIAgent::Vibe => None,
        }
    }

    /// The events this agent's hooks merge into a shared JSON config, if that
    /// is how it takes them. `None` means the agent owns a generated file
    /// instead — see [`owned_file_content`].
    fn hook_map_events(self) -> Option<&'static [(&'static str, &'static str)]> {
        match self {
            HookAgent::Claude => Some(CLAUDE_HOOK_EVENTS),
            HookAgent::Codex => Some(CODEX_HOOK_EVENTS),
            HookAgent::TraeCode => Some(TRAE_CODE_HOOK_EVENTS),
            HookAgent::Gemini => Some(GEMINI_HOOK_EVENTS),
            HookAgent::Droid => Some(DROID_HOOK_EVENTS),
            HookAgent::Qwen => Some(QWEN_HOOK_EVENTS),
            HookAgent::QoderCLI | HookAgent::QoderCLICn => Some(QODER_HOOK_EVENTS),
            HookAgent::Empryo => Some(EMPRYO_HOOK_EVENTS),
            HookAgent::Jcode => Some(JCODE_HOOK_EVENTS),
            HookAgent::Crush => Some(CRUSH_HOOK_EVENTS),
            HookAgent::CodeBuddy => Some(CODEBUDDY_HOOK_EVENTS),
            HookAgent::Cursor => Some(CURSOR_HOOK_EVENTS),
            HookAgent::Copilot
            | HookAgent::OpenCode
            | HookAgent::Pi
            | HookAgent::Grok
            | HookAgent::OhMyPi
            | HookAgent::PrimeAgent
            | HookAgent::Antigravity
            | HookAgent::Goose
            | HookAgent::Kimi
            | HookAgent::Muse => None,
        }
    }

    /// The events this agent's hooks merge into a shared TOML config, if that
    /// is how it takes them — the third strategy, for the agents whose hooks
    /// live as `[[hooks]]` entries in a config file the user also hand-edits.
    fn toml_hook_events(self) -> Option<&'static [(&'static str, &'static str)]> {
        match self {
            HookAgent::Kimi => Some(KIMI_HOOK_EVENTS),
            _ => None,
        }
    }

    /// Whether this agent's hook-map entries carry `command` and `matcher` at
    /// the top level rather than nesting a `hooks` array of `{type, command}`
    /// objects inside the matcher. Claude's shape is the latter; Crush flattened
    /// it, and still calls itself Claude-Code-compatible on the wire. Cursor's
    /// `hooks.json` was flat from the start.
    fn flat_hook_map(self) -> bool {
        matches!(self, HookAgent::Crush | HookAgent::Cursor)
    }

    /// The `name` tty7's hook-map entries carry, for an agent that shows one.
    /// Gemini CLI prints `Executing Hook: <name>` above its input while a hook
    /// runs, and falls back to the whole command — the quoted path of the
    /// tty7 binary and its arguments — for a hook without a name.
    fn hook_entry_name(self) -> Option<&'static str> {
        match self {
            HookAgent::Gemini => Some("tty7"),
            _ => None,
        }
    }

    /// The schema version a hook map has to declare at its root, if the agent
    /// demands one. Cursor ignores a `hooks.json` without `"version": 1`, so a
    /// file tty7 creates — or finds without one — gets it; one the user already
    /// versioned is left alone.
    fn hook_map_version(self) -> Option<u64> {
        match self {
            HookAgent::Cursor => Some(1),
            _ => None,
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            HookAgent::Claude => "claude",
            HookAgent::Codex => "codex",
            HookAgent::TraeCode => "traecli",
            HookAgent::Copilot => "copilot",
            HookAgent::OpenCode => "opencode",
            HookAgent::Pi => "pi",
            HookAgent::Grok => "grok",
            HookAgent::OhMyPi => "omp",
            HookAgent::PrimeAgent => "prime-agent",
            HookAgent::Antigravity => "antigravity",
            HookAgent::Empryo => "empryo",
            HookAgent::Jcode => "jcode",
            HookAgent::Muse => "muse",
            HookAgent::Gemini => "gemini",
            HookAgent::Droid => "droid",
            HookAgent::Qwen => "qwen",
            HookAgent::Goose => "goose",
            HookAgent::Kimi => "kimi",
            HookAgent::QoderCLI => "qodercli",
            HookAgent::Crush => "crush",
            HookAgent::CodeBuddy => "codebuddy",
            HookAgent::Cursor => "cursor",
            HookAgent::QoderCLICn => "qoderclicn",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            HookAgent::Claude => "Claude Code",
            HookAgent::Codex => "Codex",
            HookAgent::TraeCode => "TraeCode",
            HookAgent::Copilot => "Copilot CLI",
            HookAgent::OpenCode => "OpenCode",
            HookAgent::Pi => "Pi",
            HookAgent::Grok => "Grok Build",
            HookAgent::OhMyPi => "Oh My Pi",
            HookAgent::PrimeAgent => "Prime Agent",
            HookAgent::Antigravity => "Antigravity",
            HookAgent::Empryo => "Empryo",
            HookAgent::Jcode => "jcode",
            HookAgent::Muse => "Muse Code",
            HookAgent::Gemini => "Gemini",
            HookAgent::Droid => "Droid",
            HookAgent::Qwen => "Qwen Code",
            HookAgent::Goose => "Goose",
            HookAgent::Kimi => "Kimi Code",
            HookAgent::QoderCLI => "Qoder CLI",
            HookAgent::Crush => "Crush",
            HookAgent::CodeBuddy => "CodeBuddy",
            HookAgent::Cursor => "Cursor CLI",
            HookAgent::QoderCLICn => "Qoder CN CLI",
        }
    }

    pub fn target_display(self, target: &HookTarget) -> String {
        target.abbreviate_home(&self.target_path(target))
    }

    fn target_path(self, target: &HookTarget) -> PathBuf {
        match self {
            HookAgent::Claude => target.claude_settings_path(),
            HookAgent::Codex => target.codex_hooks_path(),
            HookAgent::TraeCode => target.traecli_hooks_path(),
            HookAgent::Copilot => target.under_home(&[".copilot", "hooks", OWNED_FILE_STEM_JSON]),
            HookAgent::OpenCode => target.under(
                &target.xdg_config_dir(),
                &["opencode", "plugins", OWNED_FILE_STEM_JS],
            ),
            HookAgent::Pi => target.under_home(&[".pi", "agent", "extensions", "tty7", "index.ts"]),
            HookAgent::PrimeAgent => {
                target.under_home(&[".prime", "agent", "extensions", "tty7", "index.ts"])
            }
            HookAgent::Antigravity => target.under_home(&[".gemini", "config", "hooks.json"]),
            HookAgent::Empryo => target.under_home(&[".empryo", "hooks.json"]),
            HookAgent::Jcode => target.jcode_config_path(),
            HookAgent::Muse => target.under_home(&[
                ".local",
                "share",
                "tty7",
                "agent-hooks",
                "muse",
                ".muse-plugin",
                "plugin.json",
            ]),
            HookAgent::Grok => target.under_home(&[".grok", "hooks", OWNED_FILE_STEM_JSON]),
            HookAgent::OhMyPi => {
                target.under_home(&[".omp", "agent", "extensions", "tty7", "index.ts"])
            }
            HookAgent::Gemini => target.gemini_settings_path(),
            HookAgent::Droid => target.under_home(&[".factory", "settings.json"]),
            HookAgent::Qwen => target.under_home(&[".qwen", "settings.json"]),
            // The Open Plugins layout, which Goose implements rather than
            // inventing its own: any `.agents/plugins/<name>/hooks/hooks.json`
            // is picked up at startup.
            HookAgent::Goose => {
                target.under_home(&[".agents", "plugins", "tty7", "hooks", "hooks.json"])
            }
            HookAgent::Kimi => target.kimi_config_path(),
            HookAgent::QoderCLI => target.qoder_settings_path(),
            HookAgent::QoderCLICn => target.qoder_cn_settings_path(),
            HookAgent::Crush => target.crush_settings_path(),
            HookAgent::CodeBuddy => target.codebuddy_settings_path(),
            // The user-level file; Cursor merges it under any project one.
            HookAgent::Cursor => target.under_home(&[".cursor", "hooks.json"]),
        }
    }

    fn marker(self) -> String {
        format!("agent-hook {}", self.slug())
    }
}

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

pub struct HookTarget<'a> {
    host: &'a dyn Host,
    home: PathBuf,
    exe: PathBuf,
}

impl<'a> HookTarget<'a> {
    pub fn local(host: &'a dyn Host) -> Option<HookTarget<'a>> {
        Self::local_for_exe(host, std::env::current_exe().ok()?)
    }

    /// Build a local target for a known tty7 hook runner.
    ///
    /// Most callers use [`Self::local`]. The standalone CLI is the exception:
    /// it diagnoses hooks but never executes them, so it supplies the
    /// `tty7-app` it would launch instead of comparing configs to `tty7`.
    pub fn local_for_exe(host: &'a dyn Host, exe: PathBuf) -> Option<HookTarget<'a>> {
        Some(HookTarget {
            host,
            home: home_dir()?,
            exe,
        })
    }

    pub fn remote(host: &'a dyn Host, home: PathBuf) -> HookTarget<'a> {
        use crate::daemon::install::asset;
        let dialect = crate::daemon::install::RemoteProtocol::of_this_build();
        let home_str = home.to_string_lossy();
        // A Windows server reports its home natively (`C:\Users\me`), and the
        // hook command runs there, so the binary is named the way that
        // machine's installer put it — and spelled natively again.
        let binary = match asset::sftp_path_from_windows(&home_str) {
            Some(sftp_home) => {
                let installed = asset::remote_paths_on(
                    asset::RemotePlatform::Windows,
                    &sftp_home,
                    dialect.control,
                    dialect.protocol,
                )
                .binary;
                asset::windows_native_path(&installed).unwrap_or(installed)
            }
            None => asset::remote_paths(&home_str, dialect.control, dialect.protocol).binary,
        };
        HookTarget {
            host,
            home,
            exe: PathBuf::from(binary),
        }
    }

    fn is_local(&self) -> bool {
        self.host.id().is_local()
    }

    fn under(&self, base: &Path, parts: &[&str]) -> PathBuf {
        let mut p = base.to_path_buf();
        for part in parts {
            p = self.host.join(&p, part);
        }
        p
    }

    fn under_home(&self, parts: &[&str]) -> PathBuf {
        self.under(&self.home, parts)
    }

    fn claude_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("settings.json");
        }
        self.under_home(&[".claude", "settings.json"])
    }

    /// Codex keeps its whole home, `hooks.json` included, in `CODEX_HOME`
    /// when that is set. Local-only, like the other overrides.
    fn codex_hooks_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("hooks.json");
        }
        self.under_home(&[".codex", "hooks.json"])
    }

    /// Gemini CLI roots its user-level `.gemini` directory, settings included,
    /// at `GEMINI_CLI_HOME` in place of the user's home when that is set.
    /// Local-only, like the other overrides.
    fn gemini_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("GEMINI_CLI_HOME").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join(".gemini").join("settings.json");
        }
        self.under_home(&[".gemini", "settings.json"])
    }

    fn xdg_config_dir(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir);
        }
        self.under_home(&[".config"])
    }

    fn jcode_config_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("JCODE_HOME").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("config.toml");
        }
        self.under_home(&[".jcode", "config.toml"])
    }

    fn kimi_config_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("KIMI_CODE_HOME").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("config.toml");
        }
        self.under_home(&[".kimi-code", "config.toml"])
    }

    fn qoder_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("QODER_CONFIG_DIR").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("settings.json");
        }
        self.under_home(&[".qoder", "settings.json"])
    }

    /// The China build keeps its settings in `~/.qoder-cn`. It resolves the
    /// directory the same way the global build does, under a `-cn` name:
    /// `QODERCN_CONFIG_DIR` wins, otherwise the home falls back through
    /// `QODERCN_CLI_HOME` and `GEMINI_CLI_HOME` before the user's own, with
    /// `.qoder-cn` as the directory name. Only the first is honoured here —
    /// local-only, like every other override, so a local env var must not
    /// redirect a remote machine's hooks.
    fn qoder_cn_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("QODERCN_CONFIG_DIR").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("settings.json");
        }
        self.under_home(&[".qoder-cn", "settings.json"])
    }

    /// The global `crush.json`. Crush resolves it through `CRUSH_GLOBAL_CONFIG`
    /// when set, otherwise `$XDG_CONFIG_HOME/crush/crush.json` (and `~/.config`
    /// when that is unset) — which is exactly what [`Self::xdg_config_dir`]
    /// answers. The override is local-only: a local env var must not redirect a
    /// remote machine's hooks.
    fn crush_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("CRUSH_GLOBAL_CONFIG").filter(|d| !d.is_empty())
        {
            return PathBuf::from(dir).join("crush.json");
        }
        self.under(&self.xdg_config_dir(), &["crush", "crush.json"])
    }

    /// CodeBuddy moves its whole home, `settings.json` included, to
    /// `CODEBUDDY_CONFIG_DIR` when that is set and not blank. Local-only, like
    /// the other overrides.
    fn codebuddy_settings_path(&self) -> PathBuf {
        if self.is_local()
            && let Some(dir) = std::env::var_os("CODEBUDDY_CONFIG_DIR")
                .filter(|d| !d.to_string_lossy().trim().is_empty())
        {
            return PathBuf::from(dir).join("settings.json");
        }
        self.under_home(&[".codebuddy", "settings.json"])
    }

    fn traecli_hooks_path(&self) -> PathBuf {
        if self.is_local() {
            if let Some(dir) = std::env::var_os("TRAECLI_HOME").filter(|d| !d.is_empty()) {
                return PathBuf::from(dir).join("hooks.json");
            }
            if let Some(dir) = std::env::var_os("TRAE_HOME").filter(|d| !d.is_empty()) {
                return PathBuf::from(dir).join("cli").join("hooks.json");
            }
        }
        self.under_home(&[".trae", "cli", "hooks.json"])
    }

    fn hook_command(&self, agent: HookAgent, event: &str) -> String {
        if let Some(exe) = self.hook_command_exe() {
            return format!("{exe} agent-hook {} {event}", agent.slug());
        }
        format!(
            "\"{}\" agent-hook {} {event}",
            self.exe.display(),
            agent.slug()
        )
    }

    /// A shell-safe executable path for generated hook commands.
    ///
    /// On Windows, Codex runs hook commands through the session's shell, which
    /// is frequently PowerShell. `pwsh -Command` drops the quotes around a
    /// path containing spaces, so the usual `"C:\Program Files\..."` form is
    /// parsed as `C:\Program` and fails — and even a quoted path without
    /// spaces is a syntax error in PowerShell (invoking a quoted path requires
    /// the `&` call operator). When the executable resolves by its bare file
    /// name from PATH, we can emit the name without any quoting, which every
    /// shell (`cmd.exe`, PowerShell, bash) executes correctly.
    ///
    /// Returns `None` when the executable is not resolvable by name from PATH,
    /// or when the first PATH match is a different binary; callers then fall
    /// back to the quoted full path.
    fn hook_command_exe(&self) -> Option<String> {
        #[cfg(windows)]
        if self.is_local() {
            if let Some(name) = path_resolvable_name(&self.exe) {
                return Some(name);
            }
        }
        None
    }

    fn read(&self, p: &Path) -> io::Result<String> {
        let bytes = self.host.read_file(p, MAX_CONFIG_BYTES)?;
        String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn write(&self, p: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        if let Some(parent) = p.parent() {
            self.host.create_dir(parent, true)?;
        }
        if self.is_local() {
            crate::core::config::write_atomic(p, bytes)?;
        } else {
            self.host.write_file(p, bytes)?;
        }
        Ok(())
    }

    fn abbreviate_home(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HooksState {
    NotInstalled,
    Installed,
    Outdated,
}

pub fn hooks_state(target: &HookTarget, agent: HookAgent) -> HooksState {
    let path = agent.target_path(target);
    if agent == HookAgent::Muse {
        return muse_hooks_state(target);
    }
    if agent == HookAgent::Antigravity {
        return named_hook_set_state(target, &path, &antigravity_hook_set(target));
    }
    if agent == HookAgent::Jcode {
        return jcode_hooks_state(target, &path);
    }
    if let Some(events) = agent.toml_hook_events() {
        return toml_hooks_state(target, &path, agent, events);
    }
    if let Some(events) = agent.hook_map_events() {
        return hook_map_state(target, &path, agent, events);
    }
    let Some(expected) = owned_file_content(target, agent) else {
        return HooksState::NotInstalled;
    };
    owned_file_state(target, &path, &expected, &agent.marker())
}

/// What an install or uninstall actually did.
///
/// These land in a note the user reads in Settings, and this crate cannot
/// reach `src/ui/i18n`, which owns every user-visible string. Returning a
/// sentence from here meant a Chinese or Japanese UI reported "Installed" in
/// English; returning the outcome lets the caller word it in the user's
/// language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Installed,
    /// Installed on a remote, where `codex features enable hooks` still has to
    /// be run once by hand.
    InstalledEnableCodexThere,
    /// Bundle prepared on a remote; its own Muse CLI must install and approve it.
    MuseInstallManually(String),
    /// Installed, but running `codex features enable hooks` here failed.
    InstalledCodexEnableFailed(String),
    Removed,
    /// The agent has no config file at all.
    NothingInstalled,
    /// The config is there, but holds no tty7 hooks.
    NoTty7Hooks,
}

pub fn install_hooks(target: &HookTarget, agent: HookAgent) -> anyhow::Result<HookOutcome> {
    let path = agent.target_path(target);
    if agent == HookAgent::Muse {
        return muse_hooks_install(target, &path);
    }
    if agent == HookAgent::Antigravity {
        named_hook_set_install(target, &path, antigravity_hook_set(target))?;
        return Ok(HookOutcome::Installed);
    }
    if agent == HookAgent::Jcode {
        jcode_hooks_install(target, &path)?;
        return Ok(HookOutcome::Installed);
    }
    if let Some(events) = agent.toml_hook_events() {
        toml_hooks_install(target, &path, agent, events)?;
        return Ok(HookOutcome::Installed);
    }
    if let Some(events) = agent.hook_map_events() {
        hook_map_install(target, &path, agent, events)?;
        if agent != HookAgent::Codex {
            return Ok(HookOutcome::Installed);
        }
        if !target.is_local() {
            return Ok(HookOutcome::InstalledEnableCodexThere);
        }
        return Ok(match enable_codex_hooks_feature() {
            Ok(()) => HookOutcome::Installed,
            Err(e) => HookOutcome::InstalledCodexEnableFailed(e.to_string()),
        });
    }
    let content = owned_file_content(target, agent)
        .ok_or_else(|| anyhow::anyhow!("{agent:?} has no owned file"))?;
    owned_file_install(target, &path, &content, &agent.marker())?;
    Ok(HookOutcome::Installed)
}

pub fn uninstall_hooks(target: &HookTarget, agent: HookAgent) -> anyhow::Result<HookOutcome> {
    let path = agent.target_path(target);
    if agent == HookAgent::Muse {
        return muse_hooks_uninstall(target, &path);
    }
    if agent == HookAgent::Antigravity {
        return named_hook_set_uninstall(target, &path);
    }
    if agent == HookAgent::Jcode {
        return jcode_hooks_uninstall(target, &path);
    }
    if agent.toml_hook_events().is_some() {
        return toml_hooks_uninstall(target, &path, agent);
    }
    match agent.hook_map_events() {
        Some(_) => hook_map_uninstall(target, &path, agent),
        None => owned_file_uninstall(target, &path, &agent.marker()),
    }
}

pub fn refresh_hooks(target: &HookTarget) -> usize {
    let mut refreshed = 0;
    for agent in HookAgent::ALL {
        if hooks_state(target, agent) != HooksState::Outdated {
            continue;
        }
        match install_hooks(target, agent) {
            Ok(summary) => {
                refreshed += 1;
                log::info!(
                    "refreshed stale {} hooks at {}: {summary:?}",
                    agent.display_name(),
                    agent.target_display(target)
                );
            }
            Err(e) => log::warn!(
                "could not refresh stale {} hooks: {e}",
                agent.display_name()
            ),
        }
    }
    refreshed
}

pub fn refresh_remote_hooks(host: &dyn Host, home: PathBuf) -> usize {
    if home_dir().is_some_and(|ours| ours == home) {
        return 0;
    }
    refresh_hooks(&HookTarget::remote(host, home))
}

pub fn refresh_hooks_at_launch() -> usize {
    if cfg!(debug_assertions) {
        return 0;
    }
    let host = crate::host::local::LocalHost::new();
    let Some(target) = HookTarget::local(&*host) else {
        return 0;
    };
    refresh_hooks(&target)
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
    #[cfg(not(unix))]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
}

const OWNED_FILE_STEM_JSON: &str = "tty7.json";
const OWNED_FILE_STEM_JS: &str = "tty7.js";

/// `PermissionRequest` fires the moment the permission dialog opens; the
/// `Notification` that also reports it can trail by seconds, and stays as the
/// fallback for older Claude builds that do not know the event. A hook that
/// prints nothing leaves the decision to the dialog. `PreToolUse` says which
/// calls there are, and is the only sign of an `AskUserQuestion` (see
/// [`QUESTION_TOOLS`]). A call that is refused has no end of its own: of a
/// subagent's only `PostToolBatch` tells, and of the main agent's `Interrupt`,
/// which is also all there is of a turn that a key ended.
const CLAUDE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PreToolUse", "tool-start"),
    ("Notification", "notification"),
    ("PostToolUse", "tool-complete"),
    ("PostToolUseFailure", TOOL_FAILED),
    ("PostToolBatch", "tool-batch-end"),
    ("Interrupt", INTERRUPTED),
    ("SubagentStart", "subagent-start"),
    ("SubagentStop", "subagent-stop"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Codex's `PermissionRequest` answered with no output falls through to its
/// own approval prompt, so it reports the wait without deciding anything.
/// `PostToolUse` is what takes the pane off waiting once the approved tool has
/// run, and `PreToolUse` catches `request_user_input` (see
/// [`QUESTION_TOOLS`]), which Codex runs without asking for approval.
const CODEX_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PreToolUse", "tool-start"),
    ("PostToolUse", "tool-complete"),
    ("SubagentStart", "subagent-start"),
    ("SubagentStop", "subagent-stop"),
    ("Stop", "stop"),
];

const TRAE_CODE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Gemini names the turn boundaries after the agent rather than the user, and
/// omitting `matcher` matches everything (`hookPlanner.ts`, `!entry.matcher`),
/// so the bare entries [`hook_map_install`] already writes are enough.
const GEMINI_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("BeforeAgent", "prompt-submit"),
    ("Notification", "notification"),
    ("AfterTool", "tool-complete"),
    ("AfterAgent", "stop"),
    ("SessionEnd", "session-end"),
];

/// Empryo uses Claude-compatible lifecycle hooks in ~/.empryo/hooks.json.
const EMPRYO_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

const DROID_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("Notification", "notification"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// Qwen is the only agent here with a first-class permission event, so it needs
/// none of the notification sniffing in [`effective_event`] — and it gets no
/// `Notification` hook at all, which would only muddy a status the dedicated
/// event already reports precisely.
const QWEN_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

/// jcode's lifecycle keys under `[hooks]` in its `config.toml`, each holding
/// one command or an ordered list of them. jcode runs these as detached
/// observers and describes the event in `JCODE_HOOK_*` environment variables
/// rather than on stdin — see [`hook_payload`].
const JCODE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("turn_start", "prompt-submit"),
    ("turn_end", "stop"),
    ("session_start", "session-start"),
    ("session_end", "session-end"),
    ("post_tool", "tool-complete"),
];

/// Kimi Code's hooks live as `[[hooks]]` entries in its main `config.toml` —
/// the same file that holds the user's providers and models — so they go
/// through the TOML merge strategy rather than a JSON map or an owned file.
/// Like Qwen it has a first-class permission event, so it needs no
/// `Notification` hook and none of the sniffing in [`effective_event`].
///
/// `Stop` alone does not cover every way a turn ends here: Kimi's own event
/// reference says `Stop` "does not fire on interrupts, so this event fires
/// instead" of `Interrupt`, and a turn that dies on an error reports
/// `StopFailure`. Without those two an <kbd>Esc</kbd> or a failed turn would
/// leave the pane on "working" forever and `tty7 wait` would only ever time
/// out, so both report the same end-of-turn as `Stop` does. All three are
/// observation-only events, and a doubled `stop` is idempotent.
const KIMI_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("Interrupt", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

const GROK_HOOK_TIMEOUT_SECS: u32 = 10;

const GROK_HOOK_EVENTS: &[(&str, &str, Option<&str>)] = &[
    ("SessionStart", "session-start", None),
    ("UserPromptSubmit", "prompt-submit", None),
    ("Notification", "notification", Some("elicitation_dialog")),
    ("PostToolUse", "tool-complete", None),
    ("Stop", "stop", None),
    ("SessionEnd", "session-end", None),
];

const QODER_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    // An authorized MCP tool can still pause for user input mid-call.
    ("Elicitation", "question-asked"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

/// CodeBuddy's hooks are Claude Code's, file layout and event names alike, but
/// like Qoder it has a first-class `PermissionRequest`, so it takes Qoder's
/// table rather than Claude's `Notification` sniffing. A turn that dies on an
/// API error reports `StopFailure` instead of `Stop`; without it the pane
/// would stay on working.
const CODEBUDDY_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PermissionRequest", "permission-request"),
    // An authorized MCP tool can still pause for user input mid-call.
    ("Elicitation", "question-asked"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("StopFailure", "stop"),
    ("SessionEnd", "session-end"),
];

/// Crush currently fires exactly one hook, `PreToolUse`, before every
/// top-level tool call and before its permission check. Its payload still
/// carries `session_id` and `cwd`, which is what resume needs.
///
/// It maps to `tool-complete`, not `prompt-submit`: with no `Stop` to follow,
/// a turn started here would never end, and a pane stuck on working asks
/// before every close and holds the tray and `tty7 wait` on a turn long over.
/// `tool-complete` records the session and bumps the activity counter while
/// leaving the status alone. When Crush ships `UserPromptSubmit`/`Stop` and
/// friends, they slot in here.
const CRUSH_HOOK_EVENTS: &[(&str, &str)] = &[("PreToolUse", "tool-complete")];

/// Cursor's `hooks.json` events, camel-cased and flat (see
/// [`HookAgent::flat_hook_map`]). The payloads name the session
/// `conversation_id`, which [`build_hook_sequence`] reads as the session id.
///
/// The interactive `cursor-agent` TUI — what runs in a tty7 pane — fires the
/// editor's turn hooks: `beforeSubmitPrompt` opens a turn and `stop` closes
/// it, with a status of `completed`, `aborted` or `error`. `postToolUse` is
/// plain tool activity. Print mode (`cursor-agent -p`) sends neither
/// `beforeSubmitPrompt` nor `stop` (a known gap per Cursor staff, 2026-08),
/// so a `-p` run records its session but shows no status.
///
/// None of these are Cursor's permission hooks, which would block the agent
/// on the empty stdout `tty7 agent-hook` prints.
const CURSOR_HOOK_EVENTS: &[(&str, &str)] = &[
    ("sessionStart", "session-start"),
    ("beforeSubmitPrompt", "prompt-submit"),
    ("postToolUse", "tool-complete"),
    ("stop", "stop"),
    ("sessionEnd", "session-end"),
];

fn hook_map_state(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
    events: &[(&str, &str)],
) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HooksState::NotInstalled;
    };
    let marker = agent.marker();
    let (mut any, mut complete) = (false, true);
    // A file without the version Cursor demands is ignored by it, hooks and
    // all. Only a missing one counts: install never overwrites the user's.
    if agent.hook_map_version().is_some() && root.get("version").is_none() {
        complete = false;
    }
    for (hook_event, tty7_event) in events {
        let ours = root
            .get("hooks")
            .and_then(|h| h.get(hook_event))
            .and_then(|e| e.as_array())
            .and_then(|list| list.iter().find_map(|m| marker_hook(m, &marker)));
        match ours {
            Some(hook) => {
                any = true;
                let command = hook.get("command").and_then(|c| c.as_str());
                let name = hook.get("name").and_then(|n| n.as_str());
                if command != Some(target.hook_command(agent, tty7_event).as_str())
                    || name != agent.hook_entry_name()
                {
                    complete = false;
                }
            }
            None => complete = false,
        }
    }
    match (any, complete) {
        (false, _) => HooksState::NotInstalled,
        (true, true) => HooksState::Installed,
        (true, false) => HooksState::Outdated,
    }
}

fn hook_map_install(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
    events: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut root: serde_json::Value = match target.read(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid JSON ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if !root.is_object() {
        return Err(anyhow::anyhow!(
            "{} is not a JSON object; not touching it",
            path.display()
        ));
    }

    if let Some(version) = agent.hook_map_version() {
        root.as_object_mut()
            .unwrap()
            .entry("version")
            .or_insert_with(|| serde_json::json!(version));
    }

    let hooks = root
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        return Err(anyhow::anyhow!(
            "\"hooks\" in {} is not an object; not touching it",
            path.display()
        ));
    }

    let marker = agent.marker();
    for (hook_event, tty7_event) in events {
        let command = target.hook_command(agent, tty7_event);
        let entries = hooks
            .as_object_mut()
            .unwrap()
            .entry(*hook_event)
            .or_insert_with(|| serde_json::json!([]));
        let Some(list) = entries.as_array_mut() else {
            continue;
        };
        // It stays where it was: Codex knows a hook the user trusts by its place
        // in the list, and that goes for the hooks of others behind it too.
        let place = list
            .iter()
            .position(|matcher| marker_command(matcher, &marker).is_some());
        list.retain(|matcher| marker_command(matcher, &marker).is_none());
        let entry = if agent.flat_hook_map() {
            serde_json::json!({ "command": command })
        } else {
            let mut hook = serde_json::json!({ "type": "command", "command": command });
            if let Some(name) = agent.hook_entry_name() {
                hook["name"] = serde_json::Value::String(name.to_string());
            }
            serde_json::json!({ "hooks": [hook] })
        };
        list.insert(place.unwrap_or(list.len()), entry);
    }

    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

fn hook_map_uninstall(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NothingInstalled);
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut root: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({e}); not touching it",
            path.display()
        )
    })?;

    let marker = agent.marker();
    let mut removed = 0;
    if let Some(hooks) = root.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        for entries in hooks.values_mut() {
            if let Some(list) = entries.as_array_mut() {
                let before = list.len();
                list.retain(|matcher| marker_command(matcher, &marker).is_none());
                removed += before - list.len();
            }
        }
        hooks.retain(|_, entries| entries.as_array().is_none_or(|list| !list.is_empty()));
    }
    if removed == 0 {
        return Ok(HookOutcome::NoTty7Hooks);
    }
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())?;
    Ok(HookOutcome::Removed)
}

/// The tty7 command an entry in a hook map carries, if it is one of ours.
///
/// Two shapes reach here. Claude and its imitators nest it at
/// `entry.hooks[].command`; Crush lifts `command` to the entry itself, the
/// same level as its `matcher`. Both are one list under `hooks.<Event>`, so
/// the state reader, the installer and the uninstaller all stay shared.
fn marker_command<'a>(entry: &'a serde_json::Value, marker: &str) -> Option<&'a str> {
    marker_hook(entry, marker)?.get("command")?.as_str()
}

/// The object that holds tty7's command in an entry of a hook map — the
/// entry itself when it is flat, else the hook nested in it — so the state
/// reader can check the fields beside the command too.
fn marker_hook<'a>(entry: &'a serde_json::Value, marker: &str) -> Option<&'a serde_json::Value> {
    let ours = |h: &serde_json::Value| {
        h.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| c.contains(marker))
    };
    if ours(entry) {
        return Some(entry);
    }
    entry
        .get("hooks")
        .and_then(|h| h.as_array())?
        .iter()
        .find(|h| ours(h))
}

const MUSE_PLUGIN_ID: &str = "tty7-presence";
const MUSE_HOOK_EVENTS: &[(&str, &str, &str)] = &[
    ("session-start", "SessionStart", "session-start"),
    ("prompt-submit", "UserPromptSubmit", "prompt-submit"),
    (
        "permission-request",
        "PermissionRequest",
        "permission-request",
    ),
    ("tool-complete", "PostToolUse", "tool-complete"),
    ("stop", "Stop", "stop"),
    ("stop-failure", "StopFailure", "stop"),
    ("interrupt", "Interrupt", "stop"),
    ("session-end", "SessionEnd", "session-end"),
];

fn muse_plugin_manifest(target: &HookTarget) -> serde_json::Value {
    let hooks: Vec<_> = MUSE_HOOK_EVENTS
        .iter()
        .map(|(id, event, tty7_event)| {
            serde_json::json!({
                "id": id, "event": event,
                "command": [target.exe.to_string_lossy(), "agent-hook", "muse", tty7_event],
                "timeoutMs": 5000, "async": *event == "Interrupt",
            })
        })
        .collect();
    serde_json::json!({
        "schemaVersion": 1, "name": MUSE_PLUGIN_ID, "displayName": "tty7 presence",
        "version": "1.0.0", "description": "tty7 agent-hook muse presence",
        "compat": {"source": "native", "manifestDir": ".muse-plugin"},
        "capabilities": {"hooks": hooks},
    })
}

/// Muse's native CLI owns its cache and approval records; do not write those directly.
fn muse_cli(args: &[String]) -> anyhow::Result<serde_json::Value> {
    let mut cmd = std::process::Command::new("muse");
    cmd.env("MUSE_NO_AUTO_UPDATE", "1")
        .args(["plugins"])
        .args(args)
        .arg("--json");
    // Settings and `tty7 doctor` both wait on this; a Muse that hangs (a
    // login prompt, a stuck update check) must not take either down with it.
    let out = crate::core::proc::output_within(
        crate::core::proc::hide_console(&mut cmd),
        std::time::Duration::from_secs(30),
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "muse plugins {} failed ({}): {}",
            args.first().map(String::as_str).unwrap_or(""),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn muse_inspected_state(target: &HookTarget, inspected: &serde_json::Value) -> HooksState {
    if inspected["plugin"]["id"] != MUSE_PLUGIN_ID {
        return HooksState::NotInstalled;
    }
    let expected = muse_plugin_manifest(target);
    let complete = inspected["active"] == true
        && inspected["valid"] == true
        && expected["capabilities"]["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|hook| {
                let declared = inspected["plugin"]["capabilities"]["hooks"]
                    .as_array()
                    .is_some_and(|hooks| {
                        hooks.iter().any(|installed| {
                            installed["id"] == hook["id"]
                                && installed["event"] == hook["event"]
                                && installed["command"] == hook["command"]
                                && installed["async"] == hook["async"]
                        })
                    });
                let approved =
                    inspected["runtime_capabilities"]
                        .as_array()
                        .is_some_and(|entries| {
                            entries.iter().any(|entry| {
                                entry["candidate"]["kind"] == "hook"
                                    && entry["candidate"]["capability_id"] == hook["id"]
                                    && entry["status"] == "trusted_enabled"
                            })
                        });
                declared && approved
            });
    if complete {
        HooksState::Installed
    } else {
        HooksState::Outdated
    }
}

fn muse_hooks_state(target: &HookTarget) -> HooksState {
    // A source bundle alone is not an installed plugin. Host has no remote exec API.
    if !target.is_local() {
        return HooksState::NotInstalled;
    }
    muse_cli(&["inspect".into(), MUSE_PLUGIN_ID.into()])
        .map(|value| muse_inspected_state(target, &value))
        .unwrap_or(HooksState::NotInstalled)
}

fn muse_install_commands(bundle: &Path) -> String {
    format!(
        "muse plugins install \"{}\" --scope user && muse plugins approve {MUSE_PLUGIN_ID} && muse plugins enable {MUSE_PLUGIN_ID}",
        bundle.display()
    )
}

fn muse_install_with(
    target: &HookTarget,
    path: &Path,
    mut run: impl FnMut(&[String]) -> anyhow::Result<serde_json::Value>,
) -> anyhow::Result<HookOutcome> {
    let bundle = path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| anyhow::anyhow!("invalid Muse bundle path"))?;
    let content = serde_json::to_string_pretty(&muse_plugin_manifest(target))?;
    owned_file_install(target, path, &content, &HookAgent::Muse.marker())?;
    if !target.is_local() {
        return Ok(HookOutcome::MuseInstallManually(muse_install_commands(
            bundle,
        )));
    }
    run(&[
        "install".into(),
        bundle.to_string_lossy().into_owned(),
        "--scope".into(),
        "user".into(),
    ])?;
    run(&["approve".into(), MUSE_PLUGIN_ID.into()])?;
    run(&["enable".into(), MUSE_PLUGIN_ID.into()])?;
    let inspected = run(&["inspect".into(), MUSE_PLUGIN_ID.into()])?;
    if muse_inspected_state(target, &inspected) != HooksState::Installed {
        anyhow::bail!("Muse plugin was not activated; inspect {MUSE_PLUGIN_ID} before retrying");
    }
    Ok(HookOutcome::Installed)
}

fn muse_hooks_install(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    muse_install_with(target, path, muse_cli)
}

fn muse_hooks_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    if !target.is_local() {
        return Ok(HookOutcome::MuseInstallManually(format!(
            "muse plugins remove {MUSE_PLUGIN_ID}"
        )));
    }
    if muse_hooks_state(target) != HooksState::NotInstalled {
        muse_cli(&["remove".into(), MUSE_PLUGIN_ID.into()])?;
    }
    owned_file_uninstall(target, path, &HookAgent::Muse.marker())
}

/// jcode accepts either one command or an ordered list (HookCommands).
fn jcode_commands(item: &toml_edit::Item) -> anyhow::Result<Vec<String>> {
    if let Some(command) = item.as_str() {
        return Ok(vec![command.to_owned()]);
    }
    if let Some(array) = item.as_array() {
        return array
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).ok_or_else(|| {
                    anyhow::anyhow!("jcode hook commands must be strings; not touching it")
                })
            })
            .collect();
    }
    anyhow::bail!("jcode hook must be a string or an array of strings; not touching it")
}

fn set_jcode_commands(table: &mut toml_edit::Table, key: &str, commands: &[String]) {
    match commands {
        [] => {
            table.remove(key);
        }
        [command] => {
            table[key] = toml_edit::value(command.clone());
        }
        _ => {
            let mut array = toml_edit::Array::new();
            for command in commands {
                array.push(command.as_str());
            }
            table[key] = toml_edit::value(array);
        }
    }
}

fn jcode_hooks_state(target: &HookTarget, path: &Path) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return HooksState::NotInstalled;
    };
    let Some(table) = doc.get("hooks").and_then(|item| item.as_table()) else {
        return HooksState::NotInstalled;
    };
    let marker = HookAgent::Jcode.marker();
    let commands: Vec<_> = JCODE_HOOK_EVENTS
        .iter()
        .map(|(key, _)| {
            table
                .get(*key)
                .map(jcode_commands)
                .transpose()
                .ok()
                .flatten()
                .unwrap_or_default()
        })
        .collect();
    let ours = commands
        .iter()
        .flatten()
        .any(|command| command.contains(&marker));
    let complete = JCODE_HOOK_EVENTS
        .iter()
        .zip(&commands)
        .all(|((_, event), list)| {
            let expected = target.hook_command(HookAgent::Jcode, event);
            let marked: Vec<_> = list
                .iter()
                .filter(|command| command.contains(&marker))
                .collect();
            marked.len() == 1 && marked[0] == &expected
        });
    if complete {
        HooksState::Installed
    } else if ours {
        HooksState::Outdated
    } else {
        HooksState::NotInstalled
    }
}

fn jcode_hooks_install(target: &HookTarget, path: &Path) -> anyhow::Result<()> {
    let mut doc: toml_edit::DocumentMut = match target.read(path) {
        Ok(text) => text.parse().map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid TOML ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let hooks = doc.entry("hooks").or_insert(toml_edit::table());
    let table = hooks.as_table_mut().ok_or_else(|| {
        anyhow::anyhow!("{} hooks is not a table; not touching it", path.display())
    })?;
    let marker = HookAgent::Jcode.marker();
    for (key, event) in JCODE_HOOK_EVENTS {
        let mut commands = table
            .get(*key)
            .map(jcode_commands)
            .transpose()?
            .unwrap_or_default();
        commands.retain(|command| !command.contains(&marker));
        commands.push(target.hook_command(HookAgent::Jcode, event));
        set_jcode_commands(table, key, &commands);
    }
    target.write(path, doc.to_string().as_bytes())
}

fn jcode_hooks_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HookOutcome::NothingInstalled),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid TOML ({e}); not touching it",
            path.display()
        )
    })?;
    let Some(table) = doc.get_mut("hooks").and_then(|v| v.as_table_mut()) else {
        return Ok(HookOutcome::NoTty7Hooks);
    };
    let marker = HookAgent::Jcode.marker();
    let mut removed = false;
    for (key, _) in JCODE_HOOK_EVENTS {
        let Some(item) = table.get(*key) else {
            continue;
        };
        let mut commands = jcode_commands(item)?;
        let before = commands.len();
        commands.retain(|command| !command.contains(&marker));
        if commands.len() != before {
            set_jcode_commands(table, key, &commands);
            removed = true;
        }
    }
    if !removed {
        return Ok(HookOutcome::NoTty7Hooks);
    }
    target.write(path, doc.to_string().as_bytes())?;
    Ok(HookOutcome::Removed)
}

fn toml_hooks_state(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
    events: &[(&str, &str)],
) -> HooksState {
    let Ok(text) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return HooksState::NotInstalled;
    };
    let marker = agent.marker();
    let marked: Vec<&toml_edit::Table> = doc
        .get("hooks")
        .and_then(|h| h.as_array_of_tables())
        .into_iter()
        .flatten()
        .filter(|entry| toml_command_is_marked(entry, &marker))
        .collect();
    if marked.is_empty() {
        return HooksState::NotInstalled;
    }
    // Every marked entry counts towards the total, `event` or no `event`: a
    // hand-edit that drops the key leaves an entry that is ours and is broken,
    // which is exactly what Outdated means. Reporting NotInstalled instead
    // would hide it from `refresh_hooks`, which only ever revisits Outdated.
    let complete = marked.len() == events.len()
        && events.iter().all(|(hook_event, tty7_event)| {
            let command = target.hook_command(agent, tty7_event);
            marked.iter().any(|entry| {
                entry.get("event").and_then(|e| e.as_str()) == Some(*hook_event)
                    && entry.get("command").and_then(|c| c.as_str()) == Some(command.as_str())
            })
        });
    if complete {
        HooksState::Installed
    } else {
        HooksState::Outdated
    }
}

fn toml_hooks_install(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
    events: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut doc: toml_edit::DocumentMut = match target.read(path) {
        Ok(text) => text.parse().map_err(|e| {
            anyhow::anyhow!(
                "{} is not valid TOML ({e}); not touching it",
                path.display()
            )
        })?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };

    // `hooks = []` and no `hooks` key at all say the same thing, but toml_edit
    // keeps an empty inline array and an array of tables apart. Promote the
    // one to the other rather than refusing over a difference that carries no
    // configuration and that the user cannot see.
    if doc
        .get("hooks")
        .and_then(|h| h.as_array())
        .is_some_and(|a| a.is_empty())
    {
        doc.remove("hooks");
    }

    let hooks = doc.entry("hooks").or_insert(toml_edit::Item::ArrayOfTables(
        toml_edit::ArrayOfTables::new(),
    ));
    let Some(list) = hooks.as_array_of_tables_mut() else {
        return Err(anyhow::anyhow!(
            "\"hooks\" in {} is not an array of tables; not touching it",
            path.display()
        ));
    };

    let marker = agent.marker();
    list.retain(|entry| !toml_command_is_marked(entry, &marker));
    for (hook_event, tty7_event) in events {
        let mut entry = toml_edit::Table::new();
        entry["event"] = toml_edit::value(*hook_event);
        entry["command"] = toml_edit::value(target.hook_command(agent, tty7_event));
        list.push(entry);
    }

    target.write(path, doc.to_string().as_bytes())
}

fn toml_hooks_uninstall(
    target: &HookTarget,
    path: &Path,
    agent: HookAgent,
) -> anyhow::Result<HookOutcome> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NothingInstalled);
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid TOML ({e}); not touching it",
            path.display()
        )
    })?;

    let marker = agent.marker();
    let mut removed = 0;
    if let Some(list) = doc
        .get_mut("hooks")
        .and_then(|h| h.as_array_of_tables_mut())
    {
        let before = list.len();
        list.retain(|entry| !toml_command_is_marked(entry, &marker));
        removed = before - list.len();
        if list.is_empty() {
            doc.remove("hooks");
        }
    }
    if removed == 0 {
        return Ok(HookOutcome::NoTty7Hooks);
    }
    target.write(path, doc.to_string().as_bytes())?;
    Ok(HookOutcome::Removed)
}

fn toml_command_is_marked(entry: &toml_edit::Table, marker: &str) -> bool {
    entry
        .get("command")
        .and_then(|c| c.as_str())
        .is_some_and(|c| c.contains(marker))
}

/// Returns the bare file name of `exe` when resolving that name from PATH
/// yields the same binary. Returns `None` when the name does not resolve, or
/// when an earlier PATH entry contains a different file with the same name
/// (a bare-name command would then invoke the wrong binary).
#[cfg(windows)]
fn path_resolvable_name(exe: &Path) -> Option<String> {
    let name = exe.file_name()?.to_str()?;
    let path_var = std::env::var_os("PATH")?;
    let exe_canonical = std::fs::canonicalize(exe).ok()?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        let Ok(candidate_canonical) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if same_windows_path(&candidate_canonical, &exe_canonical) {
            return Some(name.to_string());
        }
        return None;
    }
    None
}

#[cfg(windows)]
fn same_windows_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn enable_codex_hooks_feature() -> Result<(), String> {
    let candidates = [
        PathBuf::from("/opt/homebrew/bin/codex"),
        PathBuf::from("/usr/local/bin/codex"),
    ]
    .into_iter()
    .chain(home_dir().map(|h| h.join(".local/bin/codex")))
    .find(|p| p.exists());
    let program = candidates.unwrap_or_else(|| PathBuf::from("codex"));
    let mut cmd = std::process::Command::new(&program);
    cmd.args(["features", "enable", "hooks"]);
    match crate::core::proc::hide_console(&mut cmd).output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(format!(
            "codex exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("{}: {e}", program.display())),
    }
}

/// The key tty7's entry lives under in Antigravity's `hooks.json`.
///
/// Antigravity names every hook set at the root of the file —
/// `{"<name>": {"<Event>": [...]}}` — rather than grouping handlers under a
/// shared `hooks` object the way Claude does, so tty7 owns one named set and
/// never has to pick its commands out of the user's lists.
const ANTIGRAVITY_HOOK_SET: &str = "tty7";

/// Antigravity CLI's lifecycle events, mapped onto tty7's.
///
/// `SessionStart` captures the conversation id on startup. `PreInvocation` fires
/// before every model call of a turn, so `effective_event` keeps only the first
/// one as the turn start; `Stop` fires when the execution loop ends. The
/// `PreToolUse` gate is left alone: it must answer with a `decision`, and an
/// empty reply from a status hook has no business deciding anything.
fn antigravity_hook_set(target: &HookTarget) -> serde_json::Value {
    let handler = |event: &str| {
        serde_json::json!({
            "type": "command",
            "command": target.hook_command(HookAgent::Antigravity, event),
            "timeout": 5,
        })
    };
    serde_json::json!({
        "SessionStart": [handler("session-start")],
        "PreInvocation": [handler("prompt-submit")],
        "PostToolUse": [{ "matcher": "*", "hooks": [handler("tool-complete")] }],
        "Stop": [handler("stop")],
    })
}

fn read_json_object(target: &HookTarget, path: &Path) -> anyhow::Result<Option<serde_json::Value>> {
    let text = match target.read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(serde_json::json!({})));
    }
    let root: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "{} is not valid JSON ({e}); not touching it",
            path.display()
        )
    })?;
    if !root.is_object() {
        return Err(anyhow::anyhow!(
            "{} is not a JSON object; not touching it",
            path.display()
        ));
    }
    Ok(Some(root))
}

fn named_hook_set_state(
    target: &HookTarget,
    path: &Path,
    expected: &serde_json::Value,
) -> HooksState {
    match read_json_object(target, path) {
        Ok(Some(root)) => match root.get(ANTIGRAVITY_HOOK_SET) {
            None => HooksState::NotInstalled,
            Some(set) if set == expected => HooksState::Installed,
            Some(_) => HooksState::Outdated,
        },
        _ => HooksState::NotInstalled,
    }
}

fn named_hook_set_install(
    target: &HookTarget,
    path: &Path,
    set: serde_json::Value,
) -> anyhow::Result<()> {
    let mut root = read_json_object(target, path)?.unwrap_or_else(|| serde_json::json!({}));
    root.as_object_mut()
        .unwrap()
        .insert(ANTIGRAVITY_HOOK_SET.to_string(), set);
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

fn named_hook_set_uninstall(target: &HookTarget, path: &Path) -> anyhow::Result<HookOutcome> {
    let Some(mut root) = read_json_object(target, path)? else {
        return Ok(HookOutcome::NothingInstalled);
    };
    if root
        .as_object_mut()
        .unwrap()
        .remove(ANTIGRAVITY_HOOK_SET)
        .is_none()
    {
        return Ok(HookOutcome::NoTty7Hooks);
    }
    target.write(path, serde_json::to_string_pretty(&root)?.as_bytes())?;
    Ok(HookOutcome::Removed)
}

fn owned_file_content(target: &HookTarget, agent: HookAgent) -> Option<String> {
    match agent {
        HookAgent::Copilot => copilot_hooks_json(target),
        HookAgent::OpenCode => opencode_plugin_js(target),
        HookAgent::Pi | HookAgent::OhMyPi | HookAgent::PrimeAgent => pi_extension_ts(target, agent),
        HookAgent::Grok => grok_hooks_json(target),
        HookAgent::Goose => goose_hooks_json(target),
        HookAgent::Claude
        | HookAgent::Codex
        | HookAgent::TraeCode
        | HookAgent::Gemini
        | HookAgent::Droid
        | HookAgent::Qwen
        | HookAgent::QoderCLI
        | HookAgent::QoderCLICn
        | HookAgent::Crush
        | HookAgent::CodeBuddy
        | HookAgent::Cursor
        | HookAgent::Antigravity
        | HookAgent::Kimi
        | HookAgent::Empryo
        | HookAgent::Jcode
        | HookAgent::Muse => None,
    }
}

fn owned_file_state(target: &HookTarget, path: &Path, expected: &str, marker: &str) -> HooksState {
    let Ok(contents) = target.read(path) else {
        return HooksState::NotInstalled;
    };
    if contents == expected {
        HooksState::Installed
    } else if contents.contains(marker) {
        HooksState::Outdated
    } else {
        HooksState::NotInstalled
    }
}

fn owned_file_install(
    target: &HookTarget,
    path: &Path,
    content: &str,
    marker: &str,
) -> anyhow::Result<()> {
    match target.read(path) {
        Ok(existing) if !existing.contains(marker) => {
            return Err(anyhow::anyhow!(
                "{} exists but wasn't written by tty7; not touching it",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    }
    target.write(path, content.as_bytes())
}

fn owned_file_uninstall(
    target: &HookTarget,
    path: &Path,
    marker: &str,
) -> anyhow::Result<HookOutcome> {
    let contents = match target.read(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(HookOutcome::NothingInstalled);
        }
        Err(e) => return Err(anyhow::anyhow!("read {}: {e}", path.display())),
    };
    if !contents.contains(marker) {
        return Err(anyhow::anyhow!(
            "{} wasn't written by tty7; not touching it",
            path.display()
        ));
    }
    target.host.remove(path, false)?;
    // Take the directories tty7 generated with it, innermost first, stopping at
    // the one named after tty7. `remove` is not recursive, so a directory still
    // holding someone else's file simply survives the attempt. Goose nests one
    // level deeper than the rest (`.../tty7/hooks/hooks.json`), which is why
    // this walks rather than checking a single parent.
    let mut dir = path.parent();
    while let Some(d) = dir {
        if d.file_name().is_some_and(|n| n == "tty7") {
            let _ = target.host.remove(d, false);
            break;
        }
        if !d
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "tty7")
        {
            break;
        }
        let _ = target.host.remove(d, false);
        dir = d.parent();
    }
    Ok(HookOutcome::Removed)
}

fn copilot_hooks_json(target: &HookTarget) -> Option<String> {
    let hook = |event: &str, timeout: u32| {
        serde_json::json!([{
            "type": "command",
            "bash": target.hook_command(HookAgent::Copilot, event),
            "timeoutSec": timeout,
        }])
    };
    let root = serde_json::json!({
        "version": 1,
        "hooks": {
            "sessionStart": hook("session-start", 5),
            "userPromptSubmitted": hook("prompt-submit", 5),
            "agentStop": hook("stop", 10),
            "sessionEnd": hook("session-end", 5),
            "notification": hook("notification", 5),
        }
    });
    serde_json::to_string_pretty(&root).ok()
}

fn grok_hooks_json(target: &HookTarget) -> Option<String> {
    let mut hooks = serde_json::Map::new();
    for (event, sentinel, matcher) in GROK_HOOK_EVENTS {
        let mut group = serde_json::json!({
            "hooks": [{
                "type": "command",
                "command": target.hook_command(HookAgent::Grok, sentinel),
                "timeout": GROK_HOOK_TIMEOUT_SECS,
            }]
        });
        if let Some(matcher) = matcher {
            group["matcher"] = serde_json::Value::String((*matcher).to_string());
        }
        hooks.insert((*event).to_string(), serde_json::json!([group]));
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks })).ok()
}

/// Goose has no permission hook — `PreToolUse` fires on every call, approved or
/// not, so there is nothing here that could report a blocked turn. The four
/// events it does have still carry the pane from idle to working to done.
const GOOSE_HOOK_EVENTS: &[(&str, &str)] = &[
    ("SessionStart", "session-start"),
    ("UserPromptSubmit", "prompt-submit"),
    ("PostToolUse", "tool-complete"),
    ("Stop", "stop"),
    ("SessionEnd", "session-end"),
];

fn goose_hooks_json(target: &HookTarget) -> Option<String> {
    let mut hooks = serde_json::Map::new();
    for (event, sentinel) in GOOSE_HOOK_EVENTS {
        hooks.insert(
            (*event).to_string(),
            serde_json::json!([{
                "hooks": [{
                    "type": "command",
                    "command": target.hook_command(HookAgent::Goose, sentinel),
                }]
            }]),
        );
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks })).ok()
}

/// The OpenCode plugin bridge — one file that both plugin loaders accept.
///
/// OpenCode 1.x (since 1.3.4) takes a default export `{ id, server }`, and
/// OpenCode 2.x takes `{ id, setup }` (or `{ id, effect }`) and rejects
/// anything else with "Plugin must export a default definition with an id
/// and an effect or setup function" (#999). Each loader ignores the key the
/// other one reads, so a default export carrying all three loads on both.
/// The named `Tty7Presence` export is the same 1.x factory, for 1.x builds
/// older than 1.3.4 that call every export; newer loaders never look at it.
///
/// The two majors differ in more than the export: 2.x hands `setup` no Bun
/// `$` and no `event` hook — events come from `ctx.event.subscribe()`, with
/// their fields under `data` rather than `properties`, and permission prompts
/// arrive as `permission.asked`. Both feed one tracker, so the session-id,
/// subagent and busy/idle rules are written once.
///
/// The emitter is spawned directly (no shell): `sh` is not there on Windows,
/// and 2.x may run on Node rather than Bun.
fn opencode_plugin_js(target: &HookTarget) -> Option<String> {
    let exe = serde_json::to_string(&target.exe.display().to_string()).ok()?;
    Some(
        r#"// tty7 agent-hook opencode bridge — generated by tty7, do not edit.
// Bridges OpenCode plugin events onto `tty7 agent-hook opencode <event>`,
// which is inert outside tty7 (gated on the TTY7 env var).
// Loads on OpenCode 1.x (default `{ id, server }`) and 2.x (`{ id, setup }`).
import { spawn } from "node:child_process"

const EXE = __EXE__

// Spawned directly, not through a shell: there is no `sh` on Windows.
function run(event, sessionId) {
  return new Promise((resolve) => {
    try {
      const payload = sessionId ? JSON.stringify({ session_id: sessionId }) : ""
      const child = spawn(EXE, ["agent-hook", "opencode", event], {
        stdio: [payload ? "pipe" : "ignore", "ignore", "ignore"],
        windowsHide: true,
      })
      child.on("error", () => resolve())
      child.on("close", () => resolve())
      if (payload) {
        child.stdin.on("error", () => {})
        child.stdin.end(payload)
      }
    } catch {
      resolve()
    }
  })
}

// One pane's view of the event stream, shared by both plugin APIs.
function presence() {
  let sessionId = ""
  let announced = ""
  // A subagent runs in a child session on the *same* event stream, and its
  // status events are indistinguishable from the pane's own — only session
  // creation names a parent. Remember the children, so a task tool cannot
  // hand the pane the wrong session to resume, nor call the pane done when
  // only the subagent is.
  const children = new Set()
  // Every event carries the session id, so a pane that restarts can resume
  // the same session with `opencode --session`.
  const emit = (event) => run(event, sessionId)
  // The session id is only known once opencode creates the session; the
  // session-start report rides on the first event that names one, so a
  // restored pane can reattach to it.
  const capture = async (id) => {
    if (id && !children.has(id)) sessionId = id
    if (sessionId && sessionId !== announced) {
      announced = sessionId
      await emit("session-start")
    }
  }
  const ACTION = {
    "session.status.busy": "prompt-submit",
    "session.status.idle": "stop",
    "session.idle": "stop",
    "permission.asked": "permission-request",
    "permission.replied": "prompt-submit",
  }
  // `fields` is 1.x's `event.properties` or 2.x's `event.data`.
  const observe = async (type, fields) => {
    const info = fields.info
    // 1.x: `session.created`/`session.updated` carry the whole session.
    if (info?.id && info.parentID) children.add(info.id)
    // 2.x: `session.created` names the session and its parent directly.
    if (type === "session.created" && fields.sessionID && fields.parentID) children.add(fields.sessionID)
    if (fields.sessionID && children.has(fields.sessionID)) return
    await capture(fields.sessionID)
    const key = type === "session.status" ? `session.status.${fields.status?.type}` : type
    const action = ACTION[key]
    if (action) await emit(action)
  }
  return { emit, capture, observe }
}

// OpenCode 1.x: a factory returning hooks, run in the TUI's own process.
const server = async () => {
  if (!process.env["TTY7"]) return {}
  const pane = presence()
  return {
    dispose: async () => {
      await pane.emit("session-end")
    },
    "tool.execute.before": async (input) => {
      await pane.capture(input?.sessionID)
      await pane.emit("prompt-submit")
    },
    "permission.ask": async (input) => {
      await pane.capture(input?.sessionID)
      await pane.emit("permission-request")
    },
    event: async ({ event }) => {
      await pane.observe(event.type, event.properties ?? {})
    },
  }
}

// OpenCode 2.x: `setup` subscribes to the event stream and returns cleanup.
const setup = async (ctx) => {
  if (!process.env["TTY7"]) return
  // By default 2.x runs plugins in one background service shared by every
  // opencode on the machine: its sessions are not this pane's, and the
  // emitter it spawns has no way back to the pane's terminal. Only a server
  // the TUI started for itself (`--standalone`, or `opencode serve` run in
  // the pane) belongs to one pane.
  if (process.argv.includes("--service")) return
  if (typeof ctx?.event?.subscribe !== "function") return
  const pane = presence()
  const abort = new AbortController()
  // Not awaited: setup has to return for the plugin to finish loading.
  ;(async () => {
    try {
      for await (const event of ctx.event.subscribe({ signal: abort.signal })) {
        if (event?.type) await pane.observe(event.type, event.data ?? {})
      }
    } catch {}
  })()
  return async () => {
    abort.abort()
    await pane.emit("session-end")
  }
}

export const Tty7Presence = server

export default { id: "tty7", server, setup }
"#
        .replace("__EXE__", &exe),
    )
}

/// The Pi extension bridge, shared with Oh My Pi.
///
/// Oh My Pi is a fork of Pi and kept the extension contract intact — same
/// default-exported factory, same four lifecycle events, same
/// `ctx.sessionManager.getSessionId()`. Only the package it is imported from
/// and the slug the emitter is called with differ, so one template serves both
/// rather than two copies drifting apart.
fn pi_extension_ts(target: &HookTarget, agent: HookAgent) -> Option<String> {
    let (slug, package) = match agent {
        // Pi moved from `@mariozechner/` to `@earendil-works/`. Current Pi
        // resolves both names for extensions, and the import is type-only, so
        // it is erased before an older Pi that knows only the old name runs it.
        HookAgent::Pi => ("pi", "@earendil-works/pi-coding-agent"),
        HookAgent::OhMyPi => ("omp", "@oh-my-pi/pi-coding-agent"),
        HookAgent::PrimeAgent => ("prime-agent", "@earendil-works/pi-coding-agent"),
        _ => return None,
    };
    let exe = serde_json::to_string(&target.exe.display().to_string()).ok()?;
    Some(
        r#"/* tty7 agent-hook __SLUG__ bridge — generated by tty7, do not edit. */
import type { ExtensionAPI } from "__PACKAGE__";
import { spawnSync } from "node:child_process";
import { lstatSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

const EXE = __EXE__;
const INPUT_CHANNEL_VERSION = 1;
const INPUT_POLL_MS = 250;
const INPUT_MAX_ACK = 64;

/** The slice of Pi's handler context we read — structural, so this bridge does
 *  not depend on the context type staying exported. */
type SessionCtx = {
  mode?: string;
  sessionManager?: { getSessionId?(): string | undefined };
};

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" ? (value as Record<string, unknown>) : {};
}

function clipped(value: unknown, max: number): string {
  if (typeof value !== "string") return "";
  const text = value.trim();
  // Not half of a character that takes two units: the hook cannot read that.
  return text.length > max ? text.slice(0, max).replace(/[\uD800-\uDBFF]$/, "") : text;
}

/** The same for a summary, which says that it was cut: the hook takes less
 *  than this, but it joins blanks first, and may find that all of it fits. */
function summarized(value: unknown, max = 1024): string {
  const text = clipped(value, max);
  return typeof value === "string" && value.trim().length > text.length ? `${text}…` : text;
}

function safeSummary(value: unknown): string {
  const input = record(value);
  for (const key of [
    "command",
    "file_path",
    "notebook_path",
    "path",
    "url",
    "pattern",
    "query",
    "description",
    "summary",
  ]) {
    const raw = input[key];
    if (typeof raw === "string" && raw.trim()) return summarized(raw);
    if (Array.isArray(raw) && raw.length > 0 && raw.every((part) => typeof part === "string")) {
      return summarized(raw.join(" "));
    }
  }
  return "";
}

function assistantText(message: unknown): string {
  const msg = record(message);
  return msg.role === "assistant" ? contentText(msg.content) : "";
}

/** What a failed tool says about it: its own error, or else the text of its
 *  result. Of a long text the end is sent, since a command's has its last
 *  output and its exit status there. The hook takes 512 bytes, counted from the
 *  start. */
function errorText(event: Record<string, unknown>): string {
  const said = typeof event.error === "string" ? event.error.trim() : "";
  const bytes = Buffer.from(said || contentText(record(event.result).content).trim(), "utf8");
  if (bytes.length <= 500) return bytes.toString("utf8");
  // A character cut in half at the start is read as U+FFFD.
  return `…${bytes.subarray(-480).toString("utf8").replace(/^\uFFFD+/, "")}`;
}

function contentText(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  let text = "";
  for (const block of content) {
    const b = record(block);
    if (b.type === "text" && typeof b.text === "string") {
      if (text) text += "\n";
      text += b.text;
    }
  }
  return text;
}

type InputItem = {
  message_id: string;
  text: string;
  created_at_ms: number;
  expires_at_ms: number;
};

type InputQueue = {
  version: number;
  session_id: string;
  channel_id: string;
  items: InputItem[];
};

function validUuid(value: unknown): value is string {
  return (
    typeof value === "string" &&
    /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value)
  );
}

function privateFile(st: { mode: number }): boolean {
  if (process.platform === "win32") return true;
  return (st.mode & 0o077) === 0;
}

function inputQueueDir(): string {
  const explicit = process.env["TTY7_AGENT_INPUT_QUEUE_DIR"];
  if (explicit) return explicit;
  const config = process.env["TTY7_CONFIG_DIR"];
  if (config) return join(config, "agent-session-input");
  return join(homedir(), ".config", "tty7", "agent-session-input");
}

function inputSessionId(): string {
  const raw = process.env["TTY7_AGENT_SESSION_ID"] || "";
  return validUuid(raw) ? raw.toLowerCase() : "";
}

type InputChannel = { id: string; dir: string; taken: boolean };

/** The input channel of the session tty7 traces in this process, if it does.
 *
 *  It comes in the environment, which everything the agent starts inherits: a
 *  Pi among that would read what was written to this one. So the first load
 *  takes it out of there. A reload evaluates this file anew and needs it again,
 *  which is why it stays on globalThis. */
function inputChannel(): InputChannel | undefined {
  const held = globalThis as unknown as Record<symbol, InputChannel | undefined>;
  const key = Symbol.for("tty7.agent-input");
  const id = process.env["TTY7_AGENT_INPUT"] === "1" ? inputSessionId() : "";
  if (id) held[key] ??= { id, dir: inputQueueDir(), taken: false };
  for (const name of [
    "TTY7_AGENT_INPUT",
    "TTY7_AGENT_SESSION_ID",
    "TTY7_AGENT_INPUT_QUEUE_DIR",
  ]) {
    delete process.env[name];
  }
  return held[key];
}

function queuePath(dir: string, id: string): string {
  return join(dir, id + ".json");
}

function ackPath(dir: string, id: string): string {
  return join(dir, id + ".ack.json");
}

function readInputQueue(dir: string, id: string): InputQueue | null {
  try {
    const path = queuePath(dir, id);
    const st = lstatSync(path);
    if (!st.isFile() || !privateFile(st) || st.size > 192 * 1024) return null;
    const raw = record(JSON.parse(readFileSync(path, "utf8")));
    if (raw.version !== 1 || raw.session_id !== id || !validUuid(raw.channel_id)) return null;
    if (!Array.isArray(raw.items) || raw.items.length > 8) return null;
    const items: InputItem[] = [];
    for (const entry of raw.items) {
      const item = record(entry);
      if (!validUuid(item.message_id)) return null;
      if (typeof item.text !== "string" || !item.text.length) return null;
      if (Buffer.byteLength(item.text, "utf8") > 16 * 1024) return null;
      if (typeof item.created_at_ms !== "number" || typeof item.expires_at_ms !== "number") {
        return null;
      }
      if (item.expires_at_ms <= item.created_at_ms) return null;
      items.push({
        message_id: item.message_id,
        text: item.text,
        created_at_ms: item.created_at_ms,
        expires_at_ms: item.expires_at_ms,
      });
    }
    return {
      version: 1,
      session_id: id,
      channel_id: raw.channel_id,
      items,
    };
  } catch {
    return null;
  }
}

function readInputAck(dir: string, id: string, channelId: string): Map<string, number> {
  const acked = new Map<string, number>();
  try {
    const path = ackPath(dir, id);
    const st = lstatSync(path);
    if (!st.isFile() || !privateFile(st) || st.size > 64 * 1024) return acked;
    const raw = record(JSON.parse(readFileSync(path, "utf8")));
    if (raw.version !== 1 || raw.session_id !== id || raw.channel_id !== channelId) return acked;
    if (!Array.isArray(raw.acked) || raw.acked.length > INPUT_MAX_ACK) return acked;
    for (const entry of raw.acked) {
      const item = record(entry);
      if (!validUuid(item.message_id) || typeof item.acked_at_ms !== "number") continue;
      acked.set(item.message_id, item.acked_at_ms);
    }
  } catch {}
  return acked;
}

let inputAckTempSeq = 0;

function writeInputAck(
  dir: string,
  id: string,
  channelId: string,
  acked: Map<string, number>,
): boolean {
  const target = ackPath(dir, id);
  const tmp = join(dir, `.tty7-input-ack-${process.pid}-${++inputAckTempSeq}.tmp`);
  try {
    const dirSt = lstatSync(dir);
    if (!dirSt.isDirectory()) return false;
    try {
      const targetSt = lstatSync(target);
      if (targetSt.isSymbolicLink() || !targetSt.isFile()) return false;
    } catch {}
    const entries = Array.from(acked.entries()).slice(-INPUT_MAX_ACK);
    const body = JSON.stringify({
      version: 1,
      session_id: id,
      channel_id: channelId,
      acked: entries.map(([message_id, acked_at_ms]) => ({ message_id, acked_at_ms })),
    });
    if (Buffer.byteLength(body, "utf8") > 64 * 1024) return false;
    writeFileSync(tmp, body, { encoding: "utf8", mode: 0o600 });
    renameSync(tmp, target);
    return true;
  } catch {
    try {
      unlinkSync(tmp);
    } catch {}
    return false;
  }
}

function sendToPi(
  pi: ExtensionAPI,
  text: string,
  done: (ok: boolean) => void,
  withOptions = true,
): boolean {
  const api = pi as unknown as Record<string, unknown>;
  const fn = api["sendUserMessage"];
  if (typeof fn !== "function") {
    done(false);
    return false;
  }
  const invoke = (followUp: boolean): boolean => {
    try {
      const args: unknown[] = followUp ? [text, { deliverAs: "followUp" }] : [text];
      const result = (fn as (...values: unknown[]) => unknown).apply(api, args);
      if (result && typeof (result as PromiseLike<unknown>).then === "function") {
        (result as PromiseLike<unknown>).then(
          () => done(true),
          () => {
            if (followUp) {
              if (!invoke(false)) done(false);
            } else {
              done(false);
            }
          },
        );
      } else {
        done(true);
      }
      return true;
    } catch {
      return false;
    }
  };
  if (withOptions && invoke(true)) return true;
  if (invoke(false)) return true;
  done(false);
  return false;
}

function rememberPrompt(prompts: string[], text: string): void {
  prompts.push(text);
  if (prompts.length > 16) prompts.shift();
}

function forgetPrompt(prompts: string[], text: string): void {
  const index = prompts.lastIndexOf(text);
  if (index >= 0) prompts.splice(index, 1);
}

function pollInput(
  pi: ExtensionAPI,
  dir: string,
  id: string,
  delivered: Set<string>,
  pending: Set<string>,
  channelPrompts: string[],
): void {
  const queue = readInputQueue(dir, id);
  if (!queue) {
    delivered.clear();
    return;
  }
  const acked = readInputAck(dir, id, queue.channel_id);
  const now = Date.now();
  const queueIds = new Set(queue.items.map((item) => item.message_id));
  for (const messageId of Array.from(delivered)) {
    if (!queueIds.has(messageId)) delivered.delete(messageId);
  }
  let flushChanged = false;
  for (const messageId of delivered) {
    if (!acked.has(messageId)) {
      acked.set(messageId, Date.now());
      flushChanged = true;
    }
  }
  if (flushChanged) writeInputAck(dir, id, queue.channel_id, acked);

  for (const item of queue.items) {
    const messageId = item.message_id;
    if (acked.has(messageId) || delivered.has(messageId) || pending.has(messageId)) continue;
    if (item.expires_at_ms <= now) continue;
    const text = item.text;
    pending.add(messageId);
    rememberPrompt(channelPrompts, text);
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      pending.delete(messageId);
      if (!ok) {
        forgetPrompt(channelPrompts, text);
        return;
      }
      delivered.add(messageId);
      const latest = readInputAck(dir, id, queue.channel_id);
      latest.set(messageId, Date.now());
      writeInputAck(dir, id, queue.channel_id, latest);
      if (latest.size > INPUT_MAX_ACK) {
        const trimmed = new Map(Array.from(latest.entries()).slice(-INPUT_MAX_ACK));
        writeInputAck(dir, id, queue.channel_id, trimmed);
      }
    };
    if (!sendToPi(pi, text, finish)) break;
  }
}

function emit(
  event: string,
  ctx?: SessionCtx,
  extra?: Record<string, unknown>,
  env?: Record<string, string>,
): void {
  try {
    const payload: Record<string, unknown> = { agent_pid: process.pid };
    try {
      const id = ctx?.sessionManager?.getSessionId?.();
      if (id) payload.session_id = id;
    } catch {}
    try {
      const mode = ctx?.mode;
      if (typeof mode === "string" && mode.trim()) payload.mode = mode;
    } catch {}
    if (extra) {
      for (const [key, value] of Object.entries(extra)) {
        if (value !== undefined && value !== null && value !== "") payload[key] = value;
      }
    }
    const text = JSON.stringify(payload);
    const args = ["agent-hook", "__SLUG__", event];
    const more = env ? { env: { ...process.env, ...env } } : {};
    // Nothing to send → leave stdin closed rather than handing the emitter a
    // pipe it has to read to EOF.
    if (text) {
      spawnSync(EXE, args, { input: text, stdio: ["pipe", "ignore", "ignore"], ...more });
    } else {
      spawnSync(EXE, args, { stdio: ["ignore", "ignore", "ignore"], ...more });
    }
  } catch {}
}

export default function (pi: ExtensionAPI) {
  // First of all, so that nothing started from here on inherits it.
  const traced = inputChannel();
  if (!process.env["TTY7"]) return;
  // Extension load = the agent is running in this pane. No context here yet,
  // so the id rides on session_start instead.
  emit("session-start");
  // Input channel is opt-in: only a traced virtual session sets
  // TTY7_AGENT_INPUT=1 together with its session id and private queue path.
  // Normal Pi sessions never poll, report the capability, or touch the queue.
  // Neither does a subagent that runs in this process, as Oh My Pi's do: the
  // traced session came first, and has the channel until it is over.
  const channel =
    traced &&
    !traced.taken &&
    typeof (pi as unknown as Record<string, unknown>)["sendUserMessage"] === "function"
      ? traced
      : null;
  if (channel) channel.taken = true;
  const channelPrompts: string[] = [];
  const inputDelivered = new Set<string>();
  const inputPending = new Set<string>();
  let inputStopped = false;
  let inputTimer: ReturnType<typeof setInterval> | null = null;
  const announceInput = () => {
    if (!channel || inputStopped) return;
    const session = { TTY7_AGENT_INPUT: "1", TTY7_AGENT_SESSION_ID: channel.id };
    emit("input-capability", undefined, { version: INPUT_CHANNEL_VERSION }, session);
  };
  if (channel) {
    const poll = () => {
      if (inputStopped) return;
      try {
        pollInput(pi, channel.dir, channel.id, inputDelivered, inputPending, channelPrompts);
      } catch {}
    };
    poll();
    inputTimer = setInterval(poll, INPUT_POLL_MS);
    try {
      (inputTimer as unknown as { unref?: () => void }).unref?.();
    } catch {}
    announceInput();
  }
  // What the pane showed before a UI prompt put it on "waiting", so closing
  // the prompt can put it back.
  let turn = "session-start";
  // Whether this build says when a run is over for good. agent_end also ends
  // each attempt an automatic retry, a compaction or a queued message picks
  // up again, and reading that as "done" calls the pane finished while it
  // still works. Pi's agent_settled comes once the run is really over, and a
  // build that sends it shows so the first time it does. Nothing earlier
  // tells: on() returns nothing in Pi or Oh My Pi, and a build that takes the
  // name without ever sending it must still end its turns on agent_end.
  let settles = false;
  // The last assistant text is what the run comes to. Of an event only the
  // fields named in an emit() leave this extension.
  let lastReply = "";
  let promptEmitted = false;
  try {
    pi.on("before_agent_start" as any, (event: unknown, ctx: SessionCtx) => {
      const ev = record(event);
      const rawPrompt = typeof ev.prompt === "string" ? ev.prompt : typeof ev.text === "string" ? ev.text : "";
      const channelIndex = rawPrompt ? channelPrompts.lastIndexOf(rawPrompt) : -1;
      if (channelIndex >= 0) {
        // Text delivered through the private queue is not echoed back into
        // the session log/summary; only the fact of a prompt is reported.
        channelPrompts.splice(channelIndex, 1);
        promptEmitted = true;
        emit((turn = "prompt-submit"), ctx);
        return;
      }
      const prompt = clipped(ev.prompt ?? ev.text, 4096);
      promptEmitted = true;
      emit((turn = "prompt-submit"), ctx, prompt ? { prompt } : undefined);
    });
  } catch {}
  pi.on("agent_start", (_event, ctx) => {
    if (promptEmitted) {
      promptEmitted = false;
      turn = "prompt-submit";
      return;
    }
    emit((turn = "prompt-submit"), ctx);
  });
  try {
    pi.on("message_end" as any, (event: unknown, _ctx: SessionCtx) => {
      const text = assistantText(record(event).message);
      // More than the hook passes on, so that it sees when a text was cut.
      if (text.trim()) lastReply = clipped(text, 9000);
    });
  } catch {}
  pi.on("agent_end", (_event, ctx) => {
    if (!settles) emit((turn = "stop"), ctx);
  });
  pi.on("session_shutdown", (_event, ctx) => {
    inputStopped = true;
    if (channel) channel.taken = false;
    if (inputTimer) {
      clearInterval(inputTimer);
      inputTimer = null;
    }
    emit("session-end", ctx);
  });
  // Last, and guarded: the three above already worked, so a Pi build that
  // rejects this event name must not take them — or the whole extension —
  // down with it.
  try {
    pi.on("session_start", (_event, ctx) => {
      emit("session-start", ctx);
      announceInput();
    });
  } catch {}
  try {
    pi.on("tool_execution_start" as any, (event: unknown, ctx: SessionCtx) => {
      const ev = record(event);
      const tool = clipped(ev.toolName ?? ev.tool_name, 200);
      const summary = safeSummary(ev.args ?? ev.arguments ?? ev.input);
      emit("tool-start", ctx, {
        tool_name: tool || undefined,
        tool_summary: summary || undefined,
        tool_use_id: ev.toolCallId,
      });
    });
  } catch {}
  try {
    pi.on("tool_execution_end" as any, (event: unknown, ctx: SessionCtx) => {
      const ev = record(event);
      const tool = clipped(ev.toolName ?? ev.tool_name, 200);
      const summary = summarized(ev.error ?? ev.summary);
      emit("tool-end", ctx, {
        tool_name: tool || undefined,
        tool_summary: summary || undefined,
        tool_use_id: ev.toolCallId,
        is_error: ev.isError,
        error: ev.isError === true ? errorText(ev) : undefined,
        duration_ms: ev.durationMs,
      });
    });
  } catch {}
  // Pi-only: Oh My Pi may not expose the UI-prompt hooks, so each one is
  // guarded on its own — a fork that rejects the event name must not take the
  // rest of the bridge down with it. Without these the pane never reports
  // "waiting for you" while a dialog is open, and the event vocabulary already
  // carries question-asked / permission-request for exactly that.
  try {
    pi.on("ui_prompt_start", (event, ctx) => {
      const ev = record(event);
      const tool = clipped(ev.toolName ?? ev.tool_name, 200);
      const raw = ev.summary ?? ev.message ?? ev.title ?? ev.prompt;
      const summary =
        summarized(raw) ||
        (tool ? summarized(`${tool}: ${safeSummary(ev.args ?? ev.input)}`) : "");
      emit(ev.kind === "confirm" ? "permission-request" : "question-asked", ctx, {
        tool_name: tool || undefined,
        summary: summary || undefined,
      });
    });
  } catch {}
  // The dialog closed: restore what it interrupted. Not a blanket
  // prompt-submit — Pi also prompts while idle (/model, a command's select),
  // and that would leave a finished pane reading "working" with no turn to
  // ever end it.
  try {
    pi.on("ui_prompt_end", (_event, ctx) => emit(turn, ctx));
  } catch {}
  try {
    pi.on("agent_settled" as any, (_event: unknown, ctx: SessionCtx) => {
      settles = true;
      const reply = lastReply;
      lastReply = "";
      emit((turn = "stop"), ctx, reply ? { summary: summarized(reply, 2048), reply } : undefined);
    });
  } catch {}
  // Oh My Pi asks before running a tool through events of its own rather
  // than Pi's UI-prompt pair, and announces its retries — which follow an
  // agent_end — where Pi does not.
  try {
    pi.on("tool_approval_requested" as any, (event: unknown, ctx: SessionCtx) => {
      const ev = record(event);
      const tool = clipped(ev.toolName ?? ev.tool_name ?? ev.name, 200);
      const raw = ev.summary ?? ev.message;
      const summary =
        summarized(raw) ||
        (tool ? summarized(`${tool}: ${safeSummary(ev.args ?? ev.input)}`) : "");
      emit("permission-request", ctx, {
        tool_name: tool || undefined,
        summary: summary || undefined,
      });
    });
    pi.on("tool_approval_resolved" as any, (_event: unknown, ctx: SessionCtx) => emit(turn, ctx));
    pi.on("auto_retry_start" as any, (_event: unknown, ctx: SessionCtx) =>
      emit((turn = "prompt-submit"), ctx),
    );
  } catch {}
}
"#
        .replace("__SLUG__", slug)
        .replace("__PACKAGE__", package)
        .replace("__EXE__", &exe),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hook whose pane closed under it gives up instead of waiting on the
    /// terminal's other end for good.
    #[cfg(unix)]
    #[test]
    fn a_terminal_with_its_other_end_gone_fails_the_write_at_once() {
        // Both ends are opened close-on-exec from the start: the other tests
        // spawn processes on threads of their own, and a child that inherited
        // the pane's end would keep it open after it is closed here, so the
        // write would go through.
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        let master = unsafe { libc::posix_openpt(flags) };
        assert!(master >= 0);
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        let name = unsafe { std::ffi::CStr::from_ptr(libc::ptsname(master)) }
            .to_string_lossy()
            .into_owned();
        let path = std::ffi::CString::new(name.clone()).unwrap();
        let slave = unsafe { libc::open(path.as_ptr(), flags) };
        assert!(slave >= 0);
        // The agent still holds its end; the pane's is gone.
        unsafe { libc::close(master) };

        // A child another test forked a moment ago still holds a copy of the
        // pane's end until it gets to exec, and a write in that moment goes
        // through; one made once it has let go fails. None may wait.
        let mut wrote = Ok(true);
        for _ in 0..50 {
            let (tx, rx) = std::sync::mpsc::channel();
            let name = name.clone();
            std::thread::spawn(move || {
                let _ = tx.send(write_dev(std::path::Path::new(&name), b"x"));
            });
            wrote = rx.recv_timeout(std::time::Duration::from_secs(5));
            if wrote != Ok(true) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        unsafe { libc::close(slave) };
        assert_eq!(wrote, Ok(false));
    }

    /// The turn's reply names the model: a subagent's entry after it and
    /// Claude Code's own synthetic notices are not the conversation's, and
    /// the thinking entry before the words carries none.
    #[test]
    fn the_readout_takes_the_model_that_wrote_the_turns_reply() {
        let jsonl = [
            r#"{"type":"assistant","message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Earlier."}]}}"#,
            r#"{"type":"user","promptId":"p2","message":{"content":"hi"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"thinking","thinking":""}]}}"#,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Hi there!\n"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Hi there!"}]}}"#,
            r#"{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"No response requested."}]}}"#,
            "not json",
        ]
        .join("\n");
        assert_eq!(
            reply_model_in(&jsonl, "Hi there!", Some("p2")).as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            reply_model_in(&jsonl, "Hi there!", None).as_deref(),
            Some("claude-opus-5-5")
        );
        assert_eq!(reply_model_in("", "Hi there!", Some("p2")), None);
    }

    /// Until the reply is written, the transcript's latest words are the
    /// previous turn's — possibly under another model, possibly the very
    /// same words — and say nothing.
    #[test]
    fn a_transcript_behind_the_turn_names_no_model() {
        let jsonl = [
            r#"{"type":"user","promptId":"p1","message":{"content":"say hi"}}"#,
            r#"{"type":"assistant","message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Hi!"}]}}"#,
        ]
        .join("\n");
        assert_eq!(reply_model_in(&jsonl, "Hello.", Some("p1")), None);
        assert_eq!(reply_model_in(&jsonl, "Hi!", Some("p2")), None);
        let asked =
            jsonl + "\n" + r#"{"type":"user","promptId":"p2","message":{"content":"say hi"}}"#;
        assert_eq!(reply_model_in(&asked, "Hi!", Some("p2")), None);
    }

    #[test]
    fn the_readout_rides_the_hook_sequence() {
        let dir = std::env::temp_dir().join(format!("tty7-readout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("t.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"Done."}]}}"#,
        )
        .unwrap();
        let stdin = |extra: serde_json::Value| {
            let mut payload = serde_json::json!({
                "session_id": "s",
                "permission_mode": "plan",
                "transcript_path": transcript,
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            payload.to_string()
        };
        let readout = |event: &str, stdin: &str| {
            let seq = build_hook_sequence("claude", event, stdin);
            crate::core::cli_agent::parse_agent_event(
                seq.strip_prefix(b"\x1b]")
                    .unwrap()
                    .strip_suffix(b"\x07")
                    .unwrap(),
            )
            .unwrap()
            .readout
        };
        let stop = readout(
            "stop",
            &stdin(serde_json::json!({
                "last_assistant_message": "Done.",
                "effort": { "level": "xhigh" },
            })),
        );
        let submit = readout("prompt-submit", &stdin(serde_json::json!({})));
        let no_effort = readout(
            "stop",
            &stdin(serde_json::json!({ "last_assistant_message": "Done." })),
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(stop.permission_mode.as_deref(), Some("plan"));
        assert_eq!(stop.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            stop.effort.as_deref(),
            Some("xhigh"),
            "the level Claude reports is the one it runs at"
        );
        assert_eq!(
            (submit.model, submit.effort),
            (None, None),
            "before its reply a turn says nothing of the model it runs on"
        );
        assert_eq!(
            no_effort.effort.as_deref(),
            Some(""),
            "a turn that ends without a level ran on a model that takes none"
        );
    }

    #[test]
    fn a_model_the_catalog_lists_without_effort_levels_takes_none() {
        let catalog = serde_json::json!({
            "version": 2,
            "catalog": { "config": { "models": [
                {
                    "id": "claude-opus-5-5",
                    "thinking": {
                        "type": "effort",
                        "effort_options": [{ "id": "low" }, { "id": "high" }],
                    },
                },
                { "id": "claude-haiku-4-5-20251001", "thinking": { "type": "none" } },
            ] } },
        });
        let catalogs = [catalog];
        assert!(catalog_says_no_effort(
            &catalogs,
            "claude-haiku-4-5-20251001"
        ));
        assert!(!catalog_says_no_effort(&catalogs, "claude-opus-5-5"));
        assert!(!catalog_says_no_effort(&catalogs, "claude-opus-5-5[1m]"));
        assert!(
            !catalog_says_no_effort(&catalogs, "claude-new-model"),
            "a model the catalog does not know may take a level"
        );
        assert!(!catalog_says_no_effort(&[], "claude-haiku-4-5-20251001"));
    }

    #[test]
    fn an_effort_set_for_the_model_wins_over_the_general_one() {
        let settings = serde_json::json!({
            "effortLevel": "high",
            "modelSettings": { "claude-opus-5-5": { "effortLevel": "medium" } },
        });
        assert_eq!(
            configured_effort(&settings, Some("claude-opus-5-5")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            configured_effort(&settings, Some("claude-opus-5-5[1m]")).as_deref(),
            Some("medium")
        );
        assert_eq!(
            configured_effort(&settings, Some("claude-sonnet-5-5")).as_deref(),
            Some("high")
        );
        assert_eq!(configured_effort(&settings, None).as_deref(), Some("high"));
        assert_eq!(configured_effort(&serde_json::json!({}), None), None);
    }

    #[test]
    fn other_agents_carry_no_readout() {
        let stdin = r#"{"session_id":"s","permission_mode":"plan"}"#;
        let seq = build_hook_sequence("codex", "stop", stdin);
        let ev = crate::core::cli_agent::parse_agent_event(
            seq.strip_prefix(b"\x1b]")
                .unwrap()
                .strip_suffix(b"\x07")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ev.readout, Default::default());
    }

    /// The exhaustive match keeps every detected agent mapped; this keeps the
    /// other direction honest, so a hooked agent cannot become unreachable
    /// from detection and silently stop being diagnosed.
    #[test]
    fn every_hooked_agent_is_reachable_from_detection() {
        for hooked in HookAgent::ALL {
            assert!(
                CLIAgent::ALL
                    .into_iter()
                    .any(|detected| HookAgent::of_detected(detected) == Some(hooked)),
                "{hooked:?} has hooks but no detected agent maps to it"
            );
        }
    }

    #[test]
    fn every_tty7_daemon_host_takes_the_console_fast_path() {
        for name in ["tty7-app.exe", "tty7-server.exe", "tty7.exe"] {
            assert!(is_tty7_host_exe(name), "{name} hosts tty7 shells");
        }
        for name in ["explorer.exe", "cmd.exe", "tty7", "tty7-app", "wt.exe"] {
            assert!(!is_tty7_host_exe(name), "{name} is not a tty7 host process");
        }
    }

    #[test]
    fn hook_sequence_round_trips_through_the_daemon_parser() {
        use crate::core::cli_agent::{AgentEventKind, CLIAgent, parse_agent_event};

        let seq = build_hook_sequence(
            "claude",
            "notification",
            r#"{"session_id":"abc-123","message":"Claude needs your permission","cwd":"/w"}"#,
        );
        let payload = &seq[2..seq.len() - 1];
        let ev = parse_agent_event(payload).expect("daemon parses the emitted event");
        assert_eq!(ev.agent, Some(CLIAgent::Claude));
        assert_eq!(ev.kind, AgentEventKind::Notification);
        assert_eq!(ev.session_id.as_deref(), Some("abc-123"));
        assert!(ev.message.as_deref().unwrap().contains("permission"));
        assert_eq!(ev.cwd.as_deref(), Some(std::path::Path::new("/w")));

        let seq = build_hook_sequence("claude", "stop", "not json at all");
        let ev = parse_agent_event(&seq[2..seq.len() - 1]).expect("bare event still parses");
        assert_eq!(ev.kind, AgentEventKind::Stop);
        assert_eq!(ev.session_id, None);

        let seq = build_hook_sequence(
            "grok",
            "session-start",
            r#"{"hookEventName":"session_start","sessionId":"g-42","cwd":"/w"}"#,
        );
        let ev = parse_agent_event(&seq[2..seq.len() - 1]).expect("daemon parses the grok event");
        assert_eq!(ev.agent, Some(CLIAgent::Grok));
        assert_eq!(ev.session_id.as_deref(), Some("g-42"));
        assert_eq!(ev.cwd.as_deref(), Some(std::path::Path::new("/w")));
    }

    /// Parses a built sequence back the way the terminal's scanner does.
    fn round_trip(
        agent: &str,
        event: &str,
        stdin_json: &str,
    ) -> crate::core::cli_agent::AgentEvent {
        let seq = build_hook_sequence(agent, event, stdin_json);
        crate::core::cli_agent::parse_agent_event(&seq[2..seq.len() - 1]).expect("parses")
    }

    /// A subagent works in its own worktree; its events must not move the
    /// pane off the main session's directory.
    #[test]
    fn a_subagents_cwd_does_not_ride_along() {
        let main = round_trip(
            "claude",
            "tool-complete",
            r#"{"session_id":"s-1","cwd":"/repo"}"#,
        );
        assert_eq!(main.cwd.as_deref(), Some(std::path::Path::new("/repo")));
        let sub = round_trip(
            "claude",
            "tool-complete",
            r#"{"session_id":"s-1","agent_id":"a1","agent_type":"general-purpose","cwd":"/repo/.claude/worktrees/a"}"#,
        );
        assert_eq!(sub.cwd, None);
        assert_eq!(sub.session_id.as_deref(), Some("s-1"));
    }

    /// The row the subagent has shows where it works, so its report says.
    #[test]
    fn a_subagents_report_says_where_it_works() {
        let body = build_hook_body(
            "claude",
            "tool-start",
            r#"{"session_id":"s-1","agent_id":"a1","cwd":"/repo/.claude/worktrees/a"}"#,
        );
        let payload = crate::core::agent_hook_route::parse_hook_payload(body.as_bytes()).unwrap();
        assert_eq!(payload.cwd.as_deref(), Some("/repo/.claude/worktrees/a"));
    }

    /// What the user typed never rides along: nothing downstream reads it,
    /// and a pasted prompt made the sequence long enough for the agent's own
    /// output to land in the middle of it.
    #[test]
    fn a_submitted_prompt_stays_out_of_the_sequence() {
        let prompt = "x".repeat(64 * 1024);
        let seq = build_hook_sequence(
            "claude",
            "prompt-submit",
            &serde_json::json!({ "prompt": prompt, "session_id": "s-1" }).to_string(),
        );
        assert!(!String::from_utf8_lossy(&seq).contains("xxxx"));
        assert!(seq.len() < 200, "{} bytes", seq.len());
        let ev = round_trip(
            "claude",
            "prompt-submit",
            r#"{"prompt":"hi","session_id":"s-1"}"#,
        );
        assert_eq!(
            ev.kind,
            crate::core::cli_agent::AgentEventKind::PromptSubmit
        );
        assert_eq!(ev.message, None, "a prompt is not a message");
    }

    #[test]
    fn pi_bridge_reports_summary_fields_without_transcript_or_raw_args() {
        let prompt = "é".repeat(3000);
        let payload = serde_json::json!({
            "session_id": "pi-session",
            "mode": "json",
            "agent_pid": 4321,
            "prompt": prompt,
            "transcript_path": "/secret/transcript.jsonl",
            "agent_end": { "messages": [{ "content": "TRANSCRIPT_SECRET" }] },
            "env": { "TOKEN": "ENV_SECRET" },
        });
        let body = build_hook_body("pi", "prompt-submit", &payload.to_string());
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["mode"], "json");
        assert_eq!(parsed["agent_pid"], 4321);
        assert_eq!(parsed["session_id"], "pi-session");
        let prompt = parsed["prompt"].as_str().expect("clipped prompt");
        assert!(prompt.len() <= 4096);
        assert!(prompt.len() >= 4094);
        assert!(!body.contains("TRANSCRIPT_SECRET"));
        assert!(!body.contains("ENV_SECRET"));
        assert!(parsed.get("messages").is_none());
        assert!(parsed.get("transcript_path").is_none());
        assert!(parsed.get("env").is_none());

        let summary = "é".repeat(400);
        let tool_payload = serde_json::json!({
            "agent_pid": 4321,
            "toolName": "bash".repeat(30),
            "args": { "command": "RAW_INPUT_SECRET" },
            "tool_input": { "command": "RAW_INPUT_SECRET" },
            "tool_summary": summary,
        });
        let tool_body = build_hook_body("pi", "tool-start", &tool_payload.to_string());
        let tool: serde_json::Value = serde_json::from_str(&tool_body).unwrap();
        assert!(tool["tool_name"].as_str().unwrap().chars().count() <= 100);
        let clipped = tool["tool_summary"].as_str().unwrap();
        assert!(clipped.len() <= 512);
        assert!(clipped.len() >= 510);
        assert!(tool["summary"].is_string());
        assert!(!tool_body.contains("RAW_INPUT_SECRET"));
        assert!(tool.get("tool_input").is_none());
        assert!(tool.get("args").is_none());

        let claude_tool = build_hook_body(
            "claude",
            "tool-start",
            &serde_json::json!({
                "tool_name": "Bash",
                "tool_input": { "command": "cargo test", "token": "RAW_INPUT_SECRET" },
            })
            .to_string(),
        );
        let claude_tool: serde_json::Value = serde_json::from_str(&claude_tool).unwrap();
        assert_eq!(claude_tool["tool_name"], "Bash");
        assert_eq!(claude_tool["tool_summary"], "cargo test");
        assert_eq!(claude_tool["summary"], "cargo test");
        assert!(!claude_tool.to_string().contains("RAW_INPUT_SECRET"));

        let reply = serde_json::json!({
            "summary": "r".repeat(700),
            "agent_pid": 4321,
            "agent_end": { "messages": ["DROP"] },
        });
        let reply_body = build_hook_body("pi", "stop", &reply.to_string());
        let reply_value: serde_json::Value = serde_json::from_str(&reply_body).unwrap();
        assert_eq!(reply_value["summary"].as_str().unwrap().len(), 512);
        assert!(!reply_body.contains("DROP"));
        assert!(!reply_body.contains("messages"));
    }

    #[test]
    fn a_pi_run_says_how_its_calls_went_and_what_it_came_to() {
        use crate::core::agent_session::ActivityCall;
        let end = |more: serde_json::Value| {
            let mut payload = serde_json::json!({
                "session_id": "s", "agent_pid": 4321,
                "tool_name": "bash", "tool_use_id": "call-1",
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            report_of("pi", "tool-end", &payload).call.unwrap()
        };
        let call = ActivityCall {
            id: Some("call-1".into()),
            ..ActivityCall::default()
        };
        assert_eq!(
            end(serde_json::json!({ "is_error": false, "duration_ms": 8, "error": "RAW" })),
            ActivityCall {
                failed: Some(false),
                duration_ms: Some(8),
                ..call.clone()
            },
            "what a call that went well printed stays in Pi"
        );
        assert_eq!(
            end(serde_json::json!({ "is_error": true, "error": "exited with code 1" })),
            ActivityCall {
                failed: Some(true),
                error: Some("exited with code 1".into()),
                ..call.clone()
            }
        );
        // A Pi that does not say how it went.
        assert_eq!(end(serde_json::json!({})), call);
        // A bridge from before it was asked.
        let old = serde_json::json!({ "session_id": "s", "tool_name": "bash" });
        assert_eq!(report_of("pi", "tool-end", &old).call, None);

        let reply = "# Answer\n\n".to_string() + &"long ".repeat(300);
        let stop = serde_json::json!({ "session_id": "s", "summary": reply, "reply": reply });
        let report = report_of("pi", "stop", &stop);
        assert!(report.summary.unwrap().len() <= 512, "the pane's readout");
        assert_eq!(report.reply.as_deref(), Some(reply.as_str()));
        let tty = build_hook_body("pi", "stop", &stop.to_string());
        let tty = tty_body("stop", &tty).unwrap();
        assert!(!tty.contains("\"reply\""), "only for the socket");
    }

    /// The bridge itself, given what Pi 1.11 gave an extension: a command that
    /// works, one that fails, a tool that fails, and an answer.
    #[cfg(unix)]
    #[test]
    fn the_pi_bridge_passes_on_failures_durations_and_the_whole_answer() {
        const EVENTS: &str =
            include_str!("../../tests/fixtures/agent_stream/pi_extension_events.jsonl");
        use std::os::unix::fs::PermissionsExt as _;
        // The bridge is TypeScript, which Node runs as it is since 22.6; CI has
        // no such Node and must still pass.
        let version = std::process::Command::new("node").arg("--version").output();
        let new_enough = version.is_ok_and(|out| {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let mut parts = text.trim().trim_start_matches('v').split('.');
            let mut part = || parts.next().and_then(|part| part.parse::<u32>().ok());
            (part(), part()) >= (Some(22), Some(6))
        });
        if !new_enough {
            eprintln!("skipped: no Node from 22.6 on the PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("hook.sh");
        // One line per report: the event, a space, the payload.
        std::fs::write(
            &hook,
            "#!/bin/sh\n{ printf '%s ' \"$3\"; cat; echo; } >> \"$TTY7_TEST_HOOK_LOG\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = FakeRemote::shared();
        let target = HookTarget {
            host: &*host,
            home: dir.path().to_path_buf(),
            exe: hook,
        };
        let bridge = dir.path().join("bridge.ts");
        std::fs::write(&bridge, pi_extension_ts(&target, HookAgent::Pi).unwrap()).unwrap();
        // Then an error and an answer that are too long, of characters that take
        // two units in a JavaScript string: a cut must not leave half of one,
        // which would make the report unreadable.
        let error = format!("x{}\nexited with code 2", "\u{1f600}错".repeat(3_000));
        let failed = serde_json::json!({ "name": "tool_execution_end", "event": {
            "toolCallId": "call-4", "toolName": "bash", "isError": true,
            "result": { "content": [{ "type": "text", "text": error }] },
        }});
        let long = serde_json::json!({ "name": "message_end", "event": { "message": {
            "role": "assistant",
            "content": [{ "type": "text", "text": format!("x{}", "\u{1f600}".repeat(10_000)) }],
        }}});
        // A command cut short of its end, of which little is left when the hook
        // has joined the blanks.
        let blanks = serde_json::json!({ "name": "tool_execution_start", "event": {
            "toolCallId": "call-5", "toolName": "bash",
            "args": { "command": format!("ls{}&& rm x", " ".repeat(2_000)) },
        }});
        let events = dir.path().join("events.jsonl");
        std::fs::write(
            &events,
            format!("{EVENTS}{failed}\n{blanks}\n{long}\n{{\"name\":\"agent_settled\",\"event\":{{}}}}\n"),
        )
        .unwrap();
        let harness = dir.path().join("harness.mjs");
        std::fs::write(
            &harness,
            r#"
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
const handlers = {};
const bridge = await import(pathToFileURL(process.argv[2]).href);
bridge.default({ on(name, fn) { handlers[name] = fn; } });
const ctx = { mode: "json", sessionManager: { getSessionId: () => "pi-1" } };
for (const line of readFileSync(process.argv[3], "utf8").trim().split("\n")) {
  const { name, event } = JSON.parse(line);
  handlers[name]?.(event, ctx);
}
"#,
        )
        .unwrap();
        let log = dir.path().join("log");
        let out = std::process::Command::new("node")
            .arg("--experimental-strip-types")
            .args([&harness, &bridge, &events])
            .env("TTY7", "1")
            .env_remove("TTY7_AGENT_INPUT")
            .env("TTY7_TEST_HOOK_LOG", &log)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let reports: Vec<_> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|line| {
                let (event, payload) = line.split_once(' ').unwrap();
                let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
                (event.to_string(), report_of("pi", event, &payload))
            })
            .collect();
        let calls: Vec<_> = reports
            .iter()
            .filter(|(event, _)| event == "tool-end")
            .map(|(_, report)| {
                let call = report.call.clone().unwrap();
                (call.id.unwrap(), call.failed, call.duration_ms, call.error)
            })
            .collect();
        let missing = "cat: missing.txt: No such file or directory";
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0], ("call-1".into(), Some(false), Some(8), None));
        assert_eq!(calls[1].0, "call-2");
        assert_eq!((calls[1].1, calls[1].2), (Some(true), Some(7)));
        let error = calls[1].3.as_deref().unwrap();
        assert!(error.starts_with(missing) && error.ends_with("exited with code 1"));
        assert_eq!(calls[2].1, Some(true));
        assert!(calls[2].3.as_deref().unwrap().starts_with("ENOENT"));
        let error = calls[3].3.as_deref().unwrap();
        assert!(error.starts_with('…') && !error.contains('\u{fffd}'));
        assert!(error.len() > 450 && error.ends_with("错 exited with code 2"));
        let started: Vec<_> = reports
            .iter()
            .filter(|(event, _)| event == "tool-start")
            .map(|(_, report)| report.call.clone().and_then(|call| call.id).unwrap())
            .collect();
        assert_eq!(started, ["call-1", "call-2", "call-3", "call-5"]);
        let summaries: Vec<_> = reports
            .iter()
            .filter(|(event, _)| event == "tool-start")
            .map(|(_, report)| report.tool_summary.clone().unwrap())
            .collect();
        assert_eq!(summaries[3], "ls …");
        assert!(!summaries[0].ends_with('…'), "{}", summaries[0]);
        let replies: Vec<_> = reports
            .iter()
            .filter_map(|(_, report)| report.reply.clone())
            .collect();
        assert_eq!(replies.len(), 2);
        assert!(replies[0].contains("**do not exist**"), "{}", replies[0]);
        assert!(replies[1].len() > 8000 && replies[1].ends_with('…'));
        assert!(reports.iter().all(|(_, report)| report.session_id.is_none()
            || report.session_id.as_deref() == Some("pi-1")));
    }

    #[test]
    fn claude_subagent_fields_map_and_preserve_pane_fields() {
        let payload = serde_json::json!({
            "session_id": "s-1",
            "source": "startup",
            "permission_mode": "plan",
            "model": "claude-opus-5-5",
            "effort": { "level": "high" },
            "agent_id": "agent-001",
            "agent_type": "Explore",
            "isSidechain": true,
            "CLAUDE_PID": "4242",
            "tool_name": "Read",
            "tool_summary": "x".repeat(600),
            "tool_input": { "secret": "RAW_TOOL_INPUT_SECRET" },
            "transcript_path": "/secret/transcript",
            "last_assistant_message": "y".repeat(600),
            "agent_end": { "messages": ["DROP"] },
        });
        let body = build_hook_body("claude", "subagent-start", &payload.to_string());
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["agent_id"], "agent-001");
        assert_eq!(parsed["agent_type"], "Explore");
        assert_eq!(parsed["is_sidechain"], true);
        assert_eq!(parsed["isSidechain"], true);
        assert_eq!(parsed["agent_pid"], 4242);
        assert_eq!(parsed["source"], "startup");
        assert_eq!(parsed["permission_mode"], "plan");
        assert_eq!(parsed["model"], "claude-opus-5-5");
        assert_eq!(parsed["effort"], "high");
        assert_eq!(parsed["tool_name"], "Read");
        assert_eq!(parsed["tool_summary"].as_str().unwrap().len(), 512);
        assert_eq!(parsed["summary"].as_str().unwrap().len(), 512);
        assert!(!body.contains("RAW_TOOL_INPUT_SECRET"));
        assert!(!body.contains("DROP"));
        assert!(parsed.get("tool_input").is_none());
        assert!(parsed.get("transcript_path").is_none());
        assert!(parsed.get("messages").is_none());

        assert_eq!(
            hook_agent_pid_from("claude", &serde_json::json!({}), || Some("5151".into())),
            Some(5151)
        );
        assert_eq!(
            hook_agent_pid_from("pi", &serde_json::json!({}), || Some("5151".into())),
            None
        );
        assert_eq!(
            hook_agent_pid_from(
                "claude",
                &serde_json::json!({ "CLAUDE_PID": "6161" }),
                || None
            ),
            Some(6161)
        );

        let overlong = build_hook_body(
            "claude",
            "subagent-start",
            &serde_json::json!({
                "session_id": "s-1",
                "agent_id": "x".repeat(300),
            })
            .to_string(),
        );
        let parsed: serde_json::Value = serde_json::from_str(&overlong).unwrap();
        assert_eq!(
            parsed["agent_id"].as_str().unwrap().len(),
            300,
            "the hook bridge must not clip an identity field"
        );
    }

    /// What the daemon reads from the report of a hook with this input.
    fn report_of(
        agent: &str,
        event: &str,
        payload: &serde_json::Value,
    ) -> crate::core::agent_hook_route::HookPayload {
        let payload = payload.to_string();
        let event = effective_event(agent, event, &payload).expect("reported");
        let body = build_hook_body(agent, event, &payload);
        crate::core::agent_hook_route::parse_hook_payload(body.as_bytes()).expect("parses")
    }

    fn claude_report(
        event: &str,
        payload: &serde_json::Value,
    ) -> crate::core::agent_hook_route::HookPayload {
        report_of("claude", event, payload)
    }

    /// Hooks as Codex 0.179 ran them, with other ids and paths: a subagent does
    /// two things, is done, and gets more to do.
    const CODEX_SUBAGENT_HOOKS: &str =
        include_str!("../../tests/fixtures/agent_stream/codex_subagent_hooks.jsonl");
    /// The start of the file that subagent's thread is recorded in.
    const CODEX_SUBAGENT_ROLLOUT: &str =
        include_str!("../../tests/fixtures/agent_stream/codex_subagent_rollout.jsonl");

    #[test]
    fn a_codex_subagent_says_its_name_what_it_does_and_what_it_answers() {
        use crate::core::agent_session::ActivityCall;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("child.jsonl"), CODEX_SUBAGENT_ROLLOUT).unwrap();
        // As JSON, for a path with backslashes in it.
        let at = serde_json::to_string(&dir.path().display().to_string()).unwrap();
        let hooks = CODEX_SUBAGENT_HOOKS.replace("@DIR@", at.trim_matches('"'));
        let (mut calls, mut replies, mut named) = (Vec::new(), Vec::new(), Vec::new());
        for line in hooks.lines() {
            let hook: serde_json::Value = serde_json::from_str(line).unwrap();
            let (event, payload) = (hook["event"].as_str().unwrap(), &hook["payload"]);
            let subagent = payload.get("agent_id").is_some();
            let Some(effective) = effective_event("codex", event, &payload.to_string()) else {
                assert!(event == "tool-start" && !subagent, "{line}");
                continue;
            };
            let body = build_hook_body("codex", effective, &payload.to_string());
            for secret in ["ciphertext", "hello world\\n", "INSTRUCTIONS"] {
                assert!(!body.contains(secret), "{secret} in {body}");
            }
            let report = report_of("codex", event, payload);
            assert_eq!(report.agent_id.is_some(), subagent);
            assert_eq!(report.agent_type, None, "`default` says nothing");
            named.extend(report.launched);
            replies.extend(report.reply);
            if let Some(call) = report.call {
                calls.push((report.tool_summary.unwrap(), call));
            }
        }
        assert_eq!(
            named,
            vec![HookLaunch {
                agent_id: "01a00000-0000-7000-8000-00000000cccc".into(),
                name: Some("first_step".into()),
                task: None,
                running: true,
                finished: false,
            }]
        );
        // Codex does not say whether a call failed, so neither does its report.
        let call = |command: &str, id: &str| {
            (
                command.to_string(),
                ActivityCall {
                    id: Some(id.into()),
                    ..ActivityCall::default()
                },
            )
        };
        assert_eq!(
            calls,
            vec![
                call("cat a.txt", "call-3"),
                call("cat a.txt", "call-3"),
                call("cat missing.txt", "call-4"),
                call("cat missing.txt", "call-4"),
                call("cat b.txt", "call-6"),
                call("cat b.txt", "call-6"),
            ]
        );
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[1], "`b.txt` returned `second file`.");
    }

    #[test]
    fn a_codex_subagents_name_is_read_only_from_a_record_of_that_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("child.jsonl");
        let name_with = |record: &str| {
            std::fs::write(&file, record).unwrap();
            let start = serde_json::json!({
                "session_id": "main",
                "agent_id": "a1",
                "agent_type": "reviewer",
                "transcript_path": file,
            });
            let report = report_of("codex", "subagent-start", &start);
            assert_eq!(report.agent_type.as_deref(), Some("reviewer"));
            report.launched.and_then(|launched| launched.name)
        };
        let record = |meta: serde_json::Value| {
            serde_json::json!({ "type": "session_meta", "payload": meta }).to_string()
        };
        let named = record(serde_json::json!({ "id": "a1", "agent_path": "/root/look/closer/" }));
        assert_eq!(name_with(&named).as_deref(), Some("closer"));
        // Only the first line counts, and it is enough without a newline too.
        assert_eq!(
            name_with(&format!("{named}\n{{\"cut off")).as_deref(),
            Some("closer")
        );
        // Older or newer records may have it in the other place, or no path.
        let nested = |more: serde_json::Value| {
            record(serde_json::json!({
                "id": "a1",
                "source": { "subagent": { "thread_spawn": more } },
            }))
        };
        assert_eq!(
            name_with(&nested(serde_json::json!({ "agent_path": "/root/deep" }))).as_deref(),
            Some("deep")
        );
        assert_eq!(
            name_with(&nested(
                serde_json::json!({ "agent_path": "/", "agent_nickname": "Huygens" })
            ))
            .as_deref(),
            Some("Huygens")
        );
        for other in [
            record(serde_json::json!({ "id": "a2", "agent_path": "/root/other" })),
            record(serde_json::json!({ "agent_path": "/root/nobody" })),
            record(serde_json::json!({ "id": "a1" })),
            named.replace("session_meta", "response_item"),
            format!("\n{named}"),
            String::new(),
            "not json".into(),
        ] {
            assert_eq!(name_with(&other), None, "{other}");
        }

        // The start is reported whatever becomes of the file.
        for path in [
            serde_json::json!(dir.path().join("missing.jsonl")),
            serde_json::json!(dir.path()),
            serde_json::json!(null),
        ] {
            let start = serde_json::json!({
                "session_id": "main", "agent_id": "a1", "transcript_path": path,
            });
            let report = report_of("codex", "subagent-start", &start);
            assert_eq!(report.agent_id.as_deref(), Some("a1"));
            assert_eq!(report.launched, None, "{path}");
        }
    }

    /// Nobody may ever write to a pipe, and Codex waits for its hooks.
    #[cfg(unix)]
    #[test]
    fn a_codex_record_that_is_a_pipe_does_not_hold_the_hook() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("child.jsonl");
        let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(first_line(&pipe)));
        let read = rx.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(read.expect("it came back"), None);
    }

    #[test]
    fn a_claude_launch_names_the_subagent_and_its_task() {
        let launch = |response: serde_json::Value| {
            serde_json::json!({
                "session_id": "main",
                "tool_name": "Agent",
                "tool_use_id": "toolu_1",
                "tool_input": {
                    "description": "Check the parser",
                    "prompt": "Read parser.rs.\n\nReport what is wrong.",
                    "subagent_type": "general-purpose",
                },
                "tool_response": response,
            })
        };
        let background = claude_report(
            "tool-complete",
            &launch(serde_json::json!({
                "isAsync": true,
                "status": "async_launched",
                "agentId": "a1",
                "description": "Check the parser",
                "prompt": "Read parser.rs.\n\nReport what is wrong.",
                "outputFile": "/secret/a1.output",
            })),
        );
        let expected = HookLaunch {
            agent_id: "a1".into(),
            name: Some("Check the parser".into()),
            task: Some("Read parser.rs.\n\nReport what is wrong.".into()),
            running: true,
            finished: false,
        };
        assert_eq!(background.launched, Some(expected.clone()));
        let call = background.call.expect("which call it was");
        assert_eq!(call.description, None, "the pane shows its own calls");
        assert_eq!(background.agent_id, None);

        // In the foreground the tool returns with the subagent's answer, and
        // what it was asked is only in the input.
        let foreground = claude_report(
            "tool-complete",
            &launch(serde_json::json!({
                "status": "completed",
                "agentId": "a1",
                "content": [{ "type": "text", "text": "ANSWER" }],
            })),
        );
        assert_eq!(
            foreground.launched,
            Some(HookLaunch {
                running: false,
                finished: true,
                ..expected.clone()
            })
        );
        // Neither at work here nor over, as far as this result goes.
        let elsewhere = claude_report(
            "tool-complete",
            &launch(serde_json::json!({ "status": "teammate_spawned", "agentId": "a1" })),
        );
        let elsewhere = elsewhere.launched.unwrap();
        assert!(!elsewhere.running && !elsewhere.finished);

        // A subagent that launches one says who it is itself as well.
        let mut nested = launch(serde_json::json!({
            "status": "async_launched",
            "agentId": "a2",
        }));
        nested["agent_id"] = "a1".into();
        let nested = claude_report("tool-complete", &nested);
        assert_eq!(nested.agent_id.as_deref(), Some("a1"));
        assert_eq!(nested.launched.unwrap().agent_id, "a2");

        // Any other tool, a launch without an id, and one with an id that
        // breaks the identity rules launch nothing.
        let mut other = launch(serde_json::json!({ "agentId": "a1" }));
        other["tool_name"] = "Bash".into();
        for payload in [
            other,
            launch(serde_json::json!({ "status": "async_launched" })),
            launch(serde_json::json!("Error: no such agent type")),
            launch(serde_json::json!({ "agentId": "x".repeat(300) })),
        ] {
            assert_eq!(
                claude_report("tool-complete", &payload).launched,
                None,
                "{payload}"
            );
        }
    }

    #[test]
    fn the_end_of_a_claude_turn_says_what_still_runs_in_the_background() {
        let stop = |more: serde_json::Value| {
            let mut payload = serde_json::json!({ "session_id": "main" });
            for (key, value) in more.as_object().unwrap() {
                payload[key] = value.clone();
            }
            payload
        };
        let task = |id: &str, kind: &str| {
            serde_json::json!({
                "id": id, "type": kind, "status": "running",
                "description": "SECRET", "command": "SECRET",
            })
        };
        let tasks = serde_json::json!([
            task("b1", "shell"),
            task("a1", "subagent"),
            task("m1", "monitor"),
            task("c1", "MCP task"),
            // Has subagents of its own, which it is not listed with.
            task("w1", "workflow"),
        ]);
        let all = stop(serde_json::json!({ "background_tasks": tasks }));
        let before = crate::daemon::agent_sessions::system_now_ms();
        let background = claude_report("stop", &all).background.unwrap();
        assert_eq!(background.ids, ["a1", "w1"]);
        let after = crate::daemon::agent_sessions::system_now_ms();
        assert!((before..=after).contains(&background.at_ms));
        let body = build_hook_body("claude", "stop", &all.to_string());
        assert!(!body.contains("SECRET"), "{body}");
        let tty = tty_body("stop", &body).unwrap();
        assert!(!tty.contains("background"), "{tty}");

        for (tasks, expected) in [
            (serde_json::json!([]), Some(0)),
            (serde_json::json!([task("b1", "shell")]), Some(0)),
            // One that cannot be named: the rest is not all there is.
            (
                serde_json::json!([task("a1", "subagent"), { "type": "subagent" }]),
                None,
            ),
            (serde_json::json!(null), None),
        ] {
            let payload = stop(serde_json::json!({ "background_tasks": tasks }));
            assert_eq!(
                claude_report("stop", &payload)
                    .background
                    .map(|background| background.ids.len()),
                expected,
                "{payload}"
            );
        }
        // An older Claude does not say.
        let silent = stop(serde_json::json!({}));
        assert_eq!(claude_report("stop", &silent).background, None);
        // A subagent's own end has the list of the session it belongs to, with
        // the subagent still on it.
        let subagent = stop(serde_json::json!({
            "agent_id": "a1", "background_tasks": [task("a1", "subagent")],
        }));
        assert_eq!(claude_report("subagent-stop", &subagent).background, None);
        assert_eq!(claude_report("stop", &subagent).background, None);
    }

    #[test]
    fn a_claude_subagents_calls_say_what_for_how_long_and_whether_they_failed() {
        use crate::core::agent_session::ActivityCall;
        let payload = serde_json::json!({
            "session_id": "main",
            "agent_id": "a1",
            "tool_name": "Bash",
            "tool_use_id": "toolu_1",
            "tool_input": {
                "command": "cd /repo && cargo test",
                "description": "Run the unit tests",
            },
            "tool_response": { "stdout": "RAW_OUTPUT" },
            "duration_ms": 4200,
            "error": "Exit code 101\nRAW",
        });
        let started = claude_report("tool-start", &payload);
        let call = ActivityCall {
            id: Some("toolu_1".into()),
            description: Some("Run the unit tests".into()),
            duration_ms: Some(4200),
            ..ActivityCall::default()
        };
        assert_eq!(started.call, Some(call.clone()));
        assert_eq!(
            started.tool_summary.as_deref(),
            Some("cd /repo && cargo test")
        );

        let done = claude_report("tool-complete", &payload);
        assert_eq!(
            done.call,
            Some(ActivityCall {
                failed: Some(false),
                ..call.clone()
            })
        );
        let failed = claude_report("tool-failed", &payload);
        assert_eq!(
            failed.event,
            crate::core::agent_hook_route::HookEventName::ToolComplete,
            "a daemon that knows no failures still sees the call end"
        );
        let call = failed.call.unwrap();
        assert_eq!(call.failed, Some(true));
        assert!(call.error.unwrap().starts_with("Exit code 101"));

        // The summary is the description already where there is nothing else.
        let plain = claude_report(
            "tool-start",
            &serde_json::json!({
                "session_id": "main",
                "agent_id": "a1",
                "tool_name": "Agent",
                "tool_input": { "description": "Look around", "prompt": "RAW_PROMPT" },
            }),
        );
        assert_eq!(plain.tool_summary.as_deref(), Some("Look around"));
        assert_eq!(plain.call, None);

        for event in ["tool-complete", "tool-start", "tool-failed"] {
            let body = build_hook_body("claude", event, &payload.to_string());
            assert!(!body.contains("RAW_OUTPUT"), "{event}: {body}");
        }
    }

    #[test]
    fn what_a_claude_subagent_hands_back_is_reported_whole() {
        let answer = format!("Found it.\n\n{}", "x".repeat(2000));
        let stop = |agent: Option<&str>, text: &str| {
            let mut payload = serde_json::json!({
                "session_id": "main",
                "agent_type": "Explore",
                "agent_transcript_path": "/secret/a1.jsonl",
                "last_assistant_message": text,
            });
            if let Some(agent) = agent {
                payload["agent_id"] = agent.into();
            }
            payload
        };
        let report = claude_report("subagent-stop", &stop(Some("a1"), &answer));
        assert_eq!(report.reply.as_deref(), Some(answer.as_str()));
        assert_eq!(
            claude_report("subagent-stop", &stop(Some("a1"), " ")).reply,
            None
        );

        // Cut where the log cuts, and marked so that it does not pass for all.
        let long = claude_report("subagent-stop", &stop(Some("a1"), &"é".repeat(9000)));
        let long = long.reply.unwrap();
        assert!(long.len() <= crate::core::agent_session::MAX_AGENT_SESSION_REPLY_BYTES);
        assert!(long.ends_with('…'));

        let handed = claude_report(
            "tool-complete",
            &serde_json::json!({
                "session_id": "main",
                "agent_id": "a1",
                "tool_name": "SubagentHandback",
                "tool_input": { "message": answer },
            }),
        );
        assert_eq!(handed.reply.as_deref(), Some(answer.as_str()));

        // The pane's own agent answers in the pane.
        let own = build_hook_body("claude", "stop", &stop(None, &answer).to_string());
        assert!(!own.contains("\"reply\""), "{own}");
    }

    #[test]
    fn the_tty_fallback_carries_nothing_of_a_subagents_task_or_answer() {
        let launch = build_hook_body(
            "claude",
            "tool-complete",
            &serde_json::json!({
                "session_id": "main",
                "agent_id": "a1",
                "tool_name": "Agent",
                "tool_use_id": "toolu_1",
                "tool_input": { "description": "SECRET_NAME", "prompt": "SECRET_TASK" },
                "tool_response": { "agentId": "a2", "status": "async_launched" },
            })
            .to_string(),
        );
        let stop = build_hook_body(
            "claude",
            "subagent-stop",
            &serde_json::json!({
                "session_id": "main",
                "agent_id": "a1",
                "last_assistant_message": "SECRET_ANSWER",
            })
            .to_string(),
        );
        assert!(launch.contains("SECRET_TASK") && stop.contains("SECRET_ANSWER"));
        for body in [launch, stop] {
            let tty = tty_body("tool-complete", &body).unwrap();
            assert!(!tty.contains("SECRET"), "{tty}");
            let sent: serde_json::Value = serde_json::from_str(&tty).unwrap();
            assert_eq!(sent["session_id"], "main");
            assert_eq!(sent["agent_id"], "a1");
        }

        // The pane would count its subagent's failure as a call of its own.
        let failure = serde_json::json!({
            "session_id": "main", "agent_id": "a1", "tool_name": "Bash", "error": "no",
        });
        let failed = build_hook_body("claude", TOOL_FAILED, &failure.to_string());
        assert_eq!(tty_body(TOOL_FAILED, &failed), None);
    }

    #[test]
    fn trace_env_values_suppress_hooks() {
        use std::ffi::OsStr;
        for value in ["1", "true", " TRUE "] {
            assert!(trace_value_suppresses(OsStr::new(value)), "{value}");
        }
        for value in ["0", "false", "", "yes"] {
            assert!(!trace_value_suppresses(OsStr::new(value)), "{value}");
        }
    }

    #[test]
    fn hook_runner_returns_immediately_when_traced() {
        const CHILD_ENV: &str = "TTY7_TEST_HOOK_TRACED_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            run_agent_hook("claude", "stop");
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "core::agent_hooks::tests::hook_runner_returns_immediately_when_traced",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(TTY7_ENV_MARKER, "1")
            .env(TTY7_TRACED_ENV, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn traced hook child");
        // Keep the pipe open: without the early return the hook blocks reading
        // stdin until EOF instead of exiting at once.
        let _stdin = child.stdin.take();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("traced hook runner did not return before reading stdin");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn claude_subagent_hooks_install_and_old_installs_are_outdated() {
        let host = FakeRemote::shared();
        let base =
            std::env::temp_dir().join(format!("tty7-claude-subagent-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let path = HookAgent::Claude.target_path(&target);
        install_hooks(&target, HookAgent::Claude).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Claude),
            HooksState::Installed
        );
        let installed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (hook, sentinel) in [
            ("SubagentStart", "subagent-start"),
            ("SubagentStop", "subagent-stop"),
            ("PostToolUseFailure", "tool-failed"),
            ("PostToolBatch", "tool-batch-end"),
            ("Interrupt", "interrupted"),
        ] {
            let command = target.hook_command(HookAgent::Claude, sentinel);
            assert!(
                installed["hooks"][hook]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| {
                        marker_command(entry, "agent-hook claude") == Some(command.as_str())
                    }),
                "{hook} carries the tty7 hook"
            );
        }

        // An installation from before one of them was reported.
        for hook in ["PostToolUseFailure", "PostToolBatch", "Interrupt"] {
            let mut old = installed.clone();
            old["hooks"].as_object_mut().unwrap().remove(hook);
            std::fs::write(&path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
            assert_eq!(
                hooks_state(&target, HookAgent::Claude),
                HooksState::Outdated,
                "{hook}"
            );
        }

        // A pre-Phase-2c installation has none of the subagent hooks.
        let mut old = installed.clone();
        old["hooks"]
            .as_object_mut()
            .unwrap()
            .remove("SubagentStart");
        old["hooks"].as_object_mut().unwrap().remove("SubagentStop");
        std::fs::write(&path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Claude),
            HooksState::Outdated
        );
        install_hooks(&target, HookAgent::Claude).expect("reinstall succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Claude),
            HooksState::Installed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pi_bridge_carries_child_fields_and_events() {
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, PathBuf::from("/home/me"));
        let bridge = pi_extension_ts(&target, HookAgent::Pi).expect("pi bridge builds");
        for needle in [
            "process.pid",
            "agent_pid",
            "mode",
            "before_agent_start",
            "tool_execution_start",
            "tool_execution_end",
            "tool_name",
            "tool_summary",
            "summary",
            "message_end",
            "agent_settled",
            "session_shutdown",
            "ui_prompt_start",
            "ui_prompt_end",
            "lastReply",
            "tool_use_id: ev.toolCallId",
            "is_error: ev.isError",
            "? errorText(ev)",
            "duration_ms: ev.durationMs",
            "summary: summarized(reply, 2048), reply }",
        ] {
            assert!(bridge.contains(needle), "pi bridge contains {needle}");
        }
        assert!(
            !bridge.contains("messages"),
            "the bridge never forwards Pi transcript messages"
        );
        assert!(
            !bridge.contains("transcript"),
            "the bridge never forwards a transcript"
        );
        let host = FakeRemote::shared();
        let base =
            std::env::temp_dir().join(format!("tty7-pi-template-outdated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let path = HookAgent::Pi.target_path(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let expected = pi_extension_ts(&target, HookAgent::Pi).expect("pi bridge builds");
        let old = expected.replace("before_agent_start", "old_before_agent_start");
        assert_ne!(old, expected);
        std::fs::write(&path, old).unwrap();
        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Outdated);
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Installed);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let ev = round_trip(
            "gemini",
            "permission-request",
            &serde_json::json!({ "message": "允许".repeat(1000) }).to_string(),
        );
        let message = ev.message.unwrap();
        assert_eq!(message.chars().count(), MESSAGE_MAX);
        assert!(message.ends_with('…'), "{message}");
        assert_eq!(clip_chars_with_mark("short", MESSAGE_MAX), "short");
    }

    #[test]
    fn grok_run_hooks_are_relabeled_to_grok() {
        assert_eq!(effective_agent("claude", true), "grok");
        assert_eq!(effective_agent("grok", true), "grok");
        assert_eq!(effective_agent("claude", false), "claude");
        assert_eq!(effective_agent("grok", false), "grok");
    }

    #[test]
    fn raw_sdk_hook_names_map_to_the_sentinel_vocabulary() {
        use crate::core::cli_agent::{AgentEventKind, parse_agent_event_body};

        assert_eq!(
            effective_event("pi", "agent_settled", r#"{"last_reply":"done"}"#),
            Some("stop")
        );
        assert_eq!(
            effective_event("pi", "tool_execution_start", r#"{"toolName":"Run"}"#),
            Some("tool-start")
        );
        assert_eq!(
            effective_event("pi", "tool_execution_end", r#"{"toolName":"Run"}"#),
            Some("tool-end")
        );
        let body = build_hook_body("pi", "stop", r#"{"last_reply":"done"}"#);
        let event = parse_agent_event_body(body.as_bytes()).unwrap();
        assert_eq!(event.kind, AgentEventKind::Stop);
        assert_eq!(
            parse_agent_event_body(br#"{"event":"agent_settled","agent":"pi"}"#)
                .unwrap()
                .kind,
            AgentEventKind::Stop
        );
        assert_eq!(
            parse_agent_event_body(br#"{"event":"tool_execution_start","agent":"pi"}"#)
                .unwrap()
                .kind,
            AgentEventKind::ToolStart
        );
        assert_eq!(
            parse_agent_event_body(br#"{"event":"tool_execution_end","agent":"pi"}"#)
                .unwrap()
                .kind,
            AgentEventKind::ToolEnd
        );
    }

    #[test]
    fn tool_start_only_speaks_for_question_tools() {
        for (agent, tool) in [
            ("claude", "AskUserQuestion"),
            ("codex", "request_user_input"),
        ] {
            let input = format!(r#"{{"tool_name":"{tool}","tool_input":{{}}}}"#);
            assert_eq!(
                effective_event(agent, "tool-start", &input),
                Some("question-asked"),
                "{agent} {tool}"
            );
        }
        for input in [
            r#"{"tool_name":"Bash"}"#,
            r#"{"tool_name":"shell","tool_use_id":"call-1"}"#,
            "{}",
            "not json",
        ] {
            assert_eq!(
                effective_event("codex", "tool-start", input),
                None,
                "{input}"
            );
        }
    }

    /// What the agent asks rides the event from the hook's stdin to the
    /// daemon, for the question tools and permission dialogs alike.
    #[test]
    fn the_hook_reports_what_the_agent_asks() {
        use crate::core::cli_agent::{AgentEventKind, AgentPromptKind};

        let ask = serde_json::json!({
            "session_id": "s-1",
            "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion",
            "tool_use_id": "toolu_1",
            "tool_input": {"questions": [{
                "question": "Which one?", "header": "Pick", "multiSelect": false,
                "options": [{"label": "A", "description": "first"}, {"label": "B", "description": "second"}]
            }]},
        })
        .to_string();
        let event = effective_event("claude", "tool-start", &ask).unwrap();
        let ev = round_trip("claude", event, &ask);
        assert_eq!(ev.kind, AgentEventKind::QuestionAsked);
        let prompt = ev.prompt.expect("a prompt");
        assert_eq!(prompt.id, "toolu_1");
        assert!(
            matches!(prompt.kind, AgentPromptKind::Question { ref questions } if questions[0].options.len() == 2)
        );

        let bash = serde_json::json!({
            "session_id": "c-1", "turn_id": "t-1", "hook_event_name": "PermissionRequest",
            "tool_name": "Bash", "tool_input": {"command": "cargo test"},
        })
        .to_string();
        let ev = round_trip("codex", "permission-request", &bash);
        let prompt = ev.prompt.expect("a prompt");
        assert!(prompt.id.starts_with("tty7-"), "{}", prompt.id);
        assert!(
            matches!(prompt.kind, AgentPromptKind::Permission { ref summary, .. } if summary == "cargo test")
        );

        // Events that open nothing carry nothing, whatever the payload holds.
        assert_eq!(round_trip("claude", "tool-complete", &ask).prompt, None);
        assert_eq!(round_trip("claude", "stop", &ask).prompt, None);
    }

    /// A prompt too big for the tty is left off the sequence there, and the
    /// status still goes through; the daemon's socket takes it whole.
    #[test]
    fn the_tty_fallback_drops_a_prompt_too_big_for_it() {
        let options: Vec<_> = (0..10)
            .map(|i| serde_json::json!({"label": format!("option {i}"), "description": "d".repeat(300)}))
            .collect();
        let questions: Vec<_> = (0..4)
            .map(|_| serde_json::json!({"question": "q".repeat(400), "options": options}))
            .collect();
        let ask = serde_json::json!({
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": questions},
        })
        .to_string();
        let body = build_hook_body("claude", "question-asked", &ask);
        assert!(body.len() > TTY_BODY_MAX);
        let ev = crate::core::cli_agent::parse_agent_event_body(body.as_bytes()).unwrap();
        assert!(ev.prompt.is_some(), "the socket carries all of it");

        let tty = tty_body("question-asked", &body).unwrap();
        assert!(tty.len() <= TTY_BODY_MAX);
        let ev = crate::core::cli_agent::parse_agent_event(
            &hook_sequence(&tty)[2..hook_sequence(&tty).len() - 1],
        )
        .unwrap();
        assert_eq!(
            ev.kind,
            crate::core::cli_agent::AgentEventKind::QuestionAsked
        );
        assert_eq!(ev.prompt, None);

        let small = build_hook_body(
            "claude",
            "permission-request",
            r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#,
        );
        let sent = tty_body("permission-request", &small).unwrap();
        let mut small: serde_json::Value = serde_json::from_str(&small).unwrap();
        small.as_object_mut().unwrap().remove("operation");
        let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent, small, "a prompt that fits stays");
    }

    /// Whoever answers a request is shown all of it; the terminal, which only
    /// takes the status, never gets it.
    #[test]
    fn a_request_that_can_be_answered_carries_all_it_asks_for() {
        use crate::core::agent_hook_route::parse_hook_payload;

        let command = format!("cd build &&\n\tmake {}\nrm -r old", "A=1 ".repeat(200));
        let bash = serde_json::json!({
            "session_id": "s-1", "tool_name": "Bash", "tool_input": {"command": command},
        });
        for agent in ["claude", "codex"] {
            let body = build_hook_body(agent, "permission-request", &bash.to_string());
            let operation = parse_hook_payload(body.as_bytes())
                .unwrap()
                .operation
                .expect("an operation");
            assert_eq!(operation.tool, "Bash");
            assert_eq!(operation.text, format!("command:\n{command}"));
            assert!(operation.complete);

            let mut of_a_subagent = bash.clone();
            of_a_subagent["agent_id"] = "a-1".into();
            for payload in [&bash, &of_a_subagent] {
                let body = build_hook_body(agent, "permission-request", &payload.to_string());
                let tty = tty_body("permission-request", &body).unwrap();
                assert!(!tty.contains("rm -r old"), "{tty}");
                assert!(!tty.contains("operation"), "{tty}");
            }
        }

        // Nobody can answer these from here.
        for (agent, event) in [("pi", "permission-request"), ("claude", "tool-start")] {
            let body = build_hook_body(agent, event, &bash.to_string());
            assert!(!body.contains("rm -r old"), "{agent} {event}: {body}");
        }

        // A report that says nothing of it, or something else by the name.
        for operation in [serde_json::Value::Null, serde_json::json!("ls")] {
            let mut body: serde_json::Value = serde_json::from_str(&build_hook_body(
                "claude",
                "permission-request",
                &bash.to_string(),
            ))
            .unwrap();
            body["operation"] = operation;
            let payload = parse_hook_payload(body.to_string().as_bytes()).unwrap();
            assert_eq!(payload.operation, None);
            assert!(payload.decision_via_hook, "the rest of the report stands");
        }
    }

    #[test]
    fn claude_and_codex_report_permission_prompts_first_hand() {
        for events in [CLAUDE_HOOK_EVENTS, CODEX_HOOK_EVENTS] {
            for (hook, sentinel) in [
                ("PermissionRequest", "permission-request"),
                ("PreToolUse", "tool-start"),
                ("PostToolUse", "tool-complete"),
            ] {
                assert!(events.contains(&(hook, sentinel)), "{hook}");
            }
        }
    }

    #[test]
    fn every_installed_event_parses_as_a_sentinel_kind() {
        use crate::core::cli_agent::parse_agent_event;

        let mut events: Vec<&str> = CLAUDE_HOOK_EVENTS
            .iter()
            .chain(CODEX_HOOK_EVENTS)
            .chain(TRAE_CODE_HOOK_EVENTS)
            .chain(GEMINI_HOOK_EVENTS)
            .chain(DROID_HOOK_EVENTS)
            .chain(QODER_HOOK_EVENTS)
            .chain(QWEN_HOOK_EVENTS)
            .chain(GOOSE_HOOK_EVENTS)
            .chain(KIMI_HOOK_EVENTS)
            .chain(CRUSH_HOOK_EVENTS)
            .chain(CODEBUDDY_HOOK_EVENTS)
            .chain(CURSOR_HOOK_EVENTS)
            .map(|(_, e)| *e)
            .chain(GROK_HOOK_EVENTS.iter().map(|(_, e, _)| *e))
            // Never sent as itself for some agents: `effective_event` turns
            // tool-start into a question or keeps it for Pi, but the parser
            // accepts the sentinel itself as well for additive routing.
            .collect();
        events.extend([
            "prompt-submit",
            "permission-request",
            "stop",
            "session-end",
            "session-start",
            "tool-start",
            "tool-end",
            "subagent-start",
            "subagent-stop",
        ]);
        for event in events {
            let seq = build_hook_sequence("codex", event, "{}");
            let ev = parse_agent_event(&seq[2..seq.len() - 1])
                .unwrap_or_else(|| panic!("event {event:?} must parse"));
            let kind_json = serde_json::to_value(ev.kind).unwrap();
            // Said with more detail in the rest of the report.
            let sent = match event {
                TOOL_FAILED => "tool-end",
                INTERRUPTED => "stop",
                _ => event,
            };
            assert_eq!(kind_json, serde_json::Value::String(sent.to_string()));
        }
    }

    #[test]
    fn a_remote_hook_names_the_server_its_own_installer_placed() {
        let host = FakeRemote::shared();
        let dialect = crate::daemon::install::RemoteProtocol::of_this_build();
        let name = crate::daemon::install::asset::binary_name(dialect.control, dialect.protocol);

        let unix = HookTarget::remote(&*host, PathBuf::from("/home/me"));
        assert_eq!(
            unix.exe,
            PathBuf::from(format!("/home/me/.local/share/tty7/bin/{name}"))
        );

        let windows = HookTarget::remote(&*host, PathBuf::from(r"C:\Users\me"));
        assert_eq!(
            windows.exe,
            PathBuf::from(format!(r"C:\Users\me\AppData\Local\tty7\bin\{name}.exe"))
        );
    }

    #[test]
    fn the_new_hook_agents_target_the_paths_their_clis_read() {
        let host = FakeRemote::shared();
        let t = HookTarget::remote(&*host, PathBuf::from("/home/me"));

        for (agent, want) in [
            (HookAgent::Gemini, "/home/me/.gemini/settings.json"),
            (HookAgent::Droid, "/home/me/.factory/settings.json"),
            (HookAgent::Qwen, "/home/me/.qwen/settings.json"),
            (HookAgent::TraeCode, "/home/me/.trae/cli/hooks.json"),
            (
                HookAgent::Goose,
                "/home/me/.agents/plugins/tty7/hooks/hooks.json",
            ),
            (HookAgent::Kimi, "/home/me/.kimi-code/config.toml"),
            (HookAgent::QoderCLI, "/home/me/.qoder/settings.json"),
            (HookAgent::QoderCLICn, "/home/me/.qoder-cn/settings.json"),
            (HookAgent::Crush, "/home/me/.config/crush/crush.json"),
            (HookAgent::CodeBuddy, "/home/me/.codebuddy/settings.json"),
            (HookAgent::Cursor, "/home/me/.cursor/hooks.json"),
            (HookAgent::Empryo, "/home/me/.empryo/hooks.json"),
            (HookAgent::Jcode, "/home/me/.jcode/config.toml"),
            (
                HookAgent::PrimeAgent,
                "/home/me/.prime/agent/extensions/tty7/index.ts",
            ),
        ] {
            assert_eq!(
                agent.target_path(&t),
                PathBuf::from(want),
                "{} writes somewhere its CLI does not read",
                agent.slug()
            );
        }

        let dir = std::env::temp_dir().join(format!("tty7-new-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = HookTarget::remote(&*host, dir.clone());

        for agent in [
            HookAgent::Gemini,
            HookAgent::Droid,
            HookAgent::Qwen,
            HookAgent::Goose,
            HookAgent::Kimi,
            HookAgent::QoderCLI,
            HookAgent::QoderCLICn,
            HookAgent::Crush,
            HookAgent::CodeBuddy,
            HookAgent::Cursor,
        ] {
            assert_eq!(hooks_state(&real, agent), HooksState::NotInstalled);
            install_hooks(&real, agent).unwrap_or_else(|e| panic!("{}: {e}", agent.slug()));
            assert_eq!(
                hooks_state(&real, agent),
                HooksState::Installed,
                "{} does not read back what it wrote",
                agent.slug()
            );
            let written = std::fs::read_to_string(agent.target_path(&real)).unwrap();
            assert!(
                written.contains(&format!("agent-hook {}", agent.slug())),
                "{} wrote a config without its own emitter",
                agent.slug()
            );
            uninstall_hooks(&real, agent).unwrap_or_else(|e| panic!("{}: {e}", agent.slug()));
            assert_eq!(hooks_state(&real, agent), HooksState::NotInstalled);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qoder_compaction_preserves_the_active_turn() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};

        let mut state = AgentSessionState::default();
        state.apply_event(&round_trip(
            "qodercli",
            "prompt-submit",
            r#"{"session_id":"q-1","cwd":"/repo","prompt":"Continue the task"}"#,
        ));
        let before = state.clone();
        let compact = r#"{"session_id":"q-1","cwd":"/repo","source":"compact"}"#;
        if let Some(event) = effective_event("qodercli", "session-start", compact) {
            state.apply_event(&round_trip("qodercli", event, compact));
        }
        assert_eq!(state, before, "compaction must preserve the active turn");

        state.apply_event(&round_trip("qodercli", "tool-complete", "{}"));
        assert_eq!(state.status, AgentStatus::Working);
        state.apply_event(&round_trip("qodercli", "stop", "{}"));
        assert_eq!(state.status, AgentStatus::Done);

        for input in [
            r#"{"source":"startup","message":"compact"}"#,
            r#"{"source":"resume"}"#,
            r#"{"source":"clear"}"#,
            "{}",
            "not JSON",
        ] {
            let event = effective_event("qodercli", "session-start", input)
                .expect("ordinary session starts still reach the state machine");
            let mut session = before.clone();
            session.apply_event(&round_trip("qodercli", event, input));
            assert_eq!(session.status, AgentStatus::Idle, "{input}");
        }
        assert_eq!(
            effective_event("claude", "session-start", compact),
            Some("session-start"),
            "the filter is specific to Qoder"
        );
        assert_eq!(
            effective_event("qodercli", "prompt-submit", compact),
            Some("prompt-submit")
        );
    }

    #[test]
    fn qoder_mcp_elicitation_waits_for_user_input() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = HookAgent::QoderCLI
                .hook_map_events()
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .and_then(|event| effective_event("qodercli", event, input));
            if let Some(event) = event {
                state.apply_event(&round_trip("qodercli", event, input));
            }
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "UserPromptSubmit",
            r#"{"session_id":"q-1","prompt":"Look up my tickets"}"#,
        );
        assert_eq!(state.status, AgentStatus::Working);
        // Qoder says outright when it is blocked — `PermissionRequest` and
        // `Elicitation` — so it must not also carry `Notification`, which
        // fires for non-blocking alerts and would strand the pane on
        // "waiting". Asserting the map has no seat for it is the check; a
        // `Notification` payload put through `apply_hook` would be dropped
        // for want of one and prove nothing.
        assert!(
            !HookAgent::QoderCLI
                .hook_map_events()
                .unwrap()
                .iter()
                .any(|(hook, _)| *hook == "Notification"),
            "an unblocking alert must not read as a question"
        );

        // The MCP tool is already authorized, so no PermissionRequest precedes
        // its request for more information from the user.
        apply_hook(
            &mut state,
            "Elicitation",
            r#"{
                "session_id":"q-1",
                "hook_event_name":"Elicitation",
                "mcp_server_name":"tickets",
                "message":"Choose a project",
                "mode":"form"
            }"#,
        );
        assert_eq!(state.status, AgentStatus::Waiting);
        assert_eq!(state.message.as_deref(), Some("Choose a project"));
        assert_eq!(state.session_id.as_deref(), Some("q-1"));

        apply_hook(&mut state, "PostToolUse", r#"{"session_id":"q-1"}"#);
        assert_eq!(state.status, AgentStatus::Working);
        assert_eq!(state.message, None);
        apply_hook(&mut state, "Stop", r#"{"session_id":"q-1"}"#);
        assert_eq!(state.status, AgentStatus::Done);
    }

    /// CodeBuddy reuses Claude Code's hook shape and payload, so a turn walks
    /// the same way — but it fires `SessionStart` with `source: "compact"`
    /// in the middle of a turn, which must not reset the pane to idle.
    #[test]
    fn codebuddy_turns_survive_compaction_and_record_the_session() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus, CLIAgent};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = HookAgent::CodeBuddy
                .hook_map_events()
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .unwrap_or_else(|| panic!("CodeBuddy installs no {hook} hook"));
            if let Some(event) = effective_event("codebuddy", event, input) {
                let ev = round_trip("codebuddy", event, input);
                assert_eq!(ev.agent, Some(CLIAgent::CodeBuddy));
                state.apply_event(&ev);
            }
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "SessionStart",
            r#"{"session_id":"cb-1","cwd":"/repo","source":"startup"}"#,
        );
        assert_eq!(state.status, AgentStatus::Idle);
        apply_hook(
            &mut state,
            "UserPromptSubmit",
            r#"{"session_id":"cb-1","cwd":"/repo","prompt":"Fix the build"}"#,
        );
        assert_eq!(state.status, AgentStatus::Working);

        let before = state.clone();
        apply_hook(
            &mut state,
            "SessionStart",
            r#"{"session_id":"cb-1","cwd":"/repo","source":"compact"}"#,
        );
        assert_eq!(state, before, "compaction must preserve the active turn");

        apply_hook(
            &mut state,
            "PermissionRequest",
            r#"{"session_id":"cb-1","tool_name":"Bash"}"#,
        );
        assert_eq!(state.status, AgentStatus::Waiting);
        apply_hook(&mut state, "PostToolUse", r#"{"session_id":"cb-1"}"#);
        assert_eq!(state.status, AgentStatus::Working);
        apply_hook(&mut state, "StopFailure", r#"{"session_id":"cb-1"}"#);
        assert_eq!(state.status, AgentStatus::Done, "a failed turn still ends");
        assert_eq!(state.session_id.as_deref(), Some("cb-1"));
        assert_eq!(state.cwd.as_deref(), Some(Path::new("/repo")));

        assert!(
            !HookAgent::CodeBuddy
                .hook_map_events()
                .unwrap()
                .iter()
                .any(|(hook, _)| *hook == "Notification"),
            "PermissionRequest reports the block; Notification would only muddy it"
        );
    }

    /// Cursor calls the session a conversation, and only its tool events say
    /// where they ran. Both still have to reach the pane, or Copy Session ID
    /// and resume stay dark.
    #[test]
    fn cursor_payloads_name_the_session_and_its_workspace() {
        let ev = round_trip(
            "cursor",
            "stop",
            r#"{"conversation_id":"cur-1","generation_id":"g-1","status":"completed",
                "workspace_roots":["/repo","/other"],"hook_event_name":"stop"}"#,
        );
        assert_eq!(ev.agent, Some(CLIAgent::Cursor));
        assert_eq!(ev.session_id.as_deref(), Some("cur-1"));
        assert_eq!(ev.cwd.as_deref(), Some(Path::new("/repo")));

        let ev = round_trip(
            "cursor",
            "prompt-submit",
            r#"{"conversation_id":"cur-1","cwd":"/repo/sub","workspace_roots":["/repo"],
                "tool_name":"Shell"}"#,
        );
        assert_eq!(
            ev.cwd.as_deref(),
            Some(Path::new("/repo/sub")),
            "a real cwd beats the workspace root"
        );

        let ev = round_trip(
            "cursor",
            "session-start",
            r#"{"session_id":"cur-2","conversation_id":"cur-2","workspace_roots":[]}"#,
        );
        assert_eq!(ev.session_id.as_deref(), Some("cur-2"));
        assert_eq!(ev.cwd, None, "an empty root list names no directory");
    }

    /// A `cursor-agent` turn opens on `beforeSubmitPrompt` and closes on
    /// `stop`; tool calls in between only move the activity counter.
    #[test]
    fn cursor_cli_turns_open_on_submit_and_close_on_stop() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};

        let apply_hook = |state: &mut AgentSessionState, hook: &str, input: &str| {
            let event = HookAgent::Cursor
                .hook_map_events()
                .unwrap()
                .iter()
                .find_map(|(name, event)| (*name == hook).then_some(*event))
                .unwrap_or_else(|| panic!("Cursor installs no {hook} hook"));
            let event = effective_event("cursor", event, input).unwrap();
            state.apply_event(&round_trip("cursor", event, input));
        };
        let mut state = AgentSessionState::default();
        apply_hook(
            &mut state,
            "sessionStart",
            r#"{"session_id":"cur-1","conversation_id":"cur-1","workspace_roots":["/repo"]}"#,
        );
        assert_eq!(state.status, AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("cur-1"));

        for turn in 1..=2 {
            apply_hook(
                &mut state,
                "beforeSubmitPrompt",
                r#"{"conversation_id":"cur-1","prompt":"Fix the build"}"#,
            );
            assert_eq!(state.status, AgentStatus::Working, "turn {turn}");
            let before = state.activity;
            apply_hook(
                &mut state,
                "postToolUse",
                r#"{"conversation_id":"cur-1","tool_name":"Shell","cwd":"/repo"}"#,
            );
            assert_eq!(state.status, AgentStatus::Working, "turn {turn}");
            assert_eq!(state.activity, before + 1, "a tool call is activity");
            apply_hook(
                &mut state,
                "stop",
                r#"{"conversation_id":"cur-1","status":"completed"}"#,
            );
            assert_eq!(state.status, AgentStatus::Done, "turn {turn}");
            assert_eq!(state.turns, turn, "each turn is counted once");
        }

        // A turn that answers without a tool still shows as working.
        apply_hook(
            &mut state,
            "beforeSubmitPrompt",
            r#"{"conversation_id":"cur-1","prompt":"Explain this"}"#,
        );
        assert_eq!(state.status, AgentStatus::Working);
        apply_hook(
            &mut state,
            "stop",
            r#"{"conversation_id":"cur-1","status":"aborted"}"#,
        );
        assert_eq!(state.status, AgentStatus::Done);

        apply_hook(
            &mut state,
            "sessionEnd",
            r#"{"session_id":"cur-1","conversation_id":"cur-1","reason":"user_close"}"#,
        );
        assert_eq!(state.status, AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("cur-1"));
    }

    /// A Pi bridge written before Pi changed its package name is ours but
    /// stale, so launch's refresh rewrites it with the current import.
    #[test]
    fn a_pi_bridge_importing_the_old_package_is_refreshed() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-pi-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let path = HookAgent::Pi.target_path(&target);
        let current = pi_extension_ts(&target, HookAgent::Pi).expect("pi bridge builds");
        let old = current.replace(
            "@earendil-works/pi-coding-agent",
            "@mariozechner/pi-coding-agent",
        );
        assert_ne!(old, current);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &old).unwrap();

        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Outdated);
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), current);
        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Installed);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cursor's `hooks.json` is flat like Crush's, but it is also ignored
    /// outright without `"version": 1` at the root — so a file tty7 creates
    /// has to carry one, and a user's own file keeps whatever it declares.
    #[test]
    fn cursor_hooks_file_is_versioned_flat_and_preserves_user_entries() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-cursor-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let config = HookAgent::Cursor.target_path(&target);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap()
        };

        // From nothing: tty7 creates the file, so it declares the version.
        install_hooks(&target, HookAgent::Cursor).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Cursor),
            HooksState::Installed
        );
        let created = read();
        assert_eq!(created["version"], 1);
        for (hook, event) in CURSOR_HOOK_EVENTS {
            let entries = created["hooks"][*hook].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{hook}");
            assert_eq!(
                entries[0],
                serde_json::json!({ "command": target.hook_command(HookAgent::Cursor, event) }),
                "{hook} is one flat entry naming its emitter"
            );
        }
        uninstall_hooks(&target, HookAgent::Cursor).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Cursor),
            HooksState::NotInstalled
        );

        // A user's file with hooks of their own and a version already set.
        let user_config = serde_json::json!({
            "version": 1,
            "hooks": {
                "stop": [{ "command": "./audit.sh", "timeout": 5 }],
                "beforeShellExecution": [{ "command": "./guard.sh", "matcher": "rm" }]
            }
        });
        std::fs::write(&config, user_config.to_string()).unwrap();
        install_hooks(&target, HookAgent::Cursor).unwrap();
        install_hooks(&target, HookAgent::Cursor).expect("re-install succeeds");
        let merged = read();
        let stop = merged["hooks"]["stop"].as_array().unwrap();
        assert_eq!(
            stop.len(),
            2,
            "one tty7 entry beside the user's after two installs"
        );
        assert_eq!(stop[0], user_config["hooks"]["stop"][0]);
        assert_eq!(
            merged["hooks"]["beforeShellExecution"], user_config["hooks"]["beforeShellExecution"],
            "a permission hook tty7 does not install is left alone"
        );
        assert_eq!(
            uninstall_hooks(&target, HookAgent::Cursor).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(read(), user_config, "uninstall restores the user's file");

        // Hooks written into a file Cursor would ignore are not installed yet.
        let mut unversioned = serde_json::json!({ "hooks": {} });
        for (hook, event) in CURSOR_HOOK_EVENTS {
            unversioned["hooks"][*hook] = serde_json::json!([
                { "command": target.hook_command(HookAgent::Cursor, event) }
            ]);
        }
        std::fs::write(&config, unversioned.to_string()).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Cursor),
            HooksState::Outdated
        );
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(read()["version"], 1);
        assert_eq!(
            hooks_state(&target, HookAgent::Cursor),
            HooksState::Installed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Gemini shows a running hook by its `name`, else by its whole command,
    /// so tty7's entries carry a short one — and an install from before they
    /// did reads as outdated, for the launch-time refresh to name it.
    #[test]
    fn gemini_hooks_carry_a_short_name_and_unnamed_ones_are_refreshed() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-gemini-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let config = HookAgent::Gemini.target_path(&target);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap()
        };

        install_hooks(&target, HookAgent::Gemini).expect("install succeeds");
        for (hook, event) in GEMINI_HOOK_EVENTS {
            assert_eq!(
                read()["hooks"][*hook][0]["hooks"][0],
                serde_json::json!({
                    "type": "command",
                    "command": target.hook_command(HookAgent::Gemini, event),
                    "name": "tty7",
                }),
                "{hook}"
            );
        }

        // What an earlier tty7 wrote: the same commands, no name.
        let mut unnamed = serde_json::json!({ "ui": { "theme": "Default" }, "hooks": {} });
        for (hook, event) in GEMINI_HOOK_EVENTS {
            unnamed["hooks"][*hook] = serde_json::json!([{
                "hooks": [{
                    "type": "command",
                    "command": target.hook_command(HookAgent::Gemini, event),
                }]
            }]);
        }
        std::fs::write(&config, unnamed.to_string()).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Gemini),
            HooksState::Outdated
        );
        assert_eq!(refresh_hooks(&target), 1);
        let refreshed = read();
        assert_eq!(refreshed["ui"], unnamed["ui"]);
        for (hook, _) in GEMINI_HOOK_EVENTS {
            let entries = refreshed["hooks"][*hook].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{hook}: replaced, not doubled");
            assert_eq!(entries[0]["hooks"][0]["name"], "tty7", "{hook}");
        }
        assert_eq!(
            hooks_state(&target, HookAgent::Gemini),
            HooksState::Installed
        );

        // Nobody else's entries get a name, and a named one of theirs is no
        // reason to call Claude's hooks outdated.
        install_hooks(&target, HookAgent::Claude).unwrap();
        let claude = HookAgent::Claude.target_path(&target);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude).unwrap()).unwrap();
        assert!(
            written["hooks"]["Stop"][0]["hooks"][0]
                .get("name")
                .is_none()
        );
        assert_eq!(
            hooks_state(&target, HookAgent::Claude),
            HooksState::Installed
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Crush's lone `PreToolUse` has no `Stop` to close a turn behind it, so it
    /// must not open one: the pane would read as busy until Crush exits.
    #[test]
    fn crush_tool_calls_record_the_session_without_starting_a_turn() {
        use crate::core::cli_agent::{AgentSessionState, AgentStatus};

        let mut state = AgentSessionState::default();
        for (hook, event) in HookAgent::Crush.hook_map_events().unwrap() {
            assert_eq!(*hook, "PreToolUse");
            let input =
                r#"{"event":"PreToolUse","session_id":"c-1","cwd":"/repo","tool_name":"bash"}"#;
            let event = effective_event("crush", event, input).unwrap();
            state.apply_event(&round_trip("crush", event, input));
        }
        assert_eq!(state.status, AgentStatus::Idle);
        assert_eq!(state.session_id.as_deref(), Some("c-1"));
        assert_eq!(state.cwd.as_deref(), Some(Path::new("/repo")));
        assert_eq!(state.activity, 1);
    }

    /// Qwen is the one agent that reports a blocked turn outright, so it must
    /// not also carry the `Notification` hook the others need — that event fires
    /// for non-blocking alerts too and would strand the pane on "waiting".
    #[test]
    fn qwen_reports_permission_requests_natively() {
        assert!(
            QWEN_HOOK_EVENTS
                .iter()
                .any(|(hook, tty7)| *hook == "PermissionRequest" && *tty7 == "permission-request")
        );
        assert!(
            !QWEN_HOOK_EVENTS
                .iter()
                .any(|(hook, _)| *hook == "Notification")
        );
        assert_eq!(
            effective_event("qwen", "permission-request", "{}"),
            Some("permission-request")
        );
    }

    #[test]
    fn gemini_and_droid_notifications_filter_to_permission_requests() {
        assert_eq!(
            effective_event(
                "gemini",
                "notification",
                r#"{"notification_type":"ToolPermission"}"#
            ),
            Some("permission-request")
        );
        assert_eq!(
            effective_event(
                "droid",
                "notification",
                r#"{"notification_type":"permission_prompt"}"#
            ),
            Some("permission-request")
        );
        // A non-blocking alert must not strand the pane on "waiting".
        for agent in ["gemini", "droid"] {
            assert_eq!(
                effective_event(
                    agent,
                    "notification",
                    r#"{"notification_type":"auth_success"}"#
                ),
                None,
                "{agent} reported an idle notification as a block"
            );
        }
    }

    /// These files hold API keys as well as hooks, and a user who closed one to
    /// everybody else did not ask for that to change.
    #[cfg(unix)]
    #[test]
    fn hooks_come_and_go_without_opening_the_config_to_others() {
        use std::os::unix::fs::PermissionsExt as _;
        let host = local_host();
        let mut covered = 0;
        for agent in HookAgent::ALL {
            // Installing these two runs the agent's own CLI. They write through
            // `HookTarget::write` as the rest do.
            if matches!(agent, HookAgent::Muse | HookAgent::Codex) {
                continue;
            }
            let home = tempfile::tempdir().unwrap();
            let at = |exe: &str| HookTarget {
                host: &*host,
                home: home.path().to_path_buf(),
                exe: PathBuf::from(exe),
            };
            let (old, new) = (at("/opt/old/tty7-app"), at("/opt/new/tty7-app"));
            let config = agent.target_path(&new);
            // `XDG_CONFIG_HOME` and the like point some of them elsewhere, and a
            // test writes nowhere but in its own directory.
            if !config.starts_with(home.path()) {
                continue;
            }
            covered += 1;
            let private = || {
                let mode = std::fs::metadata(&config).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{agent:?}");
            };

            install_hooks(&old, agent).unwrap();
            std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
            install_hooks(&old, agent).unwrap();
            private();
            // What a refresh does to hooks of an older tty7.
            install_hooks(&new, agent).unwrap();
            private();
            assert_eq!(hooks_state(&new, agent), HooksState::Installed, "{agent:?}");
            uninstall_hooks(&new, agent).unwrap();
            // A file that is all tty7's goes with the hooks.
            if config.exists() {
                private();
            }
        }
        assert!(covered >= 10, "only {covered} agents were looked at");
    }

    #[test]
    fn uninstalling_goose_takes_its_generated_plugin_dirs_with_it() {
        let root = std::env::temp_dir().join(format!("tty7-goose-test-{}", std::process::id()));
        let plugins = root.join("plugins");
        let plugin = plugins.join("tty7");
        let hooks_dir = plugin.join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        let path = hooks_dir.join("hooks.json");

        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        let content = goose_hooks_json(&t).expect("goose content builds");
        assert!(content.contains("agent-hook goose"));
        let marker = "agent-hook goose";

        owned_file_install(&t, &path, &content, marker).expect("install");
        owned_file_uninstall(&t, &path, marker).expect("uninstall");

        assert!(!path.exists());
        assert!(!hooks_dir.exists(), "the generated hooks/ dir goes too");
        assert!(!plugin.exists(), "and the tty7 plugin dir above it");
        assert!(plugins.exists(), "but never the shared plugins/ dir");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copilot_notifications_filter_to_permission_requests() {
        assert_eq!(
            effective_event("copilot", "notification", r#"{"type":"permission_prompt"}"#),
            Some("permission-request")
        );
        assert_eq!(
            effective_event(
                "copilot",
                "notification",
                r#"{"type":"elicitation_dialog"}"#
            ),
            Some("permission-request")
        );
        assert_eq!(
            effective_event("copilot", "notification", r#"{"type":"turn_summary"}"#),
            None
        );
        assert_eq!(
            effective_event(
                "grok",
                "notification",
                r#"{"notificationType":"elicitation_dialog","message":"User question requested"}"#
            ),
            Some("permission-request")
        );
        for noisy in ["permission_prompt", "task_complete", "agent_error"] {
            assert_eq!(
                effective_event(
                    "grok",
                    "notification",
                    &format!(r#"{{"notificationType":"{noisy}"}}"#)
                ),
                None,
                "grok {noisy} is not a block"
            );
        }
        assert_eq!(
            effective_event("claude", "notification", "{}"),
            Some("notification")
        );
        assert_eq!(effective_event("copilot", "stop", "{}"), Some("stop"));
        assert_eq!(effective_event("grok", "stop", "{}"), Some("stop"));
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_tty_device_is_none_or_a_dev_path() {
        match ancestor_tty_device() {
            None => {}
            Some(dev) => assert!(
                dev.starts_with("/dev/"),
                "a resolved tty must be an openable device path, got {dev:?}"
            ),
        }
    }

    #[test]
    fn marker_detection_matches_our_entries_only() {
        let ours = serde_json::json!({
            "hooks": [{ "type": "command", "command": "\"/x/tty7\" agent-hook claude stop" }]
        });
        assert!(marker_command(&ours, "agent-hook claude").is_some());
        assert!(marker_command(&ours, "agent-hook codex").is_none());
        let theirs = serde_json::json!({
            "hooks": [{ "type": "command", "command": "afplay /System/Library/Sounds/Glass.aiff" }]
        });
        assert!(marker_command(&theirs, "agent-hook claude").is_none());
        assert!(marker_command(&serde_json::json!({}), "agent-hook claude").is_none());

        // Crush flattens the same entry: `command` sits beside `matcher` rather
        // than inside a nested `hooks` array, and the reader has to see it.
        let flat = serde_json::json!({
            "matcher": "^bash$",
            "command": "\"/x/tty7\" agent-hook crush prompt-submit"
        });
        assert_eq!(
            marker_command(&flat, "agent-hook crush"),
            Some("\"/x/tty7\" agent-hook crush prompt-submit")
        );
        assert!(marker_command(&flat, "agent-hook claude").is_none());
    }

    fn local_host() -> crate::host::SharedHost {
        crate::host::local::LocalHost::new()
    }

    struct FakeRemote(crate::host::SharedHost);

    impl FakeRemote {
        fn shared() -> crate::host::SharedHost {
            std::sync::Arc::new(FakeRemote(local_host()))
        }
    }

    impl Host for FakeRemote {
        fn id(&self) -> crate::host::HostId {
            crate::host::HostId::from_connection_key("ssh-direct:me@box:22")
        }
        fn separator(&self) -> char {
            '/'
        }
        fn is_absolute(&self, p: &Path) -> bool {
            p.to_string_lossy().starts_with('/')
        }
        fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<crate::host::Entry>> {
            self.0.read_dir(dir, root)
        }
        fn stat(&self, p: &Path) -> io::Result<crate::host::Meta> {
            self.0.stat(p)
        }
        fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
            self.0.read_file(p, max_bytes)
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            self.0.canonicalize(p)
        }
        fn search(
            &self,
            roots: &[PathBuf],
            query: &str,
            limit: usize,
            max_dirs: usize,
            show_hidden: bool,
        ) -> io::Result<Vec<crate::host::SearchHit>> {
            self.0.search(roots, query, limit, max_dirs, show_hidden)
        }
        fn search_content(
            &self,
            roots: &[PathBuf],
            query: &crate::host::ContentQuery,
            limits: &crate::host::ContentLimits,
        ) -> io::Result<crate::host::ContentResults> {
            self.0.search_content(roots, query, limits)
        }
        fn write_file(&self, p: &Path, bytes: &[u8]) -> io::Result<crate::host::Meta> {
            self.0.write_file(p, bytes)
        }
        fn create_file_new(&self, p: &Path) -> io::Result<()> {
            self.0.create_file_new(p)
        }
        fn create_dir(&self, p: &Path, recursive: bool) -> io::Result<()> {
            self.0.create_dir(p, recursive)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.0.rename(from, to)
        }
        fn remove(&self, p: &Path, recursive: bool) -> io::Result<()> {
            self.0.remove(p, recursive)
        }
        fn repo_root(&self, p: &Path) -> io::Result<Option<PathBuf>> {
            self.0.repo_root(p)
        }
        fn git(&self, cwd: &Path, args: &[&str]) -> io::Result<crate::host::Output> {
            self.0.git(cwd, args)
        }
        fn shells(&self) -> io::Result<crate::host::ShellInventory> {
            self.0.shells()
        }
        fn watch(&self, dirs: &[PathBuf]) -> io::Result<crate::host::WatchSub> {
            self.0.watch(dirs)
        }
    }

    #[test]
    fn hook_command_quotes_the_exe_path() {
        let host = local_host();
        let target = HookTarget::local(&*host).expect("home resolves in tests");
        let cmd = target.hook_command(HookAgent::Claude, "stop");
        // On Windows the executable may be emitted as a bare PATH-resolvable
        // name: PowerShell cannot invoke a quoted path without the `&` call
        // operator, so quoting is avoided whenever possible.
        #[cfg(not(windows))]
        assert!(cmd.starts_with('"'));
        assert!(cmd.ends_with("agent-hook claude stop"));
    }

    #[test]
    fn remote_paths_are_built_in_the_remote_machine_s_spelling() {
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, PathBuf::from("/home/me"));

        for (agent, expected) in [
            (HookAgent::Claude, "/home/me/.claude/settings.json"),
            (HookAgent::Codex, "/home/me/.codex/hooks.json"),
            (HookAgent::TraeCode, "/home/me/.trae/cli/hooks.json"),
            (HookAgent::Copilot, "/home/me/.copilot/hooks/tty7.json"),
            (
                HookAgent::OpenCode,
                "/home/me/.config/opencode/plugins/tty7.js",
            ),
            (HookAgent::Pi, "/home/me/.pi/agent/extensions/tty7/index.ts"),
            (HookAgent::Grok, "/home/me/.grok/hooks/tty7.json"),
            (
                HookAgent::OhMyPi,
                "/home/me/.omp/agent/extensions/tty7/index.ts",
            ),
            (HookAgent::Kimi, "/home/me/.kimi-code/config.toml"),
            (HookAgent::QoderCLI, "/home/me/.qoder/settings.json"),
            (HookAgent::QoderCLICn, "/home/me/.qoder-cn/settings.json"),
            (HookAgent::Crush, "/home/me/.config/crush/crush.json"),
            (HookAgent::CodeBuddy, "/home/me/.codebuddy/settings.json"),
            (HookAgent::Cursor, "/home/me/.cursor/hooks.json"),
            (HookAgent::Empryo, "/home/me/.empryo/hooks.json"),
            (HookAgent::Jcode, "/home/me/.jcode/config.toml"),
        ] {
            assert_eq!(
                agent.target_path(&target),
                PathBuf::from(expected),
                "{agent:?} target path"
            );
            assert_eq!(
                agent.target_display(&target),
                expected.replacen("/home/me/", "~/", 1),
                "{agent:?} display path"
            );
        }
    }

    #[test]
    fn the_hook_command_names_the_binary_on_that_machine() {
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, PathBuf::from("/home/me"));
        let dialect = crate::daemon::install::RemoteProtocol::of_this_build();
        let name = format!("tty7-server-c{}p{}", dialect.control, dialect.protocol);
        assert_eq!(
            target.hook_command(HookAgent::Claude, "stop"),
            format!("\"/home/me/.local/share/tty7/bin/{name}\" agent-hook claude stop")
        );

        let local = local_host();
        let here = HookTarget::local(&*local).expect("home resolves in tests");
        let exe = std::env::current_exe().unwrap();
        let command_exe = here
            .hook_command_exe()
            .unwrap_or_else(|| format!("\"{}\"", exe.display()));
        assert_eq!(
            here.hook_command(HookAgent::Claude, "stop"),
            format!("{command_exe} agent-hook claude stop")
        );
    }

    fn installed_muse_fixture(target: &HookTarget) -> serde_json::Value {
        let mut hooks = muse_plugin_manifest(target)["capabilities"]["hooks"].clone();
        for hook in hooks.as_array_mut().unwrap() {
            let timeout = hook.as_object_mut().unwrap().remove("timeoutMs").unwrap();
            hook["timeout_ms"] = timeout;
        }
        let runtime: Vec<_> = MUSE_HOOK_EVENTS
            .iter()
            .map(|(id, _, _)| {
                serde_json::json!({
                    "candidate": {"kind": "hook", "capability_id": id}, "status": "trusted_enabled"
                })
            })
            .collect();
        serde_json::json!({"active": true, "valid": true, "plugin": {"id": MUSE_PLUGIN_ID,
            "capabilities": {"hooks": hooks}}, "runtime_capabilities": runtime})
    }

    #[test]
    fn muse_install_uses_native_cli_and_requires_approved_hooks() {
        let host = local_host();
        let dir = std::env::temp_dir().join(format!("tty7-muse-install-{}", std::process::id()));
        let target = HookTarget {
            host: &*host,
            home: dir.clone(),
            exe: PathBuf::from("/tty7 bin/tty7-app"),
        };
        let path = HookAgent::Muse.target_path(&target);
        let fixture = installed_muse_fixture(&target);
        let mut calls = Vec::new();
        let outcome = muse_install_with(&target, &path, |args| {
            calls.push(args.to_vec());
            Ok(if args[0] == "inspect" {
                fixture.clone()
            } else {
                serde_json::json!({})
            })
        })
        .unwrap();
        assert_eq!(outcome, HookOutcome::Installed);
        let bundle = path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            calls,
            vec![
                vec![
                    "install".to_owned(),
                    bundle,
                    "--scope".into(),
                    "user".into()
                ],
                vec!["approve".into(), "tty7-presence".into()],
                vec!["enable".into(), "tty7-presence".into()],
                vec!["inspect".into(), "tty7-presence".into()],
            ]
        );
        assert_eq!(
            muse_inspected_state(&target, &fixture),
            HooksState::Installed
        );
        let mut unapproved = fixture.clone();
        unapproved["runtime_capabilities"][0]["status"] = "needs_review".into();
        assert_eq!(
            muse_inspected_state(&target, &unapproved),
            HooksState::Outdated
        );
        assert!(
            muse_install_with(&target, &path, |args| {
                if args[0] == "approve" {
                    anyhow::bail!("approval failed");
                }
                Ok(serde_json::json!({}))
            })
            .is_err(),
            "a failed approval is not reported as installed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn muse_remote_bundle_requires_manual_install_and_preserves_session_ids() {
        let host = FakeRemote::shared();
        let dir = std::env::temp_dir().join(format!("tty7-muse-remote-{}", std::process::id()));
        let target = HookTarget::remote(&*host, dir.clone());
        let path = HookAgent::Muse.target_path(&target);
        let outcome = muse_install_with(&target, &path, |_| {
            panic!("must not run local Muse for a remote")
        })
        .unwrap();
        let HookOutcome::MuseInstallManually(command) = outcome else {
            panic!("manual installation required");
        };
        assert!(command.contains("muse plugins install"));
        assert!(command.contains("muse plugins approve tty7-presence"));
        assert_eq!(
            hooks_state(&target, HookAgent::Muse),
            HooksState::NotInstalled
        );
        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let hooks = manifest["capabilities"]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 8);
        let interrupt = hooks
            .iter()
            .find(|hook| hook["event"] == "Interrupt")
            .unwrap();
        assert_eq!(
            interrupt["async"], true,
            "Muse admits only asynchronous cancellation hooks"
        );
        let permission = hooks
            .iter()
            .find(|hook| hook["event"] == "PermissionRequest")
            .unwrap();
        assert_eq!(permission["command"][3], "permission-request");
        let event = round_trip(
            "muse",
            "session-start",
            r#"{"session_id":"muse-session-42","cwd":"/workspace"}"#,
        );
        assert_eq!(event.agent, Some(CLIAgent::Muse));
        assert_eq!(event.session_id.as_deref(), Some("muse-session-42"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empryo_hooks_merge_with_existing_lifecycle_hooks() {
        let dir = std::env::temp_dir().join(format!("tty7-empryo-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.clone());
        let path = HookAgent::Empryo.target_path(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"hooks":{"SessionStart":[]}}"#).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Empryo),
            HooksState::NotInstalled
        );
        install_hooks(&target, HookAgent::Empryo).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Empryo),
            HooksState::Installed
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["hooks"]["SessionStart"].as_array().unwrap().len() >= 1);
        assert!(
            root["hooks"]["SessionEnd"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook empryo session-end")
        );
        install_hooks(&target, HookAgent::Empryo).expect("reinstall succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Empryo),
            HooksState::Installed
        );
        assert_eq!(
            uninstall_hooks(&target, HookAgent::Empryo).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(
            uninstall_hooks(&target, HookAgent::Empryo).unwrap(),
            HookOutcome::NoTty7Hooks
        );
        assert!(path.exists(), "uninstall preserves the shared config file");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root, serde_json::json!({"hooks": {}}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_jcode_report_reads_its_session_from_the_environment() {
        let env = |k: &str| {
            (k == "JCODE_HOOK_PAYLOAD").then(|| {
                r#"{"event":"session_start","session_id":"j-7","cwd":"/work"}"#.to_string()
            })
        };
        let input = hook_payload("jcode", String::new(), env);
        let event = round_trip("jcode", "session-start", &input);
        assert_eq!(event.agent, Some(CLIAgent::Jcode));
        assert_eq!(event.session_id.as_deref(), Some("j-7"));
        assert_eq!(event.cwd.as_deref(), Some(Path::new("/work")));
        // Only jcode is read from there, and stdin still wins when it has
        // something to say.
        assert_eq!(hook_payload("claude", String::new(), env), "");
        assert_eq!(hook_payload("jcode", "{}".into(), env), "{}");
    }

    #[test]
    fn jcode_hooks_use_native_config_lifecycle_keys() {
        let dir = std::env::temp_dir().join(format!("tty7-jcode-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.clone());
        let path = HookAgent::Jcode.target_path(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[hooks]\nturn_start = \"user-hook\"\n").unwrap();
        install_hooks(&target, HookAgent::Jcode).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Jcode),
            HooksState::Installed
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        let commands = jcode_commands(&doc["hooks"]["turn_start"]).unwrap();
        assert_eq!(
            commands,
            vec![
                "user-hook".to_owned(),
                target.hook_command(HookAgent::Jcode, "prompt-submit")
            ]
        );
        install_hooks(&target, HookAgent::Jcode).expect("reinstall succeeds");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text,
            "reinstall adds no duplicates"
        );
        assert!(text.contains("agent-hook jcode prompt-submit"));
        assert_eq!(
            uninstall_hooks(&target, HookAgent::Jcode).unwrap(),
            HookOutcome::Removed
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("user-hook")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_owns_a_named_hook_set_beside_the_users() {
        let dir = std::env::temp_dir().join(format!("tty7-agy-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.clone());
        let path = HookAgent::Antigravity.target_path(&target);
        assert_eq!(path, dir.join(".gemini/config/hooks.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let theirs = serde_json::json!({
            "my-linter-hook": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "./lint.sh" }] }]
            }
        });
        std::fs::write(&path, theirs.to_string()).unwrap();

        assert_eq!(
            hooks_state(&target, HookAgent::Antigravity),
            HooksState::NotInstalled
        );
        install_hooks(&target, HookAgent::Antigravity).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Antigravity),
            HooksState::Installed
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root["my-linter-hook"], theirs["my-linter-hook"],
            "the user's set survives"
        );
        let set = &root[ANTIGRAVITY_HOOK_SET];
        assert!(
            set["SessionStart"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook antigravity session-start")
        );
        assert!(
            set["PreInvocation"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook antigravity prompt-submit")
        );
        assert_eq!(set["PostToolUse"][0]["matcher"], "*");
        assert!(
            set["Stop"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("agent-hook antigravity stop")
        );
        assert!(
            set.get("PreToolUse").is_none(),
            "a status hook must not gate tools"
        );

        root_set_to(&path, serde_json::json!({ "Stop": [] }), &root);
        assert_eq!(
            hooks_state(&target, HookAgent::Antigravity),
            HooksState::Outdated
        );
        install_hooks(&target, HookAgent::Antigravity).expect("reinstall succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Antigravity),
            HooksState::Installed
        );

        assert_eq!(
            uninstall_hooks(&target, HookAgent::Antigravity).expect("uninstall succeeds"),
            HookOutcome::Removed
        );
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            root, theirs,
            "uninstall leaves exactly what was there before"
        );
        assert_eq!(
            uninstall_hooks(&target, HookAgent::Antigravity).expect("second uninstall"),
            HookOutcome::NoTty7Hooks
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn root_set_to(path: &Path, set: serde_json::Value, root: &serde_json::Value) {
        let mut root = root.clone();
        root[ANTIGRAVITY_HOOK_SET] = set;
        std::fs::write(path, root.to_string()).unwrap();
    }

    #[test]
    fn antigravity_session_start_captures_the_id_before_the_first_prompt() {
        for field in ["conversationId", "conversation_id", "session_id"] {
            let payload = serde_json::json!({ (field): "c-1", "cwd": "/repo" }).to_string();
            let event = round_trip("antigravity", "session-start", &payload);
            assert_eq!(event.session_id.as_deref(), Some("c-1"));
            assert_eq!(event.cwd.as_deref(), Some(Path::new("/repo")));
        }
    }

    #[test]
    fn antigravity_payloads_map_onto_turns() {
        let first = r#"{"conversationId":"c-1","invocationNum":0,"workspacePaths":["/repo"]}"#;
        let later = r#"{"conversationId":"c-1","invocationNum":2,"workspacePaths":["/repo"]}"#;
        assert_eq!(
            effective_event("antigravity", "prompt-submit", first),
            Some("prompt-submit")
        );
        assert_eq!(
            effective_event("antigravity", "prompt-submit", later),
            Some("tool-complete")
        );
        assert_eq!(
            effective_event(
                "antigravity",
                "stop",
                r#"{"conversationId":"c-1","fullyIdle":true}"#
            ),
            Some("stop")
        );
        assert_eq!(
            effective_event(
                "antigravity",
                "stop",
                r#"{"conversationId":"c-1","fullyIdle":false}"#
            ),
            None
        );
        let ev = round_trip("antigravity", "prompt-submit", first);
        assert_eq!(ev.session_id.as_deref(), Some("c-1"));
        assert_eq!(ev.cwd.as_deref(), Some(Path::new("/repo")));
        assert_eq!(
            ev.agent,
            Some(crate::core::cli_agent::CLIAgent::Antigravity)
        );
    }

    #[test]
    fn a_remote_install_round_trips_through_the_host() {
        let dir = std::env::temp_dir().join(format!("tty7-remote-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.clone());

        for agent in [HookAgent::Claude, HookAgent::Grok, HookAgent::OhMyPi] {
            assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
            install_hooks(&target, agent).expect("install succeeds");
            assert_eq!(hooks_state(&target, agent), HooksState::Installed);
            let path = agent.target_path(&target);
            let dialect = crate::daemon::install::RemoteProtocol::of_this_build();
            assert!(std::fs::read_to_string(&path).unwrap().contains(&format!(
                "tty7-server-c{}p{}",
                dialect.control, dialect.protocol
            )));
            uninstall_hooks(&target, agent).expect("uninstall succeeds");
            assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        }

        let summary = install_hooks(&target, HookAgent::Codex).expect("codex install succeeds");
        assert_eq!(
            summary,
            HookOutcome::InstalledEnableCodexThere,
            "a remote codex install has to hand the leftover step back to the caller"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owned_file_contents_carry_marker_and_exe() {
        let exe_raw = std::env::current_exe().unwrap().display().to_string();
        let exe_json = serde_json::to_string(&exe_raw).unwrap();
        let exe = exe_json.trim_matches('"').to_string();
        let host = local_host();
        let target = HookTarget::local(&*host).expect("home resolves in tests");
        let hook_exe_raw = target.hook_command_exe().unwrap_or_else(|| exe_raw.clone());
        let hook_exe_json = serde_json::to_string(&hook_exe_raw).unwrap();
        let hook_exe = hook_exe_json.trim_matches('"');

        let copilot = copilot_hooks_json(&target).expect("copilot content builds");
        let parsed: serde_json::Value = serde_json::from_str(&copilot).expect("valid JSON");
        for event in [
            "sessionStart",
            "userPromptSubmitted",
            "agentStop",
            "sessionEnd",
            "notification",
        ] {
            assert!(
                parsed["hooks"][event][0]["bash"]
                    .as_str()
                    .is_some_and(|c| c.contains("agent-hook copilot")),
                "copilot {event} carries the emitter"
            );
        }
        assert!(copilot.contains(hook_exe));

        let opencode = opencode_plugin_js(&target).expect("opencode content builds");
        assert!(opencode.contains("agent-hook opencode"));
        assert!(opencode.contains(&format!("const EXE = {exe_json}")));
        assert!(opencode.contains(r#"process.env["TTY7"]"#));
        for (needle, message) in [
            (
                r#"export default { id: "tty7", server, setup }"#,
                "opencode default-exports one definition both plugin loaders accept (#999)",
            ),
            (
                "export const Tty7Presence = server",
                "opencode keeps the named factory for 1.x loaders that call every export",
            ),
            (
                r#"spawn(EXE, ["agent-hook", "opencode", event]"#,
                "opencode spawns the emitter without a shell, which Windows lacks",
            ),
            (
                "event.properties ?? {}",
                "opencode 1.x reads event fields from properties",
            ),
            (
                "ctx.event.subscribe(",
                "opencode 2.x reads events from the subscribe stream",
            ),
            (
                "event.data ?? {}",
                "opencode 2.x reads event fields from data",
            ),
            (
                r#"process.argv.includes("--service")"#,
                "opencode 2.x stays inert in the machine-wide background service",
            ),
            (
                r#"session_id: sessionId"#,
                "opencode forwards the session id to the emitter",
            ),
            (
                r#""session.status.busy": "prompt-submit""#,
                "opencode maps session.status busy to prompt-submit",
            ),
            (
                r#""session.status.idle": "stop""#,
                "opencode maps session.status idle to stop",
            ),
            (
                r#""session.idle": "stop""#,
                "opencode still maps the session.idle event to stop",
            ),
            (
                r#""permission.asked": "permission-request""#,
                "opencode 2.x reports its permission.asked event as a permission request",
            ),
            (
                r#""permission.ask": async"#,
                "opencode 1.x keeps the permission.ask hook",
            ),
            (
                "info.parentID",
                "opencode 1.x tells a subagent's child session apart from the pane's own",
            ),
            (
                "fields.parentID",
                "opencode 2.x tells a subagent's child session apart from the pane's own",
            ),
            (
                "children.has(fields.sessionID)",
                "opencode lets a child session's events pass without touching the pane",
            ),
        ] {
            assert!(opencode.contains(needle), "{message}");
        }
        assert!(
            !opencode.contains("sh -c"),
            "opencode no longer routes the emitter through sh"
        );

        for (agent, slug, package) in [
            (HookAgent::Pi, "pi", "@earendil-works/pi-coding-agent"),
            (HookAgent::OhMyPi, "omp", "@oh-my-pi/pi-coding-agent"),
            (
                HookAgent::PrimeAgent,
                "prime-agent",
                "@earendil-works/pi-coding-agent",
            ),
        ] {
            let bridge =
                pi_extension_ts(&target, agent).unwrap_or_else(|| panic!("{slug} content builds"));
            assert!(bridge.contains(&format!("agent-hook {slug}")));
            assert!(bridge.contains(&format!(r#"["agent-hook", "{slug}", event]"#)));
            assert!(bridge.contains(&format!(r#"from "{package}""#)));
            assert!(bridge.contains(&exe));
            assert!(bridge.contains(r#"process.env["TTY7"]"#));
            assert!(bridge.contains("getSessionId"));
            assert!(bridge.contains("session_id"));
            assert!(bridge.contains(r#"stdio: ["pipe", "ignore", "ignore"]"#));
            for event in [
                "session_start",
                "agent_start",
                "agent_end",
                "session_shutdown",
                "ui_prompt_start",
                "ui_prompt_end",
                "agent_settled",
                "tool_approval_requested",
                "tool_approval_resolved",
                "auto_retry_start",
            ] {
                assert!(
                    bridge.contains(&format!(r#"pi.on("{event}""#)),
                    "{slug} bridge subscribes to {event}"
                );
            }
            assert!(
                bridge.contains(r#"pi.on("ui_prompt_end", (_event, ctx) => emit(turn, ctx))"#),
                "{slug} restores the pre-prompt status rather than forcing working"
            );
        }
        assert!(
            pi_extension_ts(&target, HookAgent::Claude).is_none(),
            "only the two Pi-shaped agents get this bridge"
        );

        let grok = grok_hooks_json(&target).expect("grok content builds");
        let parsed: serde_json::Value = serde_json::from_str(&grok).expect("valid JSON");
        for (event, sentinel, matcher) in GROK_HOOK_EVENTS {
            let group = &parsed["hooks"][*event][0];
            let cmd = group["hooks"][0]["command"]
                .as_str()
                .unwrap_or_else(|| panic!("grok {event} carries a command"));
            assert!(
                cmd.ends_with(&format!("agent-hook grok {sentinel}")),
                "grok {event} runs the emitter with {sentinel}, got {cmd}"
            );
            assert_eq!(
                group.get("matcher").and_then(|m| m.as_str()),
                *matcher,
                "grok {event} matcher"
            );
        }
        assert!(grok.contains(hook_exe));
    }

    #[test]
    fn owned_file_round_trip_and_ownership_guard() {
        let dir = std::env::temp_dir().join(format!("tty7-owned-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tty7.json");
        let marker = "agent-hook copilot";
        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        let content = copilot_hooks_json(&t).unwrap();

        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::NotInstalled
        );
        owned_file_install(&t, &path, &content, marker).expect("fresh install succeeds");
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Installed
        );

        std::fs::write(&path, content.replace(marker, "agent-hook copilot --old")).unwrap();
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Outdated
        );
        owned_file_install(&t, &path, &content, marker).expect("reinstall over our own file");
        assert_eq!(
            owned_file_state(&t, &path, &content, marker),
            HooksState::Installed
        );

        std::fs::write(&path, "// my own hooks, hands off").unwrap();
        assert!(owned_file_install(&t, &path, &content, marker).is_err());
        assert!(owned_file_uninstall(&t, &path, marker).is_err());

        std::fs::write(&path, &content).unwrap();
        owned_file_uninstall(&t, &path, marker).expect("uninstall succeeds");
        assert!(!path.exists());
        owned_file_uninstall(&t, &path, marker).expect("uninstall is idempotent");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// It is there, and nothing says whose it is.
    #[test]
    fn a_file_that_cannot_be_read_is_not_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tty7.json");
        std::fs::write(&path, b"\xff").unwrap();
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.path().to_path_buf());
        let e = owned_file_install(&target, &path, "ours", "ours").unwrap_err();
        assert!(e.to_string().starts_with("read "), "{e}");
        assert_eq!(std::fs::read(&path).unwrap(), b"\xff");
    }

    #[test]
    fn qoder_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_QODER_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_QODER_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "core::agent_hooks::tests::qoder_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("QODER_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("QODER_CONFIG_DIR", ""),
                    _ => child.env_remove("QODER_CONFIG_DIR"),
                };
                let output = crate::core::proc::output_within(
                    crate::core::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Qoder hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let host = local_host();
        let target = HookTarget {
            host: &*host,
            home: root.join("home"),
            exe: std::env::current_exe().unwrap(),
        };
        let default_settings = target.home.join(".qoder").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "qoder-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = HookAgent::QoderCLI;
        assert_eq!(agent.target_path(&target), *settings);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            agent.target_path(&remote),
            PathBuf::from("/home/me/.qoder/settings.json"),
            "a local override must not redirect remote hooks"
        );

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook qodercli")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    #[test]
    fn qoder_cn_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_QODER_CN_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_QODER_CN_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "core::agent_hooks::tests::qoder_cn_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("QODERCN_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("QODERCN_CONFIG_DIR", ""),
                    _ => child.env_remove("QODERCN_CONFIG_DIR"),
                };
                let output = crate::core::proc::output_within(
                    crate::core::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Qoder CN hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let host = local_host();
        let target = HookTarget {
            host: &*host,
            home: root.join("home"),
            exe: std::env::current_exe().unwrap(),
        };
        let default_settings = target.home.join(".qoder-cn").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "qoder-cn-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = HookAgent::QoderCLICn;
        assert_eq!(agent.target_path(&target), *settings);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            agent.target_path(&remote),
            PathBuf::from("/home/me/.qoder-cn/settings.json"),
            "a local override must not redirect remote hooks"
        );

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook qoderclicn")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    #[test]
    fn codebuddy_config_dir_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_CODEBUDDY_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_CODEBUDDY_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "blank", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "core::agent_hooks::tests::codebuddy_config_dir_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path());
                match case {
                    "override" => {
                        child.env("CODEBUDDY_CONFIG_DIR", sandbox.path().join("custom config"))
                    }
                    // CodeBuddy trims the value, so whitespace is as unset as empty.
                    "blank" => child.env("CODEBUDDY_CONFIG_DIR", "  "),
                    _ => child.env_remove("CODEBUDDY_CONFIG_DIR"),
                };
                let output = crate::core::proc::output_within(
                    crate::core::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated CodeBuddy hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let host = local_host();
        let target = HookTarget {
            host: &*host,
            home: root.join("home"),
            exe: std::env::current_exe().unwrap(),
        };
        let default_settings = target.home.join(".codebuddy").join("settings.json");
        let custom_settings = root.join("custom config").join("settings.json");
        let (settings, untouched) = if case == "override" {
            (&custom_settings, &default_settings)
        } else {
            (&default_settings, &custom_settings)
        };
        let user_config = serde_json::json!({
            "model": "codebuddy-test",
            "hooks": {
                "Stop": [{ "hooks": [{ "type": "command", "command": "echo user-hook" }] }]
            }
        });
        for path in [settings, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, user_config.to_string()).unwrap();
        }

        let agent = HookAgent::CodeBuddy;
        assert_eq!(agent.target_path(&target), *settings);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            agent.target_path(&remote),
            PathBuf::from("/home/me/.codebuddy/settings.json"),
            "a local override must not redirect remote hooks"
        );

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(settings)
                .unwrap()
                .contains("agent-hook codebuddy")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [settings, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    /// Crush's hook map is one list under `hooks.PreToolUse` like Claude's, but
    /// each entry carries `command` and `matcher` directly instead of wrapping
    /// them in a nested `hooks` array. The merge has to write the flat shape and
    /// still leave a user's own hooks and the rest of `crush.json` alone.
    #[test]
    fn crush_installs_a_flat_hook_and_preserves_user_entries() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-crush-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let config = HookAgent::Crush.target_path(&target);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let user_config = serde_json::json!({
            "model": "crush-test",
            "hooks": {
                "PreToolUse": [
                    { "matcher": "^bash$", "command": "echo user-hook", "timeout": 5 }
                ]
            }
        });
        std::fs::write(&config, serde_json::to_string_pretty(&user_config).unwrap()).unwrap();

        assert_eq!(
            hooks_state(&target, HookAgent::Crush),
            HooksState::NotInstalled
        );
        install_hooks(&target, HookAgent::Crush).expect("install succeeds");
        assert_eq!(
            hooks_state(&target, HookAgent::Crush),
            HooksState::Installed
        );
        install_hooks(&target, HookAgent::Crush).expect("re-install succeeds");

        let merged: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(merged["model"], "crush-test");
        let entries = merged["hooks"]["PreToolUse"].as_array().unwrap();
        let ours: Vec<&serde_json::Value> = entries
            .iter()
            .filter(|e| {
                e.get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains("agent-hook crush"))
            })
            .collect();
        assert_eq!(ours.len(), 1, "exactly one tty7 entry after two installs");
        assert_eq!(
            ours[0]["command"].as_str(),
            Some(
                target
                    .hook_command(HookAgent::Crush, "tool-complete")
                    .as_str()
            ),
            "the entry is flat and names the tool-complete emitter"
        );
        assert!(
            ours[0].get("hooks").is_none(),
            "Crush does not nest a hooks array inside the entry"
        );
        assert!(
            entries.iter().any(|e| e
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.contains("user-hook"))),
            "the user's own PreToolUse hook survives"
        );

        assert_eq!(
            uninstall_hooks(&target, HookAgent::Crush).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(
            hooks_state(&target, HookAgent::Crush),
            HooksState::NotInstalled
        );
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
        assert_eq!(
            after, user_config,
            "uninstall restores the user's file exactly"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn crush_global_config_controls_local_hook_lifecycle() {
        const CASE_ENV: &str = "TTY7_TEST_CRUSH_CONFIG_CASE";
        const ROOT_ENV: &str = "TTY7_TEST_CRUSH_CONFIG_ROOT";
        let Ok(case) = std::env::var(CASE_ENV) else {
            // Each case gets its own environment, without changing the one
            // shared by the other tests or touching the user's settings.
            for case in ["override", "empty", "unset"] {
                let sandbox = tempfile::tempdir().unwrap();
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        "core::agent_hooks::tests::crush_global_config_controls_local_hook_lifecycle",
                        "--nocapture",
                    ])
                    .env(CASE_ENV, case)
                    .env(ROOT_ENV, sandbox.path())
                    // `crush_settings_path` falls back to `$XDG_CONFIG_HOME`
                    // before the sandbox home, and CI exports it. Neutralise it
                    // so the default lands under the home this test owns.
                    .env_remove("XDG_CONFIG_HOME");
                match case {
                    "override" => {
                        child.env("CRUSH_GLOBAL_CONFIG", sandbox.path().join("custom config"))
                    }
                    "empty" => child.env("CRUSH_GLOBAL_CONFIG", ""),
                    _ => child.env_remove("CRUSH_GLOBAL_CONFIG"),
                };
                let output = crate::core::proc::output_within(
                    crate::core::proc::hide_console(&mut child),
                    std::time::Duration::from_secs(30),
                )
                .expect("run the isolated Crush hook test");
                assert!(
                    output.status.success(),
                    "{case}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
            }
            return;
        };

        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let host = local_host();
        let target = HookTarget {
            host: &*host,
            home: root.join("home"),
            exe: std::env::current_exe().unwrap(),
        };
        let default_config = target.home.join(".config").join("crush").join("crush.json");
        let custom_config = root.join("custom config").join("crush.json");
        let (config, untouched) = if case == "override" {
            (&custom_config, &default_config)
        } else {
            (&default_config, &custom_config)
        };
        let user_config = serde_json::json!({
            "model": "crush-test",
            "hooks": {
                "PreToolUse": [
                    { "command": "echo user-hook" }
                ]
            }
        });
        for path in [config, untouched] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, serde_json::to_string(&user_config).unwrap()).unwrap();
        }

        let agent = HookAgent::Crush;
        assert_eq!(agent.target_path(&target), *config);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            agent.target_path(&remote),
            PathBuf::from("/home/me/.config/crush/crush.json"),
            "a local override must not redirect remote hooks"
        );

        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        assert_eq!(
            install_hooks(&target, agent).unwrap(),
            HookOutcome::Installed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::Installed);
        assert!(
            std::fs::read_to_string(config)
                .unwrap()
                .contains("agent-hook crush")
        );
        assert_eq!(
            uninstall_hooks(&target, agent).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(hooks_state(&target, agent), HooksState::NotInstalled);
        for path in [config, untouched] {
            let actual: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(actual, user_config, "{}", path.display());
        }
    }

    /// Codex trusts a hook by its event and its place there, so one that moves
    /// has to be trusted again.
    #[test]
    fn an_update_leaves_every_codex_hook_at_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, dir.path().to_path_buf());
        let path = HookAgent::Codex.target_path(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        install_hooks(&target, HookAgent::Codex).unwrap();

        // As an older tty7 left it, between two hooks of the user's.
        let mut before: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let hooks = before["hooks"].as_object_mut().unwrap();
        hooks.remove("SubagentStart");
        hooks.remove("SubagentStop");
        let own = |command: &str| serde_json::json!({ "hooks": [{ "type": "command", "command": command }] });
        let stop = hooks["Stop"].as_array_mut().unwrap();
        stop.insert(0, own("say done"));
        stop.push(own("afplay ding.aiff"));
        std::fs::write(&path, before.to_string()).unwrap();
        assert_eq!(hooks_state(&target, HookAgent::Codex), HooksState::Outdated);

        install_hooks(&target, HookAgent::Codex).unwrap();
        assert_eq!(
            hooks_state(&target, HookAgent::Codex),
            HooksState::Installed
        );
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (event, list) in before["hooks"].as_object().unwrap() {
            assert_eq!(&after["hooks"][event], list, "{event}");
        }
    }

    #[test]
    fn install_is_idempotent_and_preserves_user_hooks() {
        let dir = std::env::temp_dir().join(format!("tty7-hooks-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.json");
        std::fs::write(
            &settings,
            serde_json::json!({
                "model": "opus",
                "hooks": {
                    "Stop": [{ "hooks": [{ "type": "command", "command": "afplay ding.aiff" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();
        unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &dir) };

        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            HookAgent::Claude.target_path(&remote),
            PathBuf::from("/home/me/.claude/settings.json")
        );

        assert_eq!(hooks_state(&t, HookAgent::Claude), HooksState::NotInstalled);
        install_hooks(&t, HookAgent::Claude).expect("install succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Claude), HooksState::Installed);

        install_hooks(&t, HookAgent::Claude).expect("re-install succeeds");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(root["model"], "opus");
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(
            stop.iter()
                .filter(|m| marker_command(m, "agent-hook claude").is_some())
                .count(),
            1,
            "exactly one tty7 entry after two installs"
        );
        assert!(
            stop.iter()
                .any(|m| m.to_string().contains("afplay ding.aiff")),
            "the user's own Stop hook survives"
        );
        for (event, _) in CLAUDE_HOOK_EVENTS {
            assert!(
                root["hooks"][*event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| marker_command(m, "agent-hook claude").is_some()),
                "{event} carries the tty7 hook"
            );
        }

        let healthy = std::fs::read_to_string(&settings).unwrap();
        std::fs::write(
            &settings,
            healthy.replace("agent-hook claude stop", "agent-hook claude stop --stale"),
        )
        .unwrap();
        assert_eq!(hooks_state(&t, HookAgent::Claude), HooksState::Outdated);
        install_hooks(&t, HookAgent::Claude).expect("reinstall over an outdated entry succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Claude), HooksState::Installed);

        uninstall_hooks(&t, HookAgent::Claude).expect("uninstall succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Claude), HooksState::NotInstalled);
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(root["model"], "opus");
        let stop = root["hooks"]["Stop"].as_array().unwrap();
        assert!(
            stop.iter()
                .any(|m| m.to_string().contains("afplay ding.aiff")),
            "the user's own Stop hook survives uninstall"
        );
        assert!(
            root["hooks"].get("SessionStart").is_none(),
            "an event list that held only the tty7 hook is dropped"
        );
        uninstall_hooks(&t, HookAgent::Claude).expect("uninstall is idempotent");

        unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Codex moved to `CODEX_HOME` reads its hooks from there, and a
    /// `hooks.json` under `~/.codex` is one it never looks at.
    #[test]
    fn codex_hooks_live_in_codex_home_when_it_is_set() {
        let dir = std::env::temp_dir().join(format!("tty7-codex-home-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("CODEX_HOME", &dir) };

        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        assert_eq!(HookAgent::Codex.target_path(&t), dir.join("hooks.json"));
        assert_eq!(hooks_state(&t, HookAgent::Codex), HooksState::NotInstalled);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            HookAgent::Codex.target_path(&remote),
            PathBuf::from("/home/me/.codex/hooks.json"),
            "a local CODEX_HOME says nothing about a remote machine"
        );

        unsafe { std::env::remove_var("CODEX_HOME") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Gemini CLI moved to `GEMINI_CLI_HOME` keeps its `.gemini` directory
    /// there, and `~/.gemini/settings.json` is a file it never reads.
    #[test]
    fn gemini_hooks_live_under_gemini_cli_home_when_it_is_set() {
        let dir =
            std::env::temp_dir().join(format!("tty7-gemini-home-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        unsafe { std::env::set_var("GEMINI_CLI_HOME", &dir) };

        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        assert_eq!(
            HookAgent::Gemini.target_path(&t),
            dir.join(".gemini").join("settings.json")
        );
        assert_eq!(hooks_state(&t, HookAgent::Gemini), HooksState::NotInstalled);
        let remote_host = FakeRemote::shared();
        let remote = HookTarget::remote(&*remote_host, PathBuf::from("/home/me"));
        assert_eq!(
            HookAgent::Gemini.target_path(&remote),
            PathBuf::from("/home/me/.gemini/settings.json"),
            "a local GEMINI_CLI_HOME says nothing about a remote machine"
        );

        unsafe { std::env::remove_var("GEMINI_CLI_HOME") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Kimi's hooks share `config.toml` with the user's providers and models,
    /// so the merge must leave everything that is not ours — including
    /// comments and formatting — byte-for-byte alone.
    #[test]
    fn kimi_install_preserves_the_user_s_config_toml() {
        let dir = std::env::temp_dir().join(format!("tty7-kimi-hooks-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let user_half = concat!(
            "# my providers\n",
            "default_model = \"kimi-k2\"\n",
            "\n",
            "[[hooks]]\n",
            "event = \"Stop\"\n",
            "command = \"afplay ding.aiff\"\n",
        );
        std::fs::write(&config, user_half).unwrap();
        unsafe { std::env::set_var("KIMI_CODE_HOME", &dir) };

        let host = local_host();
        let t = HookTarget::local(&*host).expect("home resolves in tests");
        assert_eq!(HookAgent::Kimi.target_path(&t), config);

        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::NotInstalled);
        install_hooks(&t, HookAgent::Kimi).expect("install succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        install_hooks(&t, HookAgent::Kimi).expect("re-install succeeds");

        let written = std::fs::read_to_string(&config).unwrap();
        assert!(
            written.starts_with(user_half),
            "the user's half of config.toml — comment included — survives untouched"
        );
        let doc: toml_edit::DocumentMut = written.parse().expect("still valid TOML");
        let hooks = doc["hooks"].as_array_of_tables().unwrap();
        assert_eq!(
            hooks
                .iter()
                .filter(|e| toml_command_is_marked(e, "agent-hook kimi"))
                .count(),
            KIMI_HOOK_EVENTS.len(),
            "exactly one tty7 entry per event after two installs"
        );
        for (event, _) in KIMI_HOOK_EVENTS {
            assert!(
                hooks.iter().any(|e| {
                    toml_command_is_marked(e, "agent-hook kimi")
                        && e.get("event").and_then(|v| v.as_str()) == Some(*event)
                }),
                "{event} carries the tty7 hook"
            );
        }

        let healthy = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            healthy.replace("agent-hook kimi stop", "agent-hook kimi stop --stale"),
        )
        .unwrap();
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Outdated);
        install_hooks(&t, HookAgent::Kimi).expect("reinstall over an outdated entry succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);

        uninstall_hooks(&t, HookAgent::Kimi).expect("uninstall succeeds");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::NotInstalled);
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            after.contains("afplay ding.aiff"),
            "the user's own Stop hook survives uninstall"
        );
        assert!(!after.contains("agent-hook kimi"));
        uninstall_hooks(&t, HookAgent::Kimi).expect("uninstall is idempotent");

        std::fs::write(&config, "not = valid = toml").unwrap();
        assert!(
            install_hooks(&t, HookAgent::Kimi).is_err(),
            "a config.toml that does not parse is left alone"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "not = valid = toml",
            "and is not rewritten on the way out"
        );
        assert!(
            uninstall_hooks(&t, HookAgent::Kimi).is_err(),
            "uninstall refuses the same file"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "not = valid = toml"
        );

        unsafe { std::env::remove_var("KIMI_CODE_HOME") };
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `config.toml` that parses but spells `hooks` as something other than
    /// an array of tables is a file we do not understand. Every one of these
    /// must come back as a refusal with the file untouched — the one thing
    /// that must never happen to the file holding the user's API keys is a
    /// silent rewrite.
    #[test]
    fn kimi_refuses_a_hooks_key_of_the_wrong_toml_type() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-kimi-shapes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        for (name, text) in [
            ("a_string", "hooks = \"nope\"\n"),
            ("a_table", "[hooks]\nfoo = 1\n"),
            (
                "an_inline_array",
                "hooks = [{ event = \"Stop\", command = \"afplay a.aiff\" }]\n",
            ),
        ] {
            let home = base.join(name);
            let t = HookTarget::remote(&*host, home.clone());
            let config = HookAgent::Kimi.target_path(&t);
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(&config, text).unwrap();

            assert_eq!(
                hooks_state(&t, HookAgent::Kimi),
                HooksState::NotInstalled,
                "{name}: nothing of ours is in there"
            );
            assert!(
                install_hooks(&t, HookAgent::Kimi).is_err(),
                "{name}: install refuses"
            );
            assert_eq!(
                uninstall_hooks(&t, HookAgent::Kimi).unwrap(),
                HookOutcome::NoTty7Hooks,
                "{name}: uninstall finds nothing of ours"
            );
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                text,
                "{name}: the file is byte-for-byte what it was"
            );
        }

        // `hooks = []` is the one shape that carries no configuration at all,
        // so it is promoted instead of refused.
        let home = base.join("an_empty_array");
        let t = HookTarget::remote(&*host, home.clone());
        let config = HookAgent::Kimi.target_path(&t);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "model = \"k2\"\nhooks = []\n").unwrap();
        install_hooks(&t, HookAgent::Kimi).expect("an empty inline array is promoted, not refused");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        let written = std::fs::read_to_string(&config).unwrap();
        assert!(written.starts_with("model = \"k2\"\n"), "{written}");
        assert!(!written.contains("hooks = []"), "{written}");
        assert_eq!(
            uninstall_hooks(&t, HookAgent::Kimi).unwrap(),
            HookOutcome::Removed
        );
        assert!(
            !std::fs::read_to_string(&config).unwrap().contains("hooks"),
            "the key goes when the last entry in it does"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The rest of the TOML merge contract: a file that does not exist yet, a
    /// second install that changes nothing, entries a hand-edit has mangled,
    /// and an uninstall that has to thread its removals between the user's own
    /// entries and the tables that follow them.
    #[test]
    fn kimi_toml_merge_holds_up_across_the_awkward_shapes() {
        let host = FakeRemote::shared();
        let base = std::env::temp_dir().join(format!("tty7-kimi-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let marker = "agent-hook kimi";

        // Nothing there at all: install creates the directory and the file.
        let t = HookTarget::remote(&*host, base.join("fresh"));
        let config = HookAgent::Kimi.target_path(&t);
        assert!(!config.exists());
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::NotInstalled);
        assert_eq!(
            uninstall_hooks(&t, HookAgent::Kimi).unwrap(),
            HookOutcome::NothingInstalled,
            "there is no file to take anything out of"
        );
        install_hooks(&t, HookAgent::Kimi).expect("install writes a fresh config.toml");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        let once = std::fs::read_to_string(&config).unwrap();
        install_hooks(&t, HookAgent::Kimi).expect("re-install succeeds");
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            once,
            "a second install is byte-for-byte the first — no churn, no growth"
        );

        // A hand-edit that drops `event` leaves an entry that is ours and is
        // broken. That is Outdated, not NotInstalled: `refresh_hooks` only
        // ever revisits Outdated, so anything else hides the damage.
        let mangled = once.replacen("event = \"SessionStart\"\n", "", 1);
        assert_ne!(mangled, once);
        std::fs::write(&config, &mangled).unwrap();
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Outdated);
        install_hooks(&t, HookAgent::Kimi).expect("install repairs it");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), once);

        // One marked entry too many is Outdated too, and install prunes it.
        // This one has no `event` at all, so counting only the entries that
        // still name one would find the full roster and call it Installed
        // while a broken ninth entry sat there.
        let mut extra = std::fs::read_to_string(&config).unwrap();
        extra.push_str("\n[[hooks]]\ncommand = \"tty7 agent-hook kimi stop\"\n");
        std::fs::write(&config, &extra).unwrap();
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Outdated);
        install_hooks(&t, HookAgent::Kimi).expect("install prunes the stray");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        let doc: toml_edit::DocumentMut =
            std::fs::read_to_string(&config).unwrap().parse().unwrap();
        assert_eq!(
            doc["hooks"]
                .as_array_of_tables()
                .unwrap()
                .iter()
                .filter(|e| toml_command_is_marked(e, marker))
                .count(),
            KIMI_HOOK_EVENTS.len()
        );

        // The user's own entry comes first and another table follows ours:
        // uninstall has to take out the middle and leave both ends alone.
        let t = HookTarget::remote(&*host, base.join("sandwich"));
        let config = HookAgent::Kimi.target_path(&t);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let user_half = concat!(
            "# mine\n",
            "[[hooks]]\n",
            "event = \"Stop\"\n",
            "command = \"afplay a.aiff\"  # ding\n",
            "\n",
            "[providers.moonshot]\n",
            "api_key = \"secret\"\n",
        );
        std::fs::write(&config, user_half).unwrap();
        install_hooks(&t, HookAgent::Kimi).expect("install");
        assert_eq!(hooks_state(&t, HookAgent::Kimi), HooksState::Installed);
        let merged = std::fs::read_to_string(&config).unwrap();
        assert!(
            merged.starts_with(
                "# mine\n[[hooks]]\nevent = \"Stop\"\ncommand = \"afplay a.aiff\"  # ding\n"
            ),
            "the user's entry and its trailing comment come through verbatim:\n{merged}"
        );
        assert!(merged.contains("[providers.moonshot]\napi_key = \"secret\"\n"));
        assert_eq!(
            uninstall_hooks(&t, HookAgent::Kimi).unwrap(),
            HookOutcome::Removed
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            user_half,
            "uninstall puts the file back exactly as the user left it"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Kimi's `Stop` does not fire when the user interrupts a turn or when one
    /// dies on an error, so the pane would sit on "working" forever without
    /// the two events that do.
    #[test]
    fn kimi_reports_every_way_a_turn_ends() {
        for event in ["Stop", "Interrupt", "StopFailure"] {
            assert_eq!(
                KIMI_HOOK_EVENTS
                    .iter()
                    .find(|(hook_event, _)| *hook_event == event)
                    .map(|(_, tty7_event)| *tty7_event),
                Some("stop"),
                "{event} has to end the turn like Stop does"
            );
        }
        assert!(
            !KIMI_HOOK_EVENTS
                .iter()
                .any(|(hook_event, _)| *hook_event == "Notification"),
            "Notification fires for background-task chatter and would strand the pane on waiting"
        );
    }

    #[test]
    fn decision_capable_hooks_mint_fresh_ids_only_for_real_prompts() {
        use crate::core::agent_hook_route::parse_hook_payload;
        use crate::core::agent_session::validate_decision_request_id;

        let permission = serde_json::json!({
            "session_id": "s-1",
            "turn_id": "t-1",
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": {"command": "cargo test"},
        })
        .to_string();
        let body = build_hook_body("claude", "permission-request", &permission);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["decision_via_hook"], serde_json::json!(true));
        let request_id = value["request_id"].as_str().expect("request_id");
        assert_eq!(request_id.len(), 32, "uuid v4 simple id");
        assert!(validate_decision_request_id(request_id).is_ok());
        let parsed = parse_hook_payload(body.as_bytes()).unwrap();
        assert!(parsed.decision_via_hook);
        assert_eq!(parsed.request_id.as_deref(), Some(request_id));
        let again = build_hook_body("codex", "permission-request", &permission);
        let again_value: serde_json::Value = serde_json::from_str(&again).unwrap();
        assert_ne!(
            again_value["request_id"].as_str().unwrap(),
            request_id,
            "each hook process gets a fresh unguessable id"
        );
        assert_eq!(again_value["decision_via_hook"], serde_json::json!(true));

        let ask = serde_json::json!({
            "session_id": "s-1",
            "hook_event_name": "PreToolUse",
            "tool_name": "request_user_input",
            "tool_use_id": "toolu_9",
            "tool_input": {"questions": [{
                "question": "Which one?", "header": "Pick", "multiSelect": false,
                "options": [{"label": "A", "description": "first"}]
            }]},
        })
        .to_string();
        let event = effective_event("codex", "tool-start", &ask).unwrap();
        assert_eq!(event, "question-asked");
        let ask_body = build_hook_body("codex", event, &ask);
        let ask_value: serde_json::Value = serde_json::from_str(&ask_body).unwrap();
        assert_eq!(ask_value["decision_via_hook"], serde_json::json!(true));
        let ask_id = ask_value["request_id"].as_str().unwrap();
        assert!(validate_decision_request_id(ask_id).is_ok());
        let ask_prompt_id = ask_value["prompt"]["id"].as_str().unwrap();
        assert_ne!(
            ask_id, ask_prompt_id,
            "bridge id is independent of prompt id"
        );

        // Prompt-less or tool-input-less synthetic reports, unsupported
        // agents, and non-waiting events keep the observational behavior: no
        // id and no blocking capability flag.
        let no_prompt = build_hook_body("claude", "permission-request", r#"{"session_id":"s-1"}"#);
        let value: serde_json::Value = serde_json::from_str(&no_prompt).unwrap();
        assert!(value.get("decision_via_hook").is_none());
        assert!(value.get("request_id").is_none());
        let synthetic = build_hook_body(
            "claude",
            "permission-request",
            r#"{"tool_name":"Read","tool_summary":"allow read","session_id":"s-1"}"#,
        );
        let value: serde_json::Value = serde_json::from_str(&synthetic).unwrap();
        assert!(value["prompt"].is_object(), "prompt still reported");
        assert!(value.get("decision_via_hook").is_none());
        assert!(value.get("request_id").is_none());
        let pi = build_hook_body("pi", "permission-request", &permission);
        let value: serde_json::Value = serde_json::from_str(&pi).unwrap();
        assert!(value.get("decision_via_hook").is_none());
        let stop = build_hook_body("claude", "stop", &permission);
        let value: serde_json::Value = serde_json::from_str(&stop).unwrap();
        assert!(value.get("decision_via_hook").is_none());
    }

    #[test]
    fn decision_stdout_shapes_are_hook_specific_and_deny_carries_a_reason() {
        use crate::core::agent_session::AgentSessionDecision;
        for agent in ["claude", "codex"] {
            let allow = decision_stdout(agent, "permission-request", AgentSessionDecision::Allow)
                .expect("permission shape");
            let value: serde_json::Value = serde_json::from_str(&allow).unwrap();
            assert_eq!(
                value["hookSpecificOutput"]["hookEventName"],
                "PermissionRequest"
            );
            assert_eq!(value["hookSpecificOutput"]["decision"]["behavior"], "allow");
            assert!(
                value["hookSpecificOutput"]["decision"]
                    .get("message")
                    .is_none()
            );

            let deny = decision_stdout(agent, "permission-request", AgentSessionDecision::Deny)
                .expect("permission deny shape");
            let value: serde_json::Value = serde_json::from_str(&deny).unwrap();
            assert_eq!(value["hookSpecificOutput"]["decision"]["behavior"], "deny");
            assert!(
                value["hookSpecificOutput"]["decision"]["message"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty())
            );

            let ask_allow = decision_stdout(agent, "question-asked", AgentSessionDecision::Allow)
                .expect("question shape");
            let value: serde_json::Value = serde_json::from_str(&ask_allow).unwrap();
            assert_eq!(value["hookSpecificOutput"]["hookEventName"], "PreToolUse");
            assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "allow");
            let ask_deny = decision_stdout(agent, "question-asked", AgentSessionDecision::Deny)
                .expect("question deny shape");
            let value: serde_json::Value = serde_json::from_str(&ask_deny).unwrap();
            assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "deny");
            assert!(
                value["hookSpecificOutput"]["permissionDecisionReason"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty())
            );
        }
        assert!(decision_stdout("pi", "permission-request", AgentSessionDecision::Allow).is_none());
        assert!(decision_stdout("claude", "tool-start", AgentSessionDecision::Allow).is_none());
    }

    /// A daemon from before the operation, or a window on one, offers Allow
    /// for what the summary says.
    #[test]
    fn an_allow_is_passed_on_only_for_a_whole_operation() {
        use crate::core::agent_session::AgentSessionDecision::{Allow, Deny};
        let body = |input: serde_json::Value| {
            let payload = serde_json::json!({ "tool_name": "Bash", "tool_input": input });
            let body = build_hook_body("claude", "permission-request", &payload.to_string());
            assert!(body_requests_decision(&body));
            body
        };
        let whole = body(serde_json::json!({ "command": "ls" }));
        let cut = body(serde_json::json!({ "command": "ls ".repeat(10_000) }));
        let mut unsaid: serde_json::Value = serde_json::from_str(&whole).unwrap();
        unsaid.as_object_mut().unwrap().remove("operation");
        assert!(covers(Allow, &whole));
        for part in [&cut, &unsaid.to_string()] {
            assert!(!covers(Allow, part));
            assert!(covers(Deny, part), "a refusal needs no reading");
        }
    }

    #[test]
    fn claude_and_codex_installed_hooks_stay_current_with_decision_events() {
        use crate::core::agent_session::agent_supports_hook_decisions;
        let _ = agent_supports_hook_decisions("claude");
        for agent in [HookAgent::Claude, HookAgent::Codex] {
            let events = agent.hook_map_events().unwrap();
            for (hook, sentinel) in [
                ("PermissionRequest", "permission-request"),
                ("PreToolUse", "tool-start"),
                ("SubagentStart", "subagent-start"),
                ("SubagentStop", "subagent-stop"),
            ] {
                assert!(
                    events.contains(&(hook, sentinel)),
                    "{agent:?} missing {hook} -> {sentinel}"
                );
            }
        }
        for events in [CLAUDE_HOOK_EVENTS, CODEX_HOOK_EVENTS] {
            assert!(
                !events.iter().any(|(_, event)| *event == "stop-failure"),
                "only real mappings are installed"
            );
        }
    }

    #[test]
    fn pi_bridge_advertises_the_opt_in_input_channel_contract() {
        let host = FakeRemote::shared();
        let target = HookTarget::remote(&*host, PathBuf::from("/home/me"));
        let bridge = pi_extension_ts(&target, HookAgent::Pi).expect("pi bridge builds");
        for needle in [
            "sendUserMessage",
            "deliverAs: \"followUp\"",
            "input-capability",
            "TTY7_AGENT_INPUT",
            "TTY7_AGENT_SESSION_ID",
            "TTY7_AGENT_INPUT_QUEUE_DIR",
            "writeInputAck",
            "privateFile",
            "INPUT_CHANNEL_VERSION",
            "channelPrompts",
            "delete process.env[name]",
        ] {
            assert!(bridge.contains(needle), "pi bridge contains {needle}");
        }
        assert!(
            bridge.contains("if (!process.env[\"TTY7_AGENT_INPUT\"] === \"1\")")
                || bridge.contains("process.env[\"TTY7_AGENT_INPUT\"] === \"1\"")
        );
        assert!(
            bridge.contains("if (!process.env[\"TTY7\"]) return;"),
            "the extension default stays inert outside a tty7 pane"
        );
        // Old installed templates lacking the input channel are outdated and
        // refreshed by the existing content comparison.
        let base = std::env::temp_dir().join(format!(
            "tty7-pi-input-template-outdated-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let target = HookTarget::remote(&*host, base.clone());
        let path = HookAgent::Pi.target_path(&target);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let expected = pi_extension_ts(&target, HookAgent::Pi).unwrap();
        let old = expected.replace("input-capability", "legacy-hook-event");
        std::fs::write(&path, old).unwrap();
        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Outdated);
        assert_eq!(refresh_hooks(&target), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(hooks_state(&target, HookAgent::Pi), HooksState::Installed);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn pi_extension_input_queue_round_trip_with_a_fake_pi_host() {
        use crate::core::agent_input::{
            AGENT_SESSION_ID_ENV, AGENT_SESSION_INPUT_ENV, AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
            AgentSessionInputQueue, ack_path, enqueue_item, prepare_queue_dir, queue_path,
            write_queue,
        };
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Command;

        let version = match Command::new("node").arg("--version").output() {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            _ => return, // default CI has no node and must still pass
        };
        let mut parts = version.trim_start_matches('v').split('.');
        let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if (major, minor) < (22, 6) {
            return;
        }

        let dir = tempfile::TempDir::new().unwrap();
        let qdir = dir.path().join("agent-session-input");
        prepare_queue_dir(&qdir).unwrap();
        let hook_log = dir.path().join("hook.log");
        let script = dir.path().join("record-hook.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n{\n  printf 'ARGS:%s\\n' \"$*\"\n  cat\n  printf '\\n---\\n'\n} >> \"$TTY7_TEST_HOOK_LOG\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = FakeRemote::shared();
        let target = HookTarget {
            host: &*host,
            home: dir.path().to_path_buf(),
            exe: script.clone(),
        };
        let template = pi_extension_ts(&target, HookAgent::Pi).unwrap();
        let template_path = dir.path().join("pi-bridge.ts");
        std::fs::write(&template_path, &template).unwrap();
        let harness_path = dir.path().join("harness.mjs");
        std::fs::write(
            &harness_path,
            r#"
import { pathToFileURL } from "node:url";
const mod = await import(pathToFileURL(process.argv[2]).href);
const calls = [];
const handlers = {};
let fail = Number(process.env.FAIL_COUNT || "0");
const pi = {
  on(name, fn) { handlers[name] = fn; },
  sendUserMessage(text, opts) {
    calls.push({ text, opts: opts ?? null });
    if (fail > 0) {
      fail -= 1;
      return Promise.reject(new Error("fake failure"));
    }
    return Promise.resolve();
  },
};
mod.default(pi);
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
await wait(Number(process.env.WAIT_MS || "350"));
if (process.env.ECHO === "1" && handlers["before_agent_start"]) {
  handlers["before_agent_start"]({ prompt: process.env.ECHO_TEXT }, {});
}
await wait(80);
console.log(JSON.stringify({ calls, handlerNames: Object.keys(handlers) }));
"#,
        )
        .unwrap();

        let id = crate::core::agent_session::AgentSessionId::new();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let make_queue = |text: &str| {
            let mut queue = AgentSessionInputQueue::new(id);
            enqueue_item(&mut queue, text, now_ms).unwrap();
            write_queue(&qdir, &queue).unwrap();
            queue
        };
        let run_node = |envs: &[(&str, String)]| -> serde_json::Value {
            let mut cmd = Command::new("node");
            cmd.arg("--experimental-strip-types")
                .arg(&harness_path)
                .arg(&template_path)
                .env("TTY7_TEST_HOOK_LOG", &hook_log)
                .env("TTY7", "1")
                .env("WAIT_MS", "350");
            for (k, v) in envs {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("run node fake pi host");
            assert!(
                out.status.success(),
                "node harness failed: {}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice(&out.stdout).expect("harness prints JSON")
        };

        // 1. Opt-in delivery: raw slash/multibyte text is passed verbatim to
        // sendUserMessage(followUp); acceptance is written to the 0600 ack
        // file; capability and session hooks are emitted.
        let live_text = "/model raw é 秘密";
        let queue = make_queue(live_text);
        let _ = std::fs::remove_file(&hook_log);
        let out = run_node(&[
            (AGENT_SESSION_INPUT_ENV, "1".into()),
            (AGENT_SESSION_ID_ENV, id.to_string()),
            (
                AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
                qdir.to_string_lossy().into(),
            ),
        ]);
        let calls = out["calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1, "{out}");
        assert_eq!(calls[0]["text"], live_text);
        assert_eq!(calls[0]["opts"]["deliverAs"], "followUp");
        let ack = crate::core::agent_input::load_ack(&qdir, id)
            .unwrap()
            .expect("extension wrote an ack");
        assert_eq!(ack.channel_id, queue.channel_id);
        assert_eq!(ack.acked.len(), 1);
        assert_eq!(ack.acked[0].message_id, queue.items[0].message_id);
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(ack_path(&qdir, id))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let ack_bytes = std::fs::read(ack_path(&qdir, id)).unwrap();
        assert!(!String::from_utf8_lossy(&ack_bytes).contains(live_text));
        assert!(
            queue_path(&qdir, id).exists(),
            "the extension itself never deletes the daemon's queue file"
        );
        let log = std::fs::read_to_string(&hook_log).unwrap();
        assert!(log.contains("agent-hook pi input-capability"), "{log}");
        assert!(log.contains("\"version\":1"), "{log}");
        assert!(
            !log.contains(live_text),
            "queue text never enters hook events: {log}"
        );

        // 2. Retry after both followUp and plain send reject, expired items
        // are skipped, and a channel prompt is not echoed into prompt-submit.
        let retry_text = "/raw retry secret";
        // A fresh channel with one live and one already-expired item.
        let mut q = AgentSessionInputQueue::new(id);
        enqueue_item(&mut q, retry_text, now_ms).unwrap();
        let mut expired = enqueue_item(&mut q, "/expired secret", 1).unwrap();
        q.items.pop();
        expired.created_at_ms = 1;
        expired.expires_at_ms = 2;
        q.items.push(expired);
        write_queue(&qdir, &q).unwrap();
        let _ = std::fs::remove_file(&ack_path(&qdir, id));
        let _ = std::fs::remove_file(&hook_log);
        let out = run_node(&[
            (AGENT_SESSION_INPUT_ENV, "1".into()),
            (AGENT_SESSION_ID_ENV, id.to_string()),
            (
                AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
                qdir.to_string_lossy().into(),
            ),
            ("FAIL_COUNT", "2".into()),
            ("WAIT_MS", "700".into()),
            ("ECHO", "1".into()),
            ("ECHO_TEXT", retry_text.into()),
        ]);
        let calls = out["calls"].as_array().unwrap();
        assert_eq!(
            calls.len(),
            3,
            "first attempt fails twice then retries: {out}"
        );
        assert!(calls.iter().all(|call| call["text"] == retry_text), "{out}");
        assert_eq!(calls[0]["opts"]["deliverAs"], "followUp");
        assert!(calls[1]["opts"].is_null());
        assert_eq!(calls[2]["opts"]["deliverAs"], "followUp");
        let ack = crate::core::agent_input::load_ack(&qdir, id)
            .unwrap()
            .expect("retry ack");
        assert_eq!(ack.acked.len(), 1);
        assert_eq!(ack.acked[0].message_id, q.items[0].message_id);
        let log = std::fs::read_to_string(&hook_log).unwrap();
        assert!(log.contains("agent-hook pi prompt-submit"), "{log}");
        assert!(
            !log.contains(retry_text),
            "the queued prompt text is not echoed into prompt-submit: {log}"
        );

        // 3. Default off: without TTY7_AGENT_INPUT no poll, no ack, no
        // capability hook, and no call to sendUserMessage.
        let _ = std::fs::remove_file(&ack_path(&qdir, id));
        let _ = std::fs::remove_file(&hook_log);
        let out = run_node(&[
            (AGENT_SESSION_ID_ENV, id.to_string()),
            (
                AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
                qdir.to_string_lossy().into(),
            ),
        ]);
        assert!(
            out["calls"].as_array().unwrap().is_empty(),
            "input channel must be opt-in: {out}"
        );
        assert!(!ack_path(&qdir, id).exists());
        let log = std::fs::read_to_string(&hook_log).unwrap();
        assert!(log.contains("agent-hook pi session-start"), "{log}");
        assert!(!log.contains("input-capability"), "{log}");
    }
}

/// Who in and under a traced Pi gets its input channel, with the extension run
/// for real in node.
#[cfg(all(test, unix))]
mod pi_input_channel_tests {
    use super::*;
    use crate::core::agent_input::{
        AGENT_SESSION_ID_ENV, AGENT_SESSION_INPUT_ENV, AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
        AgentSessionInputQueue, enqueue_item, prepare_queue_dir, queue_path, write_queue,
    };
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    /// `load` is what Pi does with the file at every start of a session and at
    /// `/reload`, which evaluates it anew. The message comes once `load` ran,
    /// as a user's does.
    const HARNESS: &str = r#"
import { spawnSync } from "node:child_process";
import { renameSync } from "node:fs";
import { pathToFileURL } from "node:url";
const [harness, bridge, step] = process.argv.slice(1);
let loads = 0;
async function load() {
  const url = `${pathToFileURL(bridge).href}?${++loads}`;
  const got = [];
  const handlers = {};
  (await import(url)).default({
    on(name, fn) { handlers[name] = fn; },
    sendUserMessage(text) { got.push(text); },
  });
  return { got, end: () => handlers["session_shutdown"]({}, {}) };
}
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const message = () => renameSync(process.env.TEST_MESSAGE, process.env.TEST_QUEUE);
async function delivered(...sessions) {
  for (let n = 0; n < 200 && !sessions.some((s) => s.got.length); n++) await wait(50);
  await wait(600);
  return sessions.map((s) => s.got);
}
let out;
if (step === "tool") {
  const outer = await load();
  message();
  // The way a tool of the agent runs a command: with this environment as it
  // is now. Nothing else runs here until it is done.
  const tool = spawnSync(
    process.execPath,
    ["--experimental-strip-types", harness, bridge, "inner"],
    { env: { ...process.env, TEST_LOG: process.env.TEST_LOG + ".inner" } },
  );
  out = { inner: JSON.parse(String(tool.stdout)), outer: (await delivered(outer))[0] };
} else if (step === "inner") {
  const channel = ["TTY7_AGENT_INPUT", "TTY7_AGENT_SESSION_ID", "TTY7_AGENT_INPUT_QUEUE_DIR"];
  const env = channel.filter((name) => name in process.env);
  const inner = await load();
  await wait(600);
  out = { env, got: inner.got };
} else if (step === "reload") {
  const first = await load();
  const beside = await load();
  first.end();
  const reloaded = await load();
  message();
  out = await delivered(first, beside, reloaded);
}
console.log(JSON.stringify(out));
"#;

    /// What the harness printed, and what the extension reported: in the Pi the
    /// harness is, and in the one a tool of it ran. `None` without a node that
    /// takes the extension as it is.
    fn run(step: &str, id: &str) -> Option<(serde_json::Value, String, String)> {
        let version = Command::new("node").arg("--version").output().ok()?;
        let version = String::from_utf8_lossy(&version.stdout).into_owned();
        let mut parts = version.trim().trim_start_matches('v').split('.');
        let mut part = || parts.next().and_then(|s| s.parse::<u32>().ok());
        if (part()?, part()?) < (22, 6) {
            return None;
        }

        let dir = tempfile::TempDir::new().unwrap();
        let at = |name: &str| dir.path().join(name);
        // Written where the extension does not look, and moved from there.
        let session = id.parse().unwrap();
        for queues in ["queues", "later"] {
            prepare_queue_dir(&at(queues)).unwrap();
        }
        let mut queue = AgentSessionInputQueue::new(session);
        let now = crate::daemon::agent_sessions::system_now_ms();
        enqueue_item(&mut queue, "for the outer one", now).unwrap();
        write_queue(&at("later"), &queue).unwrap();

        let exe = at("hook.sh");
        std::fs::write(
            &exe,
            "#!/bin/sh\ncat >/dev/null\necho \"$3 $TTY7_AGENT_INPUT $TTY7_AGENT_SESSION_ID\" >> \"$TEST_LOG\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = crate::host::local::LocalHost::new();
        let target = HookTarget {
            host: &*host,
            home: dir.path().to_path_buf(),
            exe,
        };
        std::fs::write(
            at("bridge.ts"),
            pi_extension_ts(&target, HookAgent::Pi).unwrap(),
        )
        .unwrap();
        std::fs::write(at("harness.mjs"), HARNESS).unwrap();

        let out = Command::new("node")
            .arg("--experimental-strip-types")
            .args([at("harness.mjs"), at("bridge.ts"), PathBuf::from(step)])
            .env("TTY7", "1")
            .env(AGENT_SESSION_INPUT_ENV, "1")
            .env(AGENT_SESSION_ID_ENV, id)
            .env(AGENT_SESSION_INPUT_QUEUE_DIR_ENV, at("queues"))
            .env("TEST_MESSAGE", queue_path(&at("later"), session))
            .env("TEST_QUEUE", queue_path(&at("queues"), session))
            .env("TEST_LOG", at("log"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let log = |name: &str| std::fs::read_to_string(at(name)).unwrap_or_default();
        Some((
            serde_json::from_slice(&out.stdout).unwrap(),
            log("log"),
            log("log.inner"),
        ))
    }

    fn announced(id: &str) -> String {
        format!("input-capability 1 {id}\n")
    }

    #[test]
    fn a_pi_that_a_tool_of_a_traced_one_starts_gets_none_of_its_input() {
        let id = crate::core::agent_session::AgentSessionId::new().to_string();
        let Some((out, log, inner_log)) = run("tool", &id) else {
            return;
        };
        assert_eq!(
            out,
            serde_json::json!({
                "outer": ["for the outer one"],
                "inner": { "env": [], "got": [] },
            })
        );
        assert_eq!(log.matches(&announced(&id)).count(), 1, "{log}");
        assert!(inner_log.contains("session-start"), "{inner_log}");
        assert!(!inner_log.contains("input-capability"), "{inner_log}");
    }

    /// The channel is of the session that Pi runs: it goes on in what a reload
    /// or `/new` puts in its place, and not in one that an extension opens
    /// beside it in the same process.
    #[test]
    fn a_reload_of_pi_keeps_its_input_and_a_session_beside_it_gets_none() {
        let id = crate::core::agent_session::AgentSessionId::new().to_string();
        let Some((out, log, _)) = run("reload", &id) else {
            return;
        };
        assert_eq!(out, serde_json::json!([[], [], ["for the outer one"]]));
        assert_eq!(log.matches(&announced(&id)).count(), 2, "{log}");
    }
}

#[cfg(test)]
mod claude_call_tests {
    use super::*;
    use crate::core::agent_hook_route::{HookEventName, HookPayload, parse_hook_payload};
    use crate::core::agent_session::ActivityCall;
    use crate::core::cli_agent::{AgentEventKind, parse_agent_event_body};
    use serde_json::{Value, json};

    fn body(event: &str, input: &Value) -> String {
        let input = input.to_string();
        let event = effective_event("claude", event, &input).expect("reported");
        build_hook_body("claude", event, &input)
    }

    fn report(event: &str, input: &Value) -> HookPayload {
        parse_hook_payload(body(event, input).as_bytes()).unwrap()
    }

    fn own_call() -> Value {
        json!({
            "session_id": "main", "tool_name": "Bash", "tool_use_id": "toolu_1",
            "tool_input": { "command": "make check", "description": "Run the checks" },
            "tool_response": "RAW_OUTPUT", "error": "Exit code 2", "duration_ms": 9,
        })
    }

    /// Which call it is, and nothing else that is about a call only.
    #[test]
    fn claude_in_the_pane_says_which_calls_begin_and_end() {
        for (event, sent, failed) in [
            ("tool-start", HookEventName::ToolStart, None),
            ("tool-complete", HookEventName::ToolComplete, Some(false)),
            // Not `tool-complete`, which moves the pane's status.
            ("tool-failed", HookEventName::ToolEnd, Some(true)),
        ] {
            let told = report(event, &own_call());
            assert_eq!(told.event, sent);
            let id = Some("toolu_1".to_string());
            let call = ActivityCall {
                id,
                failed,
                ..ActivityCall::default()
            };
            assert_eq!(told.call, Some(call), "{event}");
        }
    }

    #[test]
    fn a_call_without_an_id_is_not_reported_when_it_begins() {
        let mut input = own_call();
        input.as_object_mut().unwrap().remove("tool_use_id");
        for event in ["tool-start", "tool-failed"] {
            let input = input.to_string();
            assert_eq!(effective_event("claude", event, &input), None, "{event}");
        }
        assert_eq!(report("tool-complete", &input).call, None);
    }

    #[test]
    fn the_end_of_all_calls_and_of_an_interrupted_turn_are_claudes() {
        let input = json!({
            "session_id": "main", "source": "user",
            "tool_calls": [{ "tool_use_id": "toolu_1", "tool_response": "RAW_OUTPUT" }],
        });
        let batch = report("tool-batch-end", &input);
        assert_eq!(batch.event, HookEventName::ToolBatchEnd);
        assert!(!body("tool-batch-end", &input).contains("RAW_OUTPUT"));
        let deep = "[".repeat(200) + &"]".repeat(200);
        for unread in [
            r#"{"agent_id":"a1","session_id":"main","tool_calls":[{"tool_na"#.to_string(),
            format!(r#"{{"agent_id":"a1","session_id":"main","tool_calls":{deep}}}"#),
        ] {
            assert_eq!(effective_event("claude", "tool-batch-end", &unread), None);
        }
        for event in ["tool-batch-end", "interrupted"] {
            assert_eq!(effective_event("grok", event, &input.to_string()), None);
        }
    }

    /// By the terminal as well, which is the only way from another host.
    #[test]
    fn a_turn_that_the_user_ended_says_so() {
        let input = json!({ "session_id": "main", "source": "user" });
        for (event, interrupted) in [("interrupted", true), ("stop", false)] {
            let body = body(event, &input);
            for body in [body.as_str(), &tty_body(event, &body).unwrap()] {
                let told = parse_agent_event_body(body.as_bytes()).unwrap();
                assert_eq!(told.kind, AgentEventKind::Stop);
                assert_eq!(told.interrupted, interrupted, "{event}");
            }
        }
    }

    #[test]
    fn a_notification_says_what_it_is_about() {
        let repeats = |kind: Option<&str>| {
            let mut input = json!({ "session_id": "main", "message": "Claude needs you" });
            if let Some(kind) = kind {
                input["notification_type"] = kind.into();
            }
            report("notification", &input).repeats_a_request()
        };
        assert!(repeats(Some("permission_prompt")));
        assert!(!repeats(Some("elicitation_dialog")));
        assert!(repeats(None), "a hook that does not say");
        assert!(!report("stop", &own_call()).repeats_a_request());
    }

    /// Whoever reads the terminal takes a report for one of the pane's own agent,
    /// and does not get which call it is about.
    #[test]
    fn what_only_tells_calls_apart_stays_off_the_terminal() {
        let input = own_call();
        for (event, sent) in [
            ("tool-start", "tool-start"),
            ("tool-failed", TOOL_FAILED),
            ("tool-batch-end", "tool-batch-end"),
        ] {
            assert_eq!(tty_body(sent, &body(event, &input)), None, "{event}");
        }
        let done = body("tool-complete", &input);
        let done = tty_body("tool-complete", &done).unwrap();
        assert!(!done.contains("toolu_1"), "{done}");
    }
}
