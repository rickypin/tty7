//! `tty7 trace`: a transparent wrapper that reports a virtual session's
//! lifecycle. Phase 1d implements the generic skeleton only: stdout/stderr are
//! inherited directly (never parsed or rewritten), and no stream adapter runs.
//! Daemon unreachable, an old daemon, or report errors are fail-open.

use std::process::{Command, ExitStatus, Stdio};

use anyhow::Result;
use serde_json::{Value, json};
use tty7_core::core::agent_session::{
    AgentSessionId, AgentSessionIdentity, ParentRef, ReportedBy, SessionOutcome,
    normalize_agent_key,
};
use tty7_core::core::cli_agent::CLIAgent;
use tty7_core::daemon::control::{AgentSessionReport, ControlRequest, ReplyOk, feature};

use crate::address::Context;
use crate::backend::Backend;
use crate::cli::{TraceAdapterArg, TraceArgs};
use crate::commands::{Outcome, Report};
use crate::virtual_session::{Placement, resolve_parent, resolve_placement};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceAdapter {
    Generic,
    Pi,
    Claude,
    Codex,
}

impl TraceAdapter {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TraceAdapter::Generic => "generic",
            TraceAdapter::Pi => "pi",
            TraceAdapter::Claude => "claude",
            TraceAdapter::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TraceSelection {
    pub agent: String,
    pub adapter: TraceAdapter,
}

/// Resolve `--agent` / `--adapter` against the wrapped command. `auto` never
/// fails: unknown or unparsable commands resolve to `generic`.
pub(crate) fn select_trace(
    agent_arg: &str,
    adapter_override: Option<TraceAdapterArg>,
    command: &[String],
) -> TraceSelection {
    let normalized = normalize_agent_key(agent_arg);
    let (agent, default_adapter) = if normalized == "auto" {
        match CLIAgent::detect_from_argv(command) {
            Some(CLIAgent::Pi) => ("pi".to_string(), TraceAdapter::Pi),
            Some(CLIAgent::Claude) => ("claude".to_string(), TraceAdapter::Claude),
            Some(CLIAgent::Codex) => ("codex".to_string(), TraceAdapter::Codex),
            _ => ("generic".to_string(), TraceAdapter::Generic),
        }
    } else {
        let agent = if normalized.is_empty() {
            "generic".to_string()
        } else {
            normalized
        };
        let adapter = match agent.as_str() {
            "pi" => TraceAdapter::Pi,
            "claude" => TraceAdapter::Claude,
            "codex" => TraceAdapter::Codex,
            _ => TraceAdapter::Generic,
        };
        (agent, adapter)
    };
    let adapter = adapter_override
        .map(|value| match value {
            TraceAdapterArg::Generic => TraceAdapter::Generic,
            TraceAdapterArg::Pi => TraceAdapter::Pi,
            TraceAdapterArg::Claude => TraceAdapter::Claude,
            TraceAdapterArg::Codex => TraceAdapter::Codex,
        })
        .unwrap_or(default_adapter);
    TraceSelection { agent, adapter }
}

/// The frozen trace identity rule: an explicit instance wins; otherwise a
/// fresh per-invocation token, except when `--external-id` was supplied, where
/// the default is `None` so matching wrappers merge.
pub(crate) fn trace_instance(explicit: Option<&str>, has_external_id: bool) -> Option<String> {
    match explicit {
        Some(instance) => Some(instance.to_string()),
        None if has_external_id => None,
        None => Some(format!("trace-{}", AgentSessionId::new())),
    }
}

pub(crate) fn trace(
    args: TraceArgs,
    ctx: &Context,
    backend: &mut dyn Backend,
    json_mode: bool,
    quiet: bool,
) -> Result<Outcome> {
    if args.cmd.is_empty() {
        return Ok(Outcome::Usage(
            "`trace` requires a command after `--`".to_string(),
        ));
    }
    let selection = select_trace(&args.agent, args.adapter, &args.cmd);
    let parent = match resolve_parent(args.parent.as_deref(), args.session.as_deref(), ctx) {
        Ok(parent) => parent,
        Err(message) => return Ok(Outcome::Usage(message)),
    };
    let cwd = std::env::current_dir()
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let instance = trace_instance(args.instance.as_deref(), args.external_id.is_some());

    let mut errors = Vec::new();
    let mut session_id = None;
    match report_trace_start(
        &args,
        parent.as_ref(),
        &selection,
        cwd.as_deref(),
        instance,
        ctx.ws.as_deref(),
        backend,
    ) {
        Ok(id) => session_id = Some(id),
        Err(message) => errors.push(message),
    }

    let Some((program, command_args)) = args.cmd.split_first() else {
        unreachable!("checked above");
    };
    let child = Command::new(program)
        .args(command_args)
        .env("TTY7_TRACED", "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            let message = format!("could not run {program}: {error}");
            if let Some(id) = session_id {
                if let Err(error) = report_trace_end(backend, id, SessionOutcome::Failed) {
                    errors.push(format!("reporting trace end: {error:#}"));
                }
            }
            errors.push(message.clone());
            emit_diagnostics(json_mode, quiet, &selection, session_id, &errors);
            if !json_mode {
                eprintln!("tty7: trace: {message}");
            }
            return Ok(Outcome::Exit(127, empty_report()));
        }
    };

    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            let message = format!("waiting for {program}: {error}");
            if let Some(id) = session_id {
                if let Err(error) = report_trace_end(backend, id, SessionOutcome::Unknown) {
                    errors.push(format!("reporting trace end: {error:#}"));
                }
            }
            errors.push(message.clone());
            emit_diagnostics(json_mode, quiet, &selection, session_id, &errors);
            if !json_mode {
                eprintln!("tty7: trace: {message}");
            }
            return Ok(Outcome::Exit(1, empty_report()));
        }
    };
    let (code, outcome) = exit_code_and_outcome(status);
    if let Some(id) = session_id {
        if let Err(error) = report_trace_end(backend, id, outcome) {
            errors.push(format!("reporting trace end: {error:#}"));
        }
    }
    emit_diagnostics(json_mode, quiet, &selection, session_id, &errors);
    Ok(Outcome::Exit(code, empty_report()))
}

fn empty_report() -> Report {
    Report {
        human: String::new(),
        json: Value::Null,
    }
}

pub(crate) fn report_trace_start(
    args: &TraceArgs,
    parent: Option<&ParentRef>,
    selection: &TraceSelection,
    cwd: Option<&str>,
    instance: Option<String>,
    env_workspace: Option<&str>,
    backend: &mut dyn Backend,
) -> std::result::Result<AgentSessionId, String> {
    let hello = backend
        .hello()
        .map_err(|e| format!("could not reach tty7 server: {e:#}"))?;
    if !hello.has_feature(feature::AGENT_SESSIONS) {
        return Err("server does not support virtual agent sessions".to_string());
    }
    let machine = match backend.control(ControlRequest::MachineGet) {
        Ok(ReplyOk::MachineTree(machine)) => *machine,
        Ok(other) => {
            return Err(format!("the server answered MachineGet with {other:?}"));
        }
        Err(e) => return Err(format!("reading the machine tree: {e:#}")),
    };
    let Placement {
        workspace,
        project_root,
        group,
    } = resolve_placement(
        &machine,
        parent,
        args.workspace.as_deref(),
        env_workspace,
        cwd,
        args.project.as_deref(),
    )
    .map_err(|e| format!("resolving trace placement: {e:#}"))?;
    let identity = AgentSessionIdentity {
        parent: parent.cloned(),
        agent: selection.agent.clone(),
        external_id: args.external_id.clone(),
        external_sub_id: args.external_sub_id.clone(),
        instance,
    }
    .normalize()
    .map_err(|e| format!("invalid trace identity: {e}"))?;
    let report = AgentSessionReport::Start {
        id: None,
        identity,
        title: args.name.clone(),
        cwd: cwd.map(str::to_string),
        project_root,
        group,
        workspace: Some(workspace),
        resumable: args.resumable,
        capabilities: Default::default(),
        reported_by: ReportedBy::Trace,
    };
    match backend.control(ControlRequest::AgentSessionReport { report }) {
        Ok(ReplyOk::AgentSessionReport(ack)) => Ok(ack.id),
        Ok(other) => Err(format!(
            "the server answered AgentSessionReport with {other:?}"
        )),
        Err(e) => Err(format!("reporting trace start: {e:#}")),
    }
}

pub(crate) fn report_trace_end(
    backend: &mut dyn Backend,
    id: AgentSessionId,
    outcome: SessionOutcome,
) -> Result<()> {
    let report = AgentSessionReport::End {
        id,
        outcome,
        message: None,
        reported_by: Some(ReportedBy::Trace),
    };
    match backend.control(ControlRequest::AgentSessionReport { report })? {
        ReplyOk::AgentSessionReport(_) => Ok(()),
        other => anyhow::bail!("the server answered AgentSessionReport with {other:?}"),
    }
}

fn exit_code_and_outcome(status: ExitStatus) -> (i32, SessionOutcome) {
    if let Some(code) = status.code() {
        let outcome = if code == 0 {
            SessionOutcome::Succeeded
        } else {
            SessionOutcome::Failed
        };
        return (code, outcome);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return (128 + signal, SessionOutcome::Cancelled);
        }
    }
    (1, SessionOutcome::Unknown)
}

fn emit_diagnostics(
    json_mode: bool,
    quiet: bool,
    selection: &TraceSelection,
    session_id: Option<AgentSessionId>,
    errors: &[String],
) {
    if !json_mode || quiet || errors.is_empty() {
        return;
    }
    let value = json!({
        "kind": "trace",
        "agent": selection.agent,
        "adapter": selection.adapter.as_str(),
        "session_id": session_id.map(|id| id.to_string()),
        "reported": session_id.is_some(),
        "errors": errors,
    });
    eprintln!("{value}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use tty7_core::core::agent_session::SessionGroup;
    use tty7_core::daemon::control::{AgentSessionReportAck, feature};

    use crate::backend::mock::MockBackend;
    use crate::cli::Cli;
    use crate::commands::execute;
    use crate::testbed::two_workspace_machine;

    fn trace_args(args: &[&str]) -> TraceArgs {
        let mut full = vec!["tty7", "trace"];
        full.extend(args);
        let Some(crate::cli::Command::Trace(trace)) =
            Cli::try_parse_from(full).expect("parse trace").command
        else {
            panic!("not trace");
        };
        trace
    }

    #[test]
    fn auto_selection_detects_supported_agents_and_falls_back_to_generic() {
        let cmd = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        for (argv, agent, adapter) in [
            (vec!["pi", "-p"], "pi", TraceAdapter::Pi),
            (vec!["/usr/bin/claude"], "claude", TraceAdapter::Claude),
            (vec!["claude-code"], "claude", TraceAdapter::Claude),
            (vec!["codex-cli", "exec"], "codex", TraceAdapter::Codex),
            (
                vec!["node", "/opt/claude/cli.js"],
                "claude",
                TraceAdapter::Claude,
            ),
            (vec!["cursor-agent"], "generic", TraceAdapter::Generic),
            (vec!["not-an-agent"], "generic", TraceAdapter::Generic),
        ] {
            let selection = select_trace("auto", None, &cmd(&argv));
            assert_eq!(
                (selection.agent.as_str(), selection.adapter),
                (agent, adapter),
                "{argv:?}"
            );
        }
        let selection = select_trace("auto", None, &[]);
        assert_eq!(
            (selection.agent.as_str(), selection.adapter),
            ("generic", TraceAdapter::Generic)
        );

        // Explicit slugs normalize through the shared key rule; aliases pick
        // their canonical adapter and other slugs stay generic.
        for (agent_arg, agent, adapter) in [
            ("Claude-Code", "claude", TraceAdapter::Claude),
            ("codex-cli", "codex", TraceAdapter::Codex),
            ("pi", "pi", TraceAdapter::Pi),
            ("generic", "generic", TraceAdapter::Generic),
            ("cursor-agent", "cursor", TraceAdapter::Generic),
            ("My-Agent", "my-agent", TraceAdapter::Generic),
        ] {
            let selection = select_trace(agent_arg, None, &cmd(&["whatever"]));
            assert_eq!(
                (selection.agent.as_str(), selection.adapter),
                (agent, adapter),
                "{agent_arg}"
            );
        }

        // An explicit adapter overrides only the adapter, not the agent key.
        let selection = select_trace(
            "claude",
            Some(TraceAdapterArg::Generic),
            &cmd(&["whatever"]),
        );
        assert_eq!(
            (selection.agent.as_str(), selection.adapter),
            ("claude", TraceAdapter::Generic)
        );
        let selection = select_trace("generic", Some(TraceAdapterArg::Pi), &cmd(&["x"]));
        assert_eq!(
            (selection.agent.as_str(), selection.adapter),
            ("generic", TraceAdapter::Pi)
        );
        let selection = select_trace(
            "auto",
            Some(TraceAdapterArg::Codex),
            &cmd(&["not-an-agent"]),
        );
        assert_eq!(
            (selection.agent.as_str(), selection.adapter),
            ("generic", TraceAdapter::Codex)
        );
    }

    #[test]
    fn trace_instance_rule_matches_the_frozen_identity_contract() {
        let generated = trace_instance(None, false).expect("generated token");
        let prefix = generated.strip_prefix("trace-").expect("trace- prefix");
        prefix
            .parse::<AgentSessionId>()
            .expect("the generated token is a UUID");
        let other = trace_instance(None, false).unwrap();
        assert_ne!(generated, other);
        assert_eq!(trace_instance(None, true), None);
        assert_eq!(
            trace_instance(Some("explicit"), true).as_deref(),
            Some("explicit")
        );
        assert_eq!(
            trace_instance(Some("explicit"), false).as_deref(),
            Some("explicit")
        );
    }

    #[test]
    fn report_trace_start_sends_trace_identity_and_placement() {
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let ws = backend.machine.workspaces[0].id;
        let project_dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(project_dir.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let id = AgentSessionId::new();
        backend
            .replies
            .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id,
                revision: 1,
                created: true,
                applied: true,
            }));
        let mut args = trace_args(&[
            "--agent",
            "claude-code",
            "--name",
            "run it",
            "--workspace",
            &ws.to_string(),
            "--project",
            project_dir.path().to_str().unwrap(),
            "--instance",
            "inst-1",
            "--external-id",
            "ext-1",
            "--external-sub-id",
            "sub-1",
            "--resumable",
            "--",
            "claude",
            "-p",
        ]);
        let workspace = ws.to_string();
        args.workspace = Some(workspace);
        let selection = select_trace(&args.agent, args.adapter, &args.cmd);
        let got = report_trace_start(
            &args,
            Some(&ParentRef::Pane { pane: 3 }),
            &selection,
            None,
            Some("inst-1".into()),
            None,
            &mut backend,
        )
        .unwrap();
        assert_eq!(got, id);
        assert_eq!(backend.control_calls[0], ControlRequest::MachineGet);
        let Some(ControlRequest::AgentSessionReport {
            report:
                AgentSessionReport::Start {
                    identity,
                    title,
                    project_root,
                    group,
                    workspace,
                    resumable,
                    reported_by,
                    ..
                },
        }) = backend.control_calls.last()
        else {
            panic!("no Start report sent: {:?}", backend.control_calls);
        };
        assert_eq!(identity.parent, Some(ParentRef::Pane { pane: 3 }));
        assert_eq!(identity.agent, "claude");
        assert_eq!(identity.external_id.as_deref(), Some("ext-1"));
        assert_eq!(identity.external_sub_id.as_deref(), Some("sub-1"));
        assert_eq!(identity.instance.as_deref(), Some("inst-1"));
        assert_eq!(title.as_deref(), Some("run it"));
        assert_eq!(project_root.as_deref(), Some(canonical.as_str()));
        assert_eq!(
            group,
            &Some(SessionGroup::Repo {
                root: canonical.clone()
            })
        );
        assert_eq!(*workspace, Some(ws));
        assert!(*resumable);
        assert_eq!(*reported_by, ReportedBy::Trace);
    }

    #[test]
    fn report_trace_start_is_fail_open_for_unreachable_or_unsupported_daemons() {
        let args = trace_args(&[
            "--agent",
            "generic",
            "--workspace",
            "whatever",
            "--",
            "echo",
            "hi",
        ]);
        let selection = select_trace("generic", None, &args.cmd);

        let mut backend = MockBackend::default();
        backend.features.retain(|f| f != feature::AGENT_SESSIONS);
        let err = report_trace_start(
            &args,
            None,
            &selection,
            None,
            Some("trace-x".into()),
            None,
            &mut backend,
        )
        .unwrap_err();
        assert!(err.contains("server does not support virtual agent sessions"));
        assert!(
            backend.control_calls.is_empty(),
            "no new request goes to an old daemon"
        );

        let mut backend = MockBackend::default();
        backend.unreachable = true;
        let err = report_trace_start(
            &args,
            None,
            &selection,
            None,
            Some("trace-x".into()),
            None,
            &mut backend,
        )
        .unwrap_err();
        assert!(err.contains("could not reach"), "{err}");
        assert!(backend.control_calls.is_empty());
    }

    #[test]
    fn report_trace_end_sends_end_with_trace_source() {
        let id = AgentSessionId::new();
        let mut backend = MockBackend::default();
        backend
            .replies
            .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id,
                revision: 2,
                created: false,
                applied: true,
            }));
        report_trace_end(&mut backend, id, SessionOutcome::Cancelled).unwrap();
        let Some(ControlRequest::AgentSessionReport {
            report:
                AgentSessionReport::End {
                    id: seen,
                    outcome,
                    message,
                    reported_by,
                },
        }) = backend.control_calls.last()
        else {
            panic!("no End report sent: {:?}", backend.control_calls);
        };
        assert_eq!(*seen, id);
        assert_eq!(*outcome, SessionOutcome::Cancelled);
        assert!(*message == None);
        assert_eq!(*reported_by, Some(ReportedBy::Trace));
    }

    #[cfg(unix)]
    #[test]
    fn trace_runs_child_and_reports_lifecycle_through_a_mock_daemon() {
        let machine = two_workspace_machine();
        let ws = machine.workspaces[0].id;
        let mut backend = MockBackend::with_machine(machine);
        let id = AgentSessionId::new();
        for revision in [1, 2] {
            backend
                .replies
                .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                    id,
                    revision,
                    created: revision == 1,
                    applied: true,
                }));
        }
        let ws_arg = ws.to_string();
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "trace",
                "--agent",
                "generic",
                "--workspace",
                &ws_arg,
                "--",
                "/bin/sh",
                "-c",
                "exit 7",
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        match out {
            Outcome::Exit(7, report) => {
                assert!(report.human.is_empty());
                assert!(
                    report.json.is_null(),
                    "--json diagnostics never touch stdout"
                );
            }
            other => panic!("expected child exit 7, got {other:?}"),
        }
        let reports: Vec<&ControlRequest> = backend
            .control_calls
            .iter()
            .filter(|req| matches!(req, ControlRequest::AgentSessionReport { .. }))
            .collect();
        assert_eq!(reports.len(), 2, "{:?}", backend.control_calls);
        assert!(matches!(
            backend.control_calls.first(),
            Some(ControlRequest::MachineGet)
        ));
        assert!(matches!(
            reports[0],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Start { .. }
            }
        ));
        assert!(matches!(
            reports[1],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    outcome: SessionOutcome::Failed,
                    ..
                }
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn trace_spawn_failure_after_successful_start_reports_failed_end() {
        let machine = two_workspace_machine();
        let ws = machine.workspaces[0].id;
        let mut backend = MockBackend::with_machine(machine);
        let id = AgentSessionId::new();
        for revision in [1, 2] {
            backend
                .replies
                .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                    id,
                    revision,
                    created: revision == 1,
                    applied: true,
                }));
        }
        let ws_arg = ws.to_string();
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "--json",
                "--quiet",
                "trace",
                "--agent",
                "generic",
                "--workspace",
                &ws_arg,
                "--",
                "/definitely/not/a/real/tty7-trace-program",
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(127, _)), "{out:?}");

        let reports: Vec<&ControlRequest> = backend
            .control_calls
            .iter()
            .filter(|req| matches!(req, ControlRequest::AgentSessionReport { .. }))
            .collect();
        assert_eq!(reports.len(), 2, "{:?}", backend.control_calls);
        assert!(matches!(
            reports[0],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Start { .. }
            }
        ));
        assert!(matches!(
            reports[1],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    id: seen,
                    outcome: SessionOutcome::Failed,
                    ..
                }
            } if *seen == id
        ));
    }

    #[cfg(unix)]
    #[test]
    fn trace_is_fail_open_when_daemon_is_unreachable_and_sets_traced_env() {
        let mut backend = MockBackend::default();
        backend.unreachable = true;
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "trace",
                "--agent",
                "auto",
                "--",
                "/bin/sh",
                "-c",
                r#"test "$TTY7_TRACED" = 1 && exit 9"#,
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        match out {
            Outcome::Exit(9, report) => {
                assert!(report.human.is_empty());
                assert!(report.json.is_null());
            }
            other => panic!("expected child exit 9, got {other:?}"),
        }
        assert!(backend.control_calls.is_empty());

        // Unsupported old daemon: also fail-open and no new requests.
        let mut backend = MockBackend::default();
        backend.features.retain(|f| f != feature::AGENT_SESSIONS);
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "trace",
                "--agent",
                "generic",
                "--",
                "/bin/sh",
                "-c",
                r#"test "$TTY7_TRACED" = 1 && exit 11"#,
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(11, _)));
        assert!(backend.control_calls.is_empty());
    }
}
