//! CLI side of virtual agent sessions: `tty7 agent-session ...`, shared
//! parent/placement resolution for `tty7 trace`, and the summary helpers
//! `tty7 agents` merges into its output.

use std::io::Read as _;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::json;
use tty7_core::core::agent_session::{
    ActivityPhase, AgentSessionAction, AgentSessionEventKind, AgentSessionId, AgentSessionIdentity,
    AgentSessionSummary, ParentRef, ReportedBy, SessionGroup, SessionOutcome, SessionPhase,
    WaitingKind, normalize_agent_key, plan_agent_session_action,
};
use tty7_core::core::agent_session_history::{
    AgentSessionHistorySettings, HISTORY_DIR_NAME, read_local_history,
};
use tty7_core::core::cli_agent::{CLIAgent, command_argv};
use tty7_core::core::config::{Config, config_dir_path};
use tty7_core::core::git::{RepoProbe, probe_repo};
use tty7_core::core::group_key::{AutoKey, pinned_folder_for};
use tty7_core::core::machine::PaneSeed;
use tty7_core::core::machine::{Machine, Workspace};
use tty7_core::core::session::WorkspaceId;
use tty7_core::daemon::control::{
    AgentSessionInputState, AgentSessionInputStatusReply, AgentSessionLogReply, AgentSessionReport,
    AgentSessionReportAck, ControlRequest, ReplyOk, feature,
};
use tty7_core::host::local::LocalHost;

use crate::address::{self, Context};
use crate::backend::Backend;
use crate::cli::{
    ActivityPhaseArg, AgentSessionCmd, AgentSessionEndArgs, AgentSessionEventArg,
    AgentSessionEventArgs, AgentSessionInputArgs, AgentSessionInputStatusArgs,
    AgentSessionStartArgs, OutcomeArg, ReportedByArg, WaitingKindArg,
};
use crate::commands::{Outcome, not_filed, report, tab_made};
use crate::output;
use crate::resolve;

/// Where a new virtual session belongs, resolved before the daemon sees it.
#[derive(Debug, Clone)]
pub(crate) struct Placement {
    pub workspace: WorkspaceId,
    pub project_root: Option<String>,
    pub group: Option<SessionGroup>,
}

/// Resolve parent ownership: explicit `--parent`/`--session`, otherwise a
/// valid `$TTY7_PANE`, otherwise a root session. The error string is a usage
/// error (exit 2).
pub(crate) fn resolve_parent(
    parent: Option<&str>,
    session: Option<&str>,
    ctx: &Context,
) -> std::result::Result<Option<ParentRef>, String> {
    match (parent, session) {
        (Some(parent), Some(session)) => {
            let from_parent = parse_parent_ref(parent)?;
            let from_session = parse_session_ref(session)?;
            if from_parent != from_session {
                return Err(format!(
                    "--parent '{parent}' and --session '{session}' name different parents"
                ));
            }
            Ok(Some(from_session))
        }
        (Some(parent), None) => parse_parent_ref(parent).map(Some),
        (None, Some(session)) => parse_session_ref(session).map(Some),
        (None, None) => Ok(ctx
            .pane
            .as_deref()
            .and_then(|pane| address::parse_pane(pane).ok())
            .map(|pane| ParentRef::Pane { pane })),
    }
}

fn parse_parent_ref(raw: &str) -> std::result::Result<ParentRef, String> {
    if let Ok(id) = raw.parse::<AgentSessionId>() {
        return Ok(ParentRef::Session { id });
    }
    match address::parse_pane(raw) {
        Ok(pane) => Ok(ParentRef::Pane { pane }),
        Err(_) => Err(format!(
            "'{raw}' is not a parent — use %N or N for a pane, or an agent session UUID"
        )),
    }
}

fn parse_session_ref(raw: &str) -> std::result::Result<ParentRef, String> {
    raw.parse::<AgentSessionId>()
        .map(|id| ParentRef::Session { id })
        .map_err(|_| format!("'{raw}' is not an agent session id"))
}

/// Resolve workspace, project root, and group with the frozen ownership rules.
///
/// Explicit `--project` (canonicalized) wins over the cwd repository home;
/// only when neither exists does the parent tab/session fallback apply. The
/// group is resolved from the workspace's pinned folders or the repo root
/// before any parent inheritance, matching the daemon registry.
pub(crate) fn resolve_placement(
    machine: &Machine,
    parent: Option<&ParentRef>,
    explicit_workspace: Option<&str>,
    env_workspace: Option<&str>,
    cwd: Option<&str>,
    explicit_project: Option<&str>,
) -> Result<Placement> {
    let workspace = if let Some(raw) = explicit_workspace {
        resolve::workspace(machine, &address::parse_workspace(raw))?.id
    } else if let Some(raw) = env_workspace {
        resolve::workspace(machine, &address::parse_workspace(raw))?.id
    } else {
        match parent {
            Some(ParentRef::Pane { pane }) => machine
                .workspaces
                .iter()
                .find(|ws| ws.tabs.iter().any(|tab| tab.root.contains(*pane)))
                .map(|ws| ws.id)
                .ok_or_else(|| anyhow!("workspace required"))?,
            Some(ParentRef::Session { id }) => machine
                .agent_session(*id)
                .map(|summary| summary.workspace)
                .ok_or_else(|| anyhow!("no such agent session"))?,
            None => bail!("workspace required"),
        }
    };
    let ws = machine
        .workspaces
        .iter()
        .find(|ws| ws.id == workspace)
        .ok_or_else(|| anyhow!("no workspace {workspace} on this machine"))?;

    let explicit_project = match explicit_project {
        Some(raw) => Some(canonical_project(raw)?),
        None => None,
    };
    let cwd_repo_root = if explicit_project.is_some() {
        None
    } else {
        cwd_repo_root(cwd)
    };
    let has_explicit_or_repo = explicit_project.is_some() || cwd_repo_root.is_some();
    let (parent_project, parent_group) = if has_explicit_or_repo {
        (None, None)
    } else {
        parent_fallback(ws, machine, parent)
    };
    let project_root = explicit_project.or(cwd_repo_root).or(parent_project);
    let group = if has_explicit_or_repo {
        if let Some(id) = pinned_folder_for(
            &ws.groups.pinned,
            cwd.map(Path::new),
            project_root.as_deref().map(Path::new),
        ) {
            Some(SessionGroup::Pinned { id })
        } else {
            project_root.clone().map(|root| SessionGroup::Repo { root })
        }
    } else {
        parent_group
    };
    Ok(Placement {
        workspace,
        project_root,
        group,
    })
}

fn canonical_project(raw: &str) -> Result<String> {
    let path =
        std::fs::canonicalize(raw).with_context(|| format!("resolving project root {raw}"))?;
    Ok(path.to_string_lossy().into_owned())
}

fn cwd_repo_root(cwd: Option<&str>) -> Option<String> {
    let cwd = cwd.filter(|cwd| !cwd.is_empty())?;
    match probe_repo(&*LocalHost::new(), Path::new(cwd)) {
        RepoProbe::Repo(snapshot) => Some(snapshot.home.to_string_lossy().into_owned()),
        RepoProbe::NotARepo | RepoProbe::Failed => None,
    }
}

fn parent_fallback(
    workspace: &Workspace,
    machine: &Machine,
    parent: Option<&ParentRef>,
) -> (Option<String>, Option<SessionGroup>) {
    match parent {
        Some(ParentRef::Pane { pane }) => {
            let found = std::iter::once(workspace)
                .chain(machine.workspaces.iter().filter(|ws| ws.id != workspace.id))
                .find_map(|ws| {
                    ws.tabs
                        .iter()
                        .find(|tab| tab.root.contains(*pane))
                        .map(|tab| (ws, tab))
                });
            let Some((ws, tab)) = found else {
                return (None, None);
            };
            let auto_group = match tab.last_auto.as_ref() {
                Some(AutoKey::Repo(root)) => Some(SessionGroup::Repo {
                    root: root.to_string_lossy().into_owned(),
                }),
                Some(AutoKey::SshHost(host)) => Some(SessionGroup::SshHost { host: host.clone() }),
                None => None,
            };
            let pinned_group = tab
                .group
                .and_then(|id| ws.groups.get(id).map(|group| (id, group.folder.clone())));
            let pinned = pinned_group
                .as_ref()
                .map(|(id, _)| SessionGroup::Pinned { id: *id });
            let project = tab
                .last_auto
                .as_ref()
                .and_then(|auto| match auto {
                    AutoKey::Repo(root) => Some(root.to_string_lossy().into_owned()),
                    AutoKey::SshHost(_) => None,
                })
                .or_else(|| pinned_group.as_ref().and_then(|(_, folder)| folder.clone()));
            (project, pinned.or(auto_group))
        }
        Some(ParentRef::Session { id }) => machine
            .agent_session(*id)
            .map(|summary| (summary.project_root.clone(), summary.group.clone()))
            .unwrap_or((None, None)),
        None => (None, None),
    }
}

/// Every retained summary in `(workspace, created_at, id)` order.
pub(crate) fn sorted_agent_sessions(machine: &Machine) -> Vec<AgentSessionSummary> {
    let mut sessions: Vec<AgentSessionSummary> = machine
        .workspaces
        .iter()
        .flat_map(|ws| ws.agent_sessions.iter().cloned())
        .collect();
    sessions.sort_by_key(|summary| {
        (
            summary.workspace.to_string(),
            summary.created_at,
            summary.id,
        )
    });
    sessions
}

fn fetch_machine(backend: &mut dyn Backend) -> Result<Machine> {
    match backend.control(ControlRequest::MachineGet)? {
        ReplyOk::MachineTree(machine) => Ok(*machine),
        other => bail!("the server answered MachineGet with {other:?}"),
    }
}

fn ensure_agent_sessions_supported(backend: &mut dyn Backend) -> Result<()> {
    let hello = backend.hello()?;
    if hello.has_feature(feature::AGENT_SESSIONS) {
        Ok(())
    } else {
        bail!("server does not support virtual agent sessions")
    }
}

fn ensure_agent_session_input_supported(backend: &mut dyn Backend) -> Result<()> {
    let hello = backend.hello()?;
    if hello.has_feature(feature::AGENT_SESSIONS) && hello.has_feature(feature::AGENT_SESSION_INPUT)
    {
        Ok(())
    } else {
        bail!("server does not support virtual agent session input")
    }
}

pub(crate) fn agent_session_command(
    command: AgentSessionCmd,
    ctx: &Context,
    backend: &mut dyn Backend,
) -> Result<Outcome> {
    match command {
        AgentSessionCmd::Start(args) => start(args, ctx, backend),
        AgentSessionCmd::Event(args) => event(args, backend),
        AgentSessionCmd::End(args) => end(args, backend),
        AgentSessionCmd::Ls(args) => ls(args, backend),
        AgentSessionCmd::Show(args) => show(&args.id, backend),
        AgentSessionCmd::Log(args) => log(&args.id, args.limit, args.local, ctx, backend),
        AgentSessionCmd::Resume(args) => {
            resume_or_fork(&args.id, AgentSessionAction::Resume, ctx, backend)
        }
        AgentSessionCmd::Fork(args) => {
            resume_or_fork(&args.id, AgentSessionAction::Fork, ctx, backend)
        }
        AgentSessionCmd::Dismiss(args) => dismiss(&args.id, backend),
        AgentSessionCmd::Input(args) => input(args, backend),
        AgentSessionCmd::InputStatus(args) => input_status(args, backend),
    }
}

fn start(args: AgentSessionStartArgs, ctx: &Context, backend: &mut dyn Backend) -> Result<Outcome> {
    let parent = match resolve_parent(args.parent.as_deref(), args.session.as_deref(), ctx) {
        Ok(parent) => parent,
        Err(message) => return Ok(Outcome::Usage(message)),
    };
    ensure_agent_sessions_supported(backend)?;
    let machine = fetch_machine(backend)?;
    let placement = resolve_placement(
        &machine,
        parent.as_ref(),
        args.workspace.as_deref(),
        ctx.ws.as_deref(),
        args.cwd.as_deref(),
        args.project.as_deref(),
    )?;
    let identity = AgentSessionIdentity {
        parent,
        agent: normalize_agent_key(&args.agent),
        external_id: args.external_id,
        external_sub_id: args.external_sub_id,
        instance: args.instance,
    }
    .normalize()
    .map_err(|e| anyhow!("{e}"))?;
    let reported_by = args
        .reported_by
        .map(reported_by)
        .unwrap_or(ReportedBy::Explicit);
    let ack = send_report(
        backend,
        AgentSessionReport::Start {
            id: None,
            identity,
            title: args.name,
            cwd: args.cwd,
            project_root: placement.project_root,
            group: placement.group,
            workspace: Some(placement.workspace),
            resumable: args.resumable,
            capabilities: Default::default(),
            reported_by,
        },
    )?;
    report(ack.id.to_string(), serde_json::to_value(&ack)?)
}

fn event(args: AgentSessionEventArgs, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(&args.id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    let event = match build_event(&args) {
        Ok(event) => event,
        Err(message) => return Ok(Outcome::Usage(message)),
    };
    ensure_agent_sessions_supported(backend)?;
    let ack = send_report(
        backend,
        AgentSessionReport::Event {
            id,
            event,
            reported_by: Some(ReportedBy::Explicit),
        },
    )?;
    report("", serde_json::to_value(&ack)?)
}

fn build_event(args: &AgentSessionEventArgs) -> std::result::Result<AgentSessionEventKind, String> {
    match args.kind {
        AgentSessionEventArg::Start => Ok(AgentSessionEventKind::Start),
        AgentSessionEventArg::Prompt => Ok(AgentSessionEventKind::Prompt {
            text: args
                .text
                .clone()
                .ok_or_else(|| "`event ... prompt` requires --text".to_string())?,
        }),
        AgentSessionEventArg::Activity => {
            let phase = args
                .phase
                .ok_or_else(|| "`event ... activity` requires --phase start|end".to_string())?;
            Ok(AgentSessionEventKind::Activity {
                phase: activity_phase(phase),
                tool: args.tool.clone(),
                summary: args.summary.clone().unwrap_or_default(),
                call: None,
            })
        }
        AgentSessionEventArg::Waiting => {
            let kind = args.waiting_kind.ok_or_else(|| {
                "`event ... waiting` requires --waiting-kind permission|question|input|other"
                    .to_string()
            })?;
            Ok(AgentSessionEventKind::Waiting {
                kind: waiting_kind(kind),
                summary: args.summary.clone(),
                request_id: args.request_id.clone(),
            })
        }
        AgentSessionEventArg::Reply => Ok(AgentSessionEventKind::Reply {
            text: args
                .text
                .clone()
                .ok_or_else(|| "`event ... reply` requires --text".to_string())?,
        }),
        AgentSessionEventArg::TurnDone => Ok(AgentSessionEventKind::TurnDone),
        AgentSessionEventArg::Error => Ok(AgentSessionEventKind::Error {
            message: args
                .message
                .clone()
                .ok_or_else(|| "`event ... error` requires --message".to_string())?,
        }),
        AgentSessionEventArg::End => Ok(AgentSessionEventKind::End {
            outcome: args.outcome.map(outcome).unwrap_or(SessionOutcome::Unknown),
        }),
    }
}

fn end(args: AgentSessionEndArgs, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(&args.id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_sessions_supported(backend)?;
    let ack = send_report(
        backend,
        AgentSessionReport::End {
            id,
            outcome: args.outcome.map(outcome).unwrap_or(SessionOutcome::Unknown),
            message: args.message,
            reported_by: Some(ReportedBy::Explicit),
        },
    )?;
    report("", serde_json::to_value(&ack)?)
}

fn ls(args: crate::cli::AgentSessionLsArgs, backend: &mut dyn Backend) -> Result<Outcome> {
    ensure_agent_sessions_supported(backend)?;
    let machine = fetch_machine(backend)?;
    let mut sessions = sorted_agent_sessions(&machine);
    if let Some(raw) = args.workspace.as_deref() {
        let workspace = resolve::workspace(&machine, &address::parse_workspace(raw))?.id;
        sessions.retain(|summary| summary.workspace == workspace);
    }
    let human = if sessions.is_empty() {
        "no virtual agent sessions\n".to_string()
    } else {
        output::agent_sessions_table(&sessions)
    };
    report(human, json!({ "agent_sessions": sessions }))
}

fn show(raw_id: &str, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_sessions_supported(backend)?;
    let machine = fetch_machine(backend)?;
    let summary = machine
        .agent_session(id)
        .ok_or_else(|| anyhow!("no such agent session"))?;
    report(show_human(summary), json!({ "agent_session": summary }))
}

fn log(
    raw_id: &str,
    limit: Option<u32>,
    local: bool,
    ctx: &Context,
    backend: &mut dyn Backend,
) -> Result<Outcome> {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    if local {
        return log_local(id, limit, ctx);
    }
    ensure_agent_sessions_supported(backend)?;
    let reply = match backend.control(ControlRequest::AgentSessionLog { id, limit })? {
        ReplyOk::AgentSessionLog(reply) => reply,
        other => bail!("the server answered AgentSessionLog with {other:?}"),
    };
    report(log_human(&reply), serde_json::to_value(&reply)?)
}

fn history_settings() -> AgentSessionHistorySettings {
    let cfg = Config::load();
    AgentSessionHistorySettings::from_values(
        cfg.agent_session_history,
        cfg.agent_session_history_max_entries,
        cfg.agent_session_history_max_bytes,
        cfg.agent_session_history_max_total_bytes,
        cfg.agent_session_history_ttl_secs,
    )
}

fn log_local(id: AgentSessionId, limit: Option<u32>, ctx: &Context) -> Result<Outcome> {
    let dir = ctx
        .config_dir
        .as_deref()
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(config_dir_path)
        .ok_or_else(|| anyhow!("no config directory is available for local history"))?
        .join(HISTORY_DIR_NAME);
    if limit == Some(0) {
        bail!("limit must be at least 1 and at most 200");
    }
    let mut entries = read_local_history(&dir, id, history_settings())?;
    let had_older = entries.first().is_some_and(|entry| entry.seq > 1);
    let mut truncated = had_older;
    if let Some(limit) = limit {
        let limit =
            (limit as usize).min(tty7_core::core::agent_session::MAX_AGENT_SESSION_LOG_ENTRIES);
        if entries.len() > limit {
            truncated = true;
            let keep_from = entries.len() - limit;
            entries.drain(..keep_from);
        }
    }
    let reply = AgentSessionLogReply {
        task: None,
        operation: None,
        id,
        revision: 0,
        entries,
        truncated,
    };
    report(log_human(&reply), serde_json::to_value(&reply)?)
}

fn resume_or_fork(
    raw_id: &str,
    action: AgentSessionAction,
    ctx: &Context,
    backend: &mut dyn Backend,
) -> Result<Outcome> {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_sessions_supported(backend)?;
    let machine = fetch_machine(backend)?;
    let summary = machine
        .agent_session(id)
        .cloned()
        .ok_or_else(|| anyhow!("no such agent session"))?;
    let remote = backend.is_remote();
    let cfg = Config::load();
    let agent_key = normalize_agent_key(&summary.agent);
    let launch_argv = CLIAgent::from_slug(&agent_key)
        .map(|agent| command_argv(&agent.launch_command(&cfg.agent_launch)));
    let plan = plan_agent_session_action(&summary, action, remote, false, launch_argv.as_deref())
        .map_err(|blocker| {
        anyhow!("cannot {} agent session {id}: {blocker}", action.as_str())
    })?;
    // Never touch the old headless session or its row: opening a real pane is
    // a brand new process in the same workspace/cwd.
    let pane = backend.spawn_command(summary.workspace, plan.cwd.clone(), &plan.command)?;
    let filed = backend.control(ControlRequest::TabCreate {
        workspace: summary.workspace,
        at: None,
        pane: PaneSeed {
            pane,
            cwd: plan.cwd.clone(),
            ssh_spec: None,
            agent: None,
            shell: None,
        },
        tab: None,
    });
    let tab = match tab_made(filed) {
        Ok(tab) => tab,
        Err(error) => return not_filed(pane, summary.workspace, error, ctx, backend),
    };
    let fork = action == AgentSessionAction::Fork;
    report(
        format!("%{pane}"),
        json!({
            "action": action.as_str(),
            "agent_session": summary.id.to_string(),
            "agent": agent_key,
            "command": plan.command,
            "pane": pane,
            "tab": tab.id.to_string(),
            "workspace": summary.workspace.to_string(),
            "parent": summary.parent,
            "group": summary.group,
            "project_root": summary.project_root,
            "cwd": plan.cwd,
            "source_external_id": summary.external_id,
            "new_external_id": serde_json::Value::Null,
            "forked_session": fork,
            "headless_session_untouched": true,
        }),
    )
}

fn dismiss(raw_id: &str, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(raw_id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_sessions_supported(backend)?;
    match backend.control(ControlRequest::AgentSessionDismiss { id })? {
        ReplyOk::Unit => {}
        other => bail!("the server answered AgentSessionDismiss with {other:?}"),
    }
    report("", json!({ "id": id.to_string(), "dismissed": true }))
}

fn input(args: AgentSessionInputArgs, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(&args.id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_session_input_supported(backend)?;
    let text = match args.text {
        Some(text) => text,
        None => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            text
        }
    };
    let ack = match backend.control(ControlRequest::AgentSessionInput { id, text })? {
        ReplyOk::AgentSessionInput(ack) => ack,
        other => bail!("the server answered AgentSessionInput with {other:?}"),
    };
    let human = format!(
        "queued {} ({} message(s) queued, expires at {} ms)\n",
        ack.message_id, ack.queue_len, ack.expires_at_ms
    );
    report(human, serde_json::to_value(&ack)?)
}

fn input_status(args: AgentSessionInputStatusArgs, backend: &mut dyn Backend) -> Result<Outcome> {
    let id = match parse_id(&args.id) {
        Ok(id) => id,
        Err(outcome) => return Ok(outcome),
    };
    ensure_agent_session_input_supported(backend)?;
    let reply = match backend.control(ControlRequest::AgentSessionInputStatus {
        id,
        message_id: args.message_id,
    })? {
        ReplyOk::AgentSessionInputStatus(reply) => reply,
        other => bail!("the server answered AgentSessionInputStatus with {other:?}"),
    };
    let human = format!("{}\n", status_text(&reply));
    report(human, serde_json::to_value(&reply)?)
}

fn status_text(reply: &AgentSessionInputStatusReply) -> &'static str {
    match reply.state {
        AgentSessionInputState::Queued => "queued",
        AgentSessionInputState::Accepted => "accepted",
        AgentSessionInputState::Expired => "expired",
        AgentSessionInputState::Unknown => "unknown",
    }
}

fn parse_id(raw: &str) -> std::result::Result<AgentSessionId, Outcome> {
    raw.parse::<AgentSessionId>()
        .map_err(|_| Outcome::Usage(format!("'{raw}' is not an agent session id")))
}

fn send_report(
    backend: &mut dyn Backend,
    report: AgentSessionReport,
) -> Result<AgentSessionReportAck> {
    match backend.control(ControlRequest::AgentSessionReport { report })? {
        ReplyOk::AgentSessionReport(ack) => Ok(ack),
        other => bail!("the server answered AgentSessionReport with {other:?}"),
    }
}

fn reported_by(value: ReportedByArg) -> ReportedBy {
    match value {
        ReportedByArg::Trace => ReportedBy::Trace,
        ReportedByArg::Hook => ReportedBy::Hook,
        ReportedByArg::Explicit => ReportedBy::Explicit,
    }
}

fn activity_phase(value: ActivityPhaseArg) -> ActivityPhase {
    match value {
        ActivityPhaseArg::Start => ActivityPhase::Start,
        ActivityPhaseArg::End => ActivityPhase::End,
    }
}

fn waiting_kind(value: WaitingKindArg) -> WaitingKind {
    match value {
        WaitingKindArg::Permission => WaitingKind::Permission,
        WaitingKindArg::Question => WaitingKind::Question,
        WaitingKindArg::Input => WaitingKind::Input,
        WaitingKindArg::Other => WaitingKind::Other,
    }
}

fn outcome(value: OutcomeArg) -> SessionOutcome {
    match value {
        OutcomeArg::Succeeded => SessionOutcome::Succeeded,
        OutcomeArg::Failed => SessionOutcome::Failed,
        OutcomeArg::Cancelled => SessionOutcome::Cancelled,
        OutcomeArg::Unknown => SessionOutcome::Unknown,
    }
}

fn show_human(summary: &AgentSessionSummary) -> String {
    let workspace = summary.workspace.to_string();
    let parent = match &summary.parent {
        None => "-".to_string(),
        Some(ParentRef::Pane { pane }) => format!("%{pane}"),
        Some(ParentRef::Session { id }) => format!("session:{id}"),
    };
    let outcome = summary
        .outcome
        .map(|outcome| format!("{}", outcome_name(outcome)))
        .unwrap_or_else(|| "-".to_string());
    let mut out = String::new();
    out.push_str(&format!("id: {}\n", summary.id));
    out.push_str(&format!("agent: {}\n", summary.agent));
    out.push_str(&format!("title: {}\n", summary.title));
    out.push_str(&format!(
        "phase: {}\nstatus: {}\n",
        phase_name(summary.phase),
        summary.status_name()
    ));
    out.push_str(&format!("outcome: {outcome}\n"));
    out.push_str(&format!("parent: {parent}\n"));
    out.push_str(&format!("workspace: {workspace}\n"));
    if let Some(cwd) = &summary.cwd {
        out.push_str(&format!("cwd: {cwd}\n"));
    }
    if let Some(root) = &summary.project_root {
        out.push_str(&format!("project: {root}\n"));
    }
    if let Some(current) = &summary.current {
        out.push_str(&format!("current: {current}\n"));
    }
    if let Some(external_id) = &summary.external_id {
        out.push_str(&format!("external_id: {external_id}\n"));
    }
    if let Some(instance) = &summary.instance {
        out.push_str(&format!("instance: {instance}\n"));
    }
    out.push_str(&format!("revision: {}\n", summary.revision));
    out
}

fn log_human(reply: &AgentSessionLogReply) -> String {
    let mut out = String::new();
    if let Some(task) = &reply.task {
        out.push_str(&format!("task: {}\n", task.replace('\n', " ")));
    }
    if reply.entries.is_empty() {
        out.push_str("no log entries\n");
        return out;
    }
    for entry in &reply.entries {
        out.push_str(&format!(
            "#{} {} {}\n",
            entry.seq,
            entry.at_ms,
            event_text(&entry.event)
        ));
    }
    out
}

fn event_text(event: &AgentSessionEventKind) -> String {
    match event {
        AgentSessionEventKind::Start => "start".to_string(),
        AgentSessionEventKind::Prompt { text } => {
            format!("prompt: {}", text.replace('\n', " "))
        }
        AgentSessionEventKind::Activity {
            phase,
            tool,
            summary,
            call,
        } => {
            let failed = call.as_ref().and_then(|call| call.failed) == Some(true);
            let phase = match phase {
                ActivityPhase::Start => "start",
                ActivityPhase::End if failed => "failed",
                ActivityPhase::End => "end",
            };
            let text = match tool {
                Some(tool) if !summary.is_empty() => {
                    format!("activity {phase} {tool}: {summary}")
                }
                Some(tool) => format!("activity {phase} {tool}"),
                None if !summary.is_empty() => format!("activity {phase}: {summary}"),
                None => format!("activity {phase}"),
            };
            match call.as_ref().and_then(|call| call.error.as_deref()) {
                Some(error) => format!("{text} ({})", error.replace('\n', " ")),
                None => text,
            }
        }
        AgentSessionEventKind::Waiting {
            kind,
            summary,
            request_id,
        } => {
            let kind = match kind {
                WaitingKind::Permission => "permission",
                WaitingKind::Question => "question",
                WaitingKind::Input => "input",
                WaitingKind::Other => "other",
            };
            let mut text = format!("waiting {kind}");
            if let Some(summary) = summary {
                text.push_str(&format!(": {summary}"));
            }
            if let Some(request_id) = request_id {
                text.push_str(&format!(" ({request_id})"));
            }
            text
        }
        AgentSessionEventKind::Reply { text } => {
            format!("reply: {}", text.replace('\n', " "))
        }
        AgentSessionEventKind::TurnDone => "turn-done".to_string(),
        AgentSessionEventKind::Error { message } => format!("error: {message}"),
        AgentSessionEventKind::End { outcome } => {
            format!("end: {}", outcome_name(*outcome))
        }
    }
}

pub(crate) fn phase_name(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Starting => "starting",
        SessionPhase::Running => "running",
        SessionPhase::Ended => "ended",
        SessionPhase::Lost => "lost",
    }
}

pub(crate) fn outcome_name(outcome: SessionOutcome) -> &'static str {
    match outcome {
        SessionOutcome::Succeeded => "succeeded",
        SessionOutcome::Failed => "failed",
        SessionOutcome::Cancelled => "cancelled",
        SessionOutcome::Unknown => "unknown",
    }
}

trait SummaryStatusName {
    fn status_name(&self) -> String;
}

impl SummaryStatusName for AgentSessionSummary {
    fn status_name(&self) -> String {
        match self.status {
            tty7_core::core::cli_agent::AgentStatus::Idle => "idle",
            tty7_core::core::cli_agent::AgentStatus::Working => "working",
            tty7_core::core::cli_agent::AgentStatus::Waiting => "waiting",
            tty7_core::core::cli_agent::AgentStatus::Done => "done",
        }
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use serde_json::{Value, json};
    use tty7_core::core::agent_session::{
        AgentSessionLogEntry, AgentSessionSummary, SessionCapabilities, SessionOutcome,
        SessionPhase, WaitingKind,
    };
    use tty7_core::core::cli_agent::AgentStatus;
    use tty7_core::core::group_key::PinnedGroup;
    use tty7_core::daemon::control::{
        AgentSessionLogReply, AgentSessionReport as ReportMsg, AgentSessionReportAck, ReplyOk,
        feature,
    };

    use crate::backend::mock::MockBackend;
    use crate::cli::Cli;
    use crate::commands::execute;
    use crate::testbed::two_workspace_machine;

    fn run(args: &[&str], ctx: &Context, backend: &mut MockBackend) -> anyhow::Result<Outcome> {
        execute(Cli::try_parse_from(args).expect("parse"), ctx, backend)
    }

    fn summary(
        id: AgentSessionId,
        workspace: WorkspaceId,
        agent: &str,
        title: &str,
        created_at: u64,
    ) -> AgentSessionSummary {
        AgentSessionSummary {
            id,
            workspace,
            parent: None,
            agent: agent.into(),
            title: title.into(),
            cwd: None,
            project_root: None,
            group: None,
            phase: SessionPhase::Starting,
            status: AgentStatus::Idle,
            outcome: None,
            current: None,
            waiting: None,
            created_at,
            started_at: None,
            last_activity_at: created_at,
            ended_at: None,
            lost_at: None,
            external_id: None,
            external_sub_id: None,
            instance: None,
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
            revision: 1,
        }
    }

    fn ack(id: AgentSessionId, revision: u64, created: bool, applied: bool) -> ReplyOk {
        ReplyOk::AgentSessionReport(AgentSessionReportAck {
            id,
            revision,
            created,
            applied,
        })
    }

    #[test]
    fn parent_resolution_prefers_explicit_then_env_then_root() {
        let ctx = Context {
            pane: Some("%42".into()),
            ..Context::default()
        };
        assert_eq!(
            resolve_parent(None, None, &ctx).unwrap(),
            Some(ParentRef::Pane { pane: 42 })
        );
        let bad_env = Context {
            pane: Some("not-a-pane".into()),
            ..Context::default()
        };
        assert_eq!(resolve_parent(None, None, &bad_env).unwrap(), None);
        assert_eq!(
            resolve_parent(Some("7"), None, &ctx).unwrap(),
            Some(ParentRef::Pane { pane: 7 })
        );

        let id = AgentSessionId::new();
        let uuid = id.to_string();
        assert_eq!(
            resolve_parent(Some(&uuid), None, &ctx).unwrap(),
            Some(ParentRef::Session { id })
        );
        assert_eq!(
            resolve_parent(None, Some(&uuid), &ctx).unwrap(),
            Some(ParentRef::Session { id })
        );
        assert_eq!(
            resolve_parent(Some(&uuid), Some(&uuid), &ctx).unwrap(),
            Some(ParentRef::Session { id })
        );
        assert!(
            resolve_parent(Some("%7"), Some(&uuid), &ctx)
                .unwrap_err()
                .contains("different parents")
        );
        assert!(resolve_parent(Some("nope"), None, &ctx).is_err());
        assert!(resolve_parent(None, Some("nope"), &ctx).is_err());
    }

    #[test]
    fn start_sends_normalized_identity_and_cli_placement() {
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let api = backend.machine.workspaces[0].id;
        let project_dir = tempfile::tempdir().unwrap();
        let pinned = PinnedGroup::folder(project_dir.path());
        let pinned_id = pinned.id;
        backend.machine.workspaces[0].groups.pinned.push(pinned);
        let canonical_project = std::fs::canonicalize(project_dir.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let id = AgentSessionId::new();
        backend.replies.push_back(ack(id, 1, true, true));

        let ctx = Context {
            pane: Some("3".into()),
            ..Context::default()
        };
        let api_arg = api.to_string();
        let project_arg = project_dir.path().to_str().unwrap();
        let out = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "start",
                "--agent",
                "Claude-Code",
                "--title",
                "fix parser",
                "--ws",
                &api_arg,
                "--project",
                project_arg,
                "--cwd",
                project_arg,
                "--external-id",
                "  ext-1  ",
                "--external-sub-id",
                "sub-1",
                "--instance",
                " inst-1 ",
                "--resumable",
                "--reported-by",
                "trace",
            ],
            &ctx,
            &mut backend,
        )
        .unwrap();
        let Outcome::Report(report) = out else {
            panic!("start should report");
        };
        assert_eq!(
            report.json,
            json!({"id": id.to_string(), "revision": 1, "created": true, "applied": true})
        );

        let request = backend
            .control_calls
            .iter()
            .find_map(|req| match req {
                ControlRequest::AgentSessionReport {
                    report:
                        ReportMsg::Start {
                            identity,
                            title,
                            cwd,
                            project_root,
                            group,
                            workspace,
                            resumable,
                            reported_by,
                            ..
                        },
                } => Some((
                    identity.clone(),
                    title.clone(),
                    cwd.clone(),
                    project_root.clone(),
                    group.clone(),
                    *workspace,
                    *resumable,
                    *reported_by,
                )),
                _ => None,
            })
            .expect("a Start report was sent");
        let (identity, title, cwd, project_root, group, workspace, resumable, reported_by) =
            request;
        assert_eq!(identity.agent, "claude");
        assert_eq!(identity.parent, Some(ParentRef::Pane { pane: 3 }));
        assert_eq!(identity.external_id.as_deref(), Some("ext-1"));
        assert_eq!(identity.external_sub_id.as_deref(), Some("sub-1"));
        assert_eq!(identity.instance.as_deref(), Some("inst-1"));
        assert_eq!(title.as_deref(), Some("fix parser"));
        assert_eq!(cwd.as_deref(), Some(project_arg));
        assert_eq!(project_root.as_deref(), Some(canonical_project.as_str()));
        assert_eq!(group, Some(SessionGroup::Pinned { id: pinned_id }));
        assert_eq!(workspace, Some(api));
        assert!(resumable);
        assert_eq!(reported_by, ReportedBy::Trace);

        // The human form prints the session id.
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let ws = backend.machine.workspaces[0].id;
        let id = AgentSessionId::new();
        backend.replies.push_back(ack(id, 1, true, true));
        let ws_arg = ws.to_string();
        let Outcome::Report(report) = run(
            &[
                "tty7",
                "agent-session",
                "start",
                "--agent",
                "pi",
                "--workspace",
                &ws_arg,
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("start should report");
        };
        assert_eq!(report.human, id.to_string());
    }

    #[test]
    fn unsupported_daemon_fails_clearly_without_sending_new_requests() {
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        backend
            .features
            .retain(|feature| feature != feature::AGENT_SESSIONS);
        let ws = backend.machine.workspaces[0].id.to_string();
        let id = AgentSessionId::new();
        for args in [
            vec![
                "tty7",
                "agent-session",
                "start",
                "--agent",
                "pi",
                "--workspace",
                &ws,
            ],
            vec!["tty7", "agent-session", "ls"],
            vec!["tty7", "agent-session", "show", &id.to_string()],
            vec!["tty7", "agent-session", "log", &id.to_string()],
            vec!["tty7", "agent-session", "resume", &id.to_string()],
            vec!["tty7", "agent-session", "fork", &id.to_string()],
            vec!["tty7", "agent-session", "dismiss", &id.to_string()],
        ] {
            backend.control_calls.clear();
            let err = run(&args, &Context::default(), &mut backend)
                .expect_err("unsupported daemon must fail");
            assert!(
                err.to_string()
                    .contains("server does not support virtual agent sessions"),
                "{err:#}"
            );
            assert!(
                backend.control_calls.is_empty(),
                "no request may be sent to an unsupported daemon: {:?}",
                backend.control_calls
            );
        }

        let err = run(
            &[
                "tty7",
                "agent-session",
                "event",
                &id.to_string(),
                "turn-done",
            ],
            &Context::default(),
            &mut backend,
        )
        .expect_err("unsupported daemon must fail");
        assert!(
            err.to_string()
                .contains("server does not support virtual agent sessions")
        );
        assert!(backend.control_calls.is_empty());
    }

    #[test]
    fn event_and_end_build_the_frozen_event_vocabulary() {
        let id = AgentSessionId::new();
        let id_arg = id.to_string();
        let cases: Vec<(Vec<&str>, AgentSessionEventKind)> = vec![
            (
                vec!["event", &id_arg, "start"],
                AgentSessionEventKind::Start,
            ),
            (
                vec!["event", &id_arg, "prompt", "--text", "add tests"],
                AgentSessionEventKind::Prompt {
                    text: "add tests".into(),
                },
            ),
            (
                vec![
                    "event",
                    &id_arg,
                    "activity",
                    "--phase",
                    "start",
                    "--tool",
                    "Bash",
                    "--summary",
                    "cargo test",
                ],
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".into()),
                    summary: "cargo test".into(),
                    call: None,
                },
            ),
            (
                vec![
                    "event",
                    &id_arg,
                    "waiting",
                    "--waiting-kind",
                    "permission",
                    "--summary",
                    "allow?",
                    "--request-id",
                    "r1",
                ],
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("allow?".into()),
                    request_id: Some("r1".into()),
                },
            ),
            (
                vec!["event", &id_arg, "reply", "--text", "done"],
                AgentSessionEventKind::Reply {
                    text: "done".into(),
                },
            ),
            (
                vec!["event", &id_arg, "turn-done"],
                AgentSessionEventKind::TurnDone,
            ),
            (
                vec!["event", &id_arg, "error", "--message", "boom"],
                AgentSessionEventKind::Error {
                    message: "boom".into(),
                },
            ),
            (
                vec!["event", &id_arg, "end", "--outcome", "failed"],
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed,
                },
            ),
        ];
        for (mut args, expected) in cases {
            let mut backend = MockBackend::default();
            backend.replies.push_back(ack(id, 7, false, true));
            let mut full = vec!["tty7", "--json", "agent-session"];
            full.append(&mut args);
            let Outcome::Report(report) = run(&full, &Context::default(), &mut backend).unwrap()
            else {
                panic!("event should report");
            };
            assert_eq!(
                report.json,
                json!({"id": id.to_string(), "revision": 7, "created": false, "applied": true})
            );
            let Some(ControlRequest::AgentSessionReport {
                report:
                    ReportMsg::Event {
                        id: seen,
                        event,
                        reported_by,
                    },
            }) = backend.control_calls.last()
            else {
                panic!("no Event report sent: {:?}", backend.control_calls);
            };
            assert_eq!(*seen, id);
            assert_eq!(*event, expected);
            assert_eq!(*reported_by, Some(ReportedBy::Explicit));
        }

        // The dedicated end command sends report End, with message and outcome.
        let mut backend = MockBackend::default();
        backend.replies.push_back(ack(id, 8, false, true));
        let out = run(
            &[
                "tty7",
                "agent-session",
                "end",
                &id_arg,
                "--outcome",
                "cancelled",
                "--message",
                "stopped",
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        let Outcome::Report(report) = out else {
            panic!("end should report");
        };
        assert_eq!(report.human, "");
        let Some(ControlRequest::AgentSessionReport {
            report:
                ReportMsg::End {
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
        assert_eq!(message.as_deref(), Some("stopped"));
        assert_eq!(*reported_by, Some(ReportedBy::Explicit));
    }

    #[test]
    fn event_usage_errors_exit_as_usage_before_any_request() {
        let id = AgentSessionId::new().to_string();
        let cases = vec![
            vec!["event", &id, "prompt"],
            vec!["event", &id, "reply"],
            vec!["event", &id, "activity"],
            vec!["event", &id, "waiting"],
            vec!["event", &id, "error"],
            vec!["event", "not-a-uuid", "turn-done"],
            vec!["show", "not-a-uuid"],
            vec!["log", "not-a-uuid"],
            vec!["dismiss", "not-a-uuid"],
        ];
        for args in cases {
            let mut backend = MockBackend::default();
            let mut full = vec!["tty7", "agent-session"];
            full.extend(args.iter().copied());
            let out = run(&full, &Context::default(), &mut backend).unwrap();
            assert!(
                matches!(out, Outcome::Usage(_)),
                "{args:?} should be a usage error, got {out:?}"
            );
            assert!(backend.control_calls.is_empty(), "{args:?}");
        }
    }

    #[test]
    fn ls_show_log_and_dismiss_shape_and_requests() {
        let mut machine = two_workspace_machine();
        let ws_a = machine.workspaces[0].id;
        let ws_b = machine.workspaces[1].id;
        let early: AgentSessionId = "00000000-0000-4000-8000-000000000001".parse().unwrap();
        let late: AgentSessionId = "00000000-0000-4000-8000-000000000002".parse().unwrap();
        let other: AgentSessionId = "00000000-0000-4000-8000-000000000003".parse().unwrap();
        let mut a_late = summary(late, ws_a, "pi", "late", 20);
        a_late.parent = Some(ParentRef::Session { id: early });
        a_late.current = Some("cargo test".into());
        let mut b_early = summary(other, ws_b, "claude", "other", 1);
        b_early.phase = SessionPhase::Ended;
        b_early.status = AgentStatus::Done;
        b_early.outcome = Some(SessionOutcome::Succeeded);
        machine.workspaces[0].agent_sessions =
            vec![summary(early, ws_a, "pi", "early", 10), a_late.clone()];
        machine.workspaces[1].agent_sessions = vec![b_early.clone()];

        let mut backend = MockBackend::with_machine(machine.clone());
        let Outcome::Report(ls) = run(
            &["tty7", "--json", "agent-session", "ls"],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("ls should report");
        };
        assert_eq!(
            backend.control_calls,
            vec![ControlRequest::MachineGet],
            "ls reads the machine tree, never a list request"
        );
        let listed = ls.json["agent_sessions"].as_array().unwrap();
        assert_eq!(listed.len(), 3);
        let keys: Vec<(String, u64)> = listed
            .iter()
            .map(|s| {
                (
                    s["workspace"].as_str().unwrap().to_string(),
                    s["created_at"].as_u64().unwrap(),
                )
            })
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "sorted by (workspace, created_at, id)");
        let early_row = listed
            .iter()
            .find(|s| s["title"] == "early")
            .expect("early row listed");
        assert_eq!(early_row["workspace"], ws_a.to_string());
        let late_row = listed
            .iter()
            .find(|s| s["title"] == "late")
            .expect("late row listed");
        assert_eq!(
            a_late_json(late_row),
            json!({"kind": "session", "id": early.to_string()}),
            "the summary carries parent/current and the rest of the frozen shape"
        );

        let mut backend = MockBackend::with_machine(machine.clone());
        let ws_b_arg = ws_b.to_string();
        let Outcome::Report(filtered) = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "ls",
                "--workspace",
                &ws_b_arg,
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("ls should report");
        };
        let listed = filtered.json["agent_sessions"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], other.to_string());
        assert_eq!(listed[0]["outcome"], "succeeded");

        let mut backend = MockBackend::with_machine(machine.clone());
        let late_arg = late.to_string();
        let Outcome::Report(show) = run(
            &["tty7", "--json", "agent-session", "show", &late_arg],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("show should report");
        };
        assert_eq!(backend.control_calls, vec![ControlRequest::MachineGet]);
        assert_eq!(show.json["agent_session"]["id"], late_arg);
        assert_eq!(show.json["agent_session"]["current"], "cargo test");
        assert_eq!(show.json["agent_session"]["parent"]["kind"], "session");

        let mut backend = MockBackend::with_machine(machine.clone());
        let missing = AgentSessionId::new().to_string();
        let err = run(
            &["tty7", "agent-session", "show", &missing],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no such agent session"));

        let log_reply = AgentSessionLogReply {
            task: None,
            operation: None,
            id: late,
            revision: 3,
            entries: vec![AgentSessionLogEntry {
                seq: 1,
                at_ms: 42,
                event: AgentSessionEventKind::Prompt {
                    text: "hello".into(),
                },
            }],
            truncated: true,
        };
        let mut backend = MockBackend::default();
        backend
            .replies
            .push_back(ReplyOk::AgentSessionLog(log_reply.clone()));
        let Outcome::Report(log) = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "log",
                &late_arg,
                "--limit",
                "5",
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("log should report");
        };
        assert_eq!(log.json, serde_json::to_value(&log_reply).unwrap());
        assert_eq!(
            backend.control_calls,
            vec![ControlRequest::AgentSessionLog {
                id: late,
                limit: Some(5),
            }]
        );

        let mut backend = MockBackend::default();
        let Outcome::Report(dismissed) = run(
            &["tty7", "--json", "agent-session", "dismiss", &late_arg],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("dismiss should report");
        };
        assert_eq!(
            dismissed.json,
            json!({"id": late.to_string(), "dismissed": true})
        );
        assert_eq!(
            backend.control_calls,
            vec![ControlRequest::AgentSessionDismiss { id: late }]
        );
    }

    fn a_late_json(summary: &Value) -> Value {
        summary["parent"].clone()
    }

    #[test]
    fn start_uses_explicit_cwd_for_repo_ownership_and_sends_it_unmodified() {
        let repo_dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(repo_dir.path())
            .output()
            .expect("run git init");
        assert!(init.status.success(), "{init:?}");
        let commit = std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init",
            ])
            .current_dir(repo_dir.path())
            .output()
            .expect("run git commit");
        assert!(commit.status.success(), "{commit:?}");
        let repo = std::fs::canonicalize(repo_dir.path()).unwrap();
        let repo_arg = repo.to_string_lossy().into_owned();

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let ws = backend.machine.workspaces[0].id;
        let ws_arg = ws.to_string();
        let id = AgentSessionId::new();
        backend.replies.push_back(ack(id, 1, true, true));
        let Outcome::Report(_) = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "start",
                "--agent",
                "pi",
                "--workspace",
                &ws_arg,
                "--cwd",
                &repo_arg,
                "--title",
                "repo start",
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap() else {
            panic!("start should report");
        };
        let Some(ControlRequest::AgentSessionReport {
            report:
                ReportMsg::Start {
                    cwd,
                    project_root,
                    group,
                    ..
                },
        }) = backend.control_calls.last()
        else {
            panic!("no Start report sent: {:?}", backend.control_calls);
        };
        assert_eq!(cwd.as_deref(), Some(repo_arg.as_str()));
        assert_eq!(project_root.as_deref(), Some(repo_arg.as_str()));
        assert_eq!(
            group,
            &Some(SessionGroup::Repo {
                root: repo_arg.clone()
            })
        );
    }

    #[test]
    fn placement_prefers_explicit_project_and_pinned_folder() {
        let mut machine = two_workspace_machine();
        let ws = machine.workspaces[0].id;
        let project_dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(project_dir.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let pinned = PinnedGroup::folder(project_dir.path());
        let pinned_id = pinned.id;
        machine.workspaces[0].groups.pinned.push(pinned);
        let neutral = tempfile::tempdir().unwrap();
        let neutral_arg = neutral.path().to_str().unwrap();
        let placement = resolve_placement(
            &machine,
            Some(&ParentRef::Pane { pane: 1 }),
            None,
            None,
            Some(neutral_arg),
            Some(project_dir.path().to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(placement.workspace, ws);
        assert_eq!(placement.project_root.as_deref(), Some(canonical.as_str()));
        assert_eq!(
            placement.group,
            Some(SessionGroup::Pinned { id: pinned_id })
        );

        // An explicit project with no pinned folder lands in a Repo group.
        let machine = two_workspace_machine();
        let placement = resolve_placement(
            &machine,
            Some(&ParentRef::Pane { pane: 1 }),
            None,
            None,
            Some(neutral_arg),
            Some(project_dir.path().to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(
            placement.group,
            Some(SessionGroup::Repo {
                root: canonical.clone()
            })
        );

        // Explicit workspace wins over env/parent workspace.
        let other = machine.workspaces[1].id;
        let other_arg = other.to_string();
        let placement = resolve_placement(
            &machine,
            Some(&ParentRef::Pane { pane: 1 }),
            Some(&other_arg),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(placement.workspace, other);
    }

    #[test]
    fn placement_inherits_parent_group_only_without_project_or_repo_cwd() {
        let mut machine = two_workspace_machine();
        let ws = machine.workspaces[0].id;
        let auto_root = "/w/auto-repo".to_string();
        machine.workspaces[0].tabs[0].last_auto =
            Some(AutoKey::Repo(std::path::PathBuf::from(&auto_root)));
        let neutral = tempfile::tempdir().unwrap();
        let placement = resolve_placement(
            &machine,
            Some(&ParentRef::Pane { pane: 1 }),
            None,
            None,
            Some(neutral.path().to_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(placement.workspace, ws);
        assert_eq!(placement.project_root.as_deref(), Some(auto_root.as_str()));
        assert_eq!(
            placement.group,
            Some(SessionGroup::Repo { root: auto_root })
        );

        // A session parent inherits its parent's project/group/workspace.
        let parent_id = AgentSessionId::new();
        let mut parent = summary(parent_id, ws, "pi", "parent", 1);
        parent.project_root = Some("/w/parent".into());
        parent.group = Some(SessionGroup::Repo {
            root: "/w/parent".into(),
        });
        machine.workspaces[0].agent_sessions.push(parent);
        let placement = resolve_placement(
            &machine,
            Some(&ParentRef::Session { id: parent_id }),
            None,
            None,
            Some(neutral.path().to_str().unwrap()),
            None,
        )
        .unwrap();
        assert_eq!(placement.workspace, ws);
        assert_eq!(placement.project_root.as_deref(), Some("/w/parent"));
        assert_eq!(
            placement.group,
            Some(SessionGroup::Repo {
                root: "/w/parent".into()
            })
        );

        // A root session without any workspace source is invalid.
        let err = resolve_placement(&machine, None, None, None, None, None).unwrap_err();
        assert_eq!(err.to_string(), "workspace required");
        let missing = AgentSessionId::new();
        let err = resolve_placement(
            &machine,
            Some(&ParentRef::Session { id: missing }),
            None,
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no such agent session"));
    }

    fn resumable_summary(
        machine: &mut tty7_core::core::machine::Machine,
        agent: &str,
        external: &str,
    ) -> AgentSessionId {
        let ws = machine.workspaces[0].id;
        let id = AgentSessionId::new();
        let mut row = summary(id, ws, agent, "resume me", 10);
        row.phase = SessionPhase::Ended;
        row.status = AgentStatus::Done;
        row.outcome = Some(SessionOutcome::Succeeded);
        row.ended_at = Some(20);
        row.resumable = true;
        row.external_id = Some(external.into());
        row.cwd = Some("/workspace/project".into());
        row.project_root = Some("/workspace/project".into());
        row.group = Some(SessionGroup::Repo {
            root: "/workspace/project".into(),
        });
        row.parent = Some(ParentRef::Pane { pane: 1 });
        machine.workspaces[0].agent_sessions.push(row);
        id
    }

    #[test]
    fn resume_and_fork_open_new_tabs_in_the_same_workspace_without_touching_the_headless_row() {
        for (subcommand, expected, forked) in [
            ("resume", vec!["--resume", "abc-123"], false),
            ("fork", vec!["--resume", "abc-123", "--fork-session"], true),
        ] {
            let mut machine = two_workspace_machine();
            let ws = machine.workspaces[0].id;
            let id = resumable_summary(&mut machine, "claude", "abc-123");
            let before = machine.agent_session(id).cloned().unwrap();
            let mut backend = MockBackend::with_machine(machine);
            backend.replies.push_back(ReplyOk::TabTree(Box::new(
                tty7_core::core::machine::Tab::leaf(6),
            )));
            let id_arg = id.to_string();
            let Outcome::Report(report) = run(
                &["tty7", "--json", "agent-session", subcommand, &id_arg],
                &Context::default(),
                &mut backend,
            )
            .unwrap() else {
                panic!("resume/fork should report");
            };
            assert_eq!(
                backend.spawned_commands,
                vec![(
                    ws,
                    Some("/workspace/project".into()),
                    "claude".into(),
                    expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()
                )],
                "{subcommand}"
            );
            assert!(backend.spawned.is_empty(), "no shell was spawned");
            assert!(backend.sent.is_empty(), "no keystrokes were injected");
            let Some(ControlRequest::TabCreate {
                workspace, pane, ..
            }) = backend
                .control_calls
                .iter()
                .find(|req| matches!(req, ControlRequest::TabCreate { .. }))
            else {
                panic!("TabCreate was not sent: {:?}", backend.control_calls);
            };
            assert_eq!(*workspace, ws);
            assert_eq!(pane.pane, 6);
            assert_eq!(pane.cwd.as_deref(), Some("/workspace/project"));
            assert!(pane.agent.is_none(), "old headless state is not seeded");
            assert!(pane.ssh_spec.is_none());
            assert!(pane.shell.is_none());
            assert!(
                !backend.control_calls.iter().any(|req| matches!(
                    req,
                    ControlRequest::AgentSessionReport { .. }
                        | ControlRequest::AgentSessionLog { .. }
                        | ControlRequest::AgentSessionDismiss { .. }
                )),
                "resume/fork must not mutate or dismiss the old headless session"
            );
            assert_eq!(report.json["action"], subcommand);
            assert_eq!(report.json["agent_session"], id.to_string());
            assert_eq!(report.json["pane"], 6);
            assert_eq!(report.json["workspace"], ws.to_string());
            assert_eq!(report.json["parent"], json!({"kind": "pane", "pane": 1}));
            assert_eq!(report.json["project_root"], "/workspace/project");
            assert_eq!(report.json["forked_session"], forked);
            assert_eq!(report.json["source_external_id"], "abc-123");
            assert_eq!(report.json["new_external_id"], Value::Null);
            assert_eq!(report.json["headless_session_untouched"], true);
            assert_eq!(report.human, "%6");
            // The existing summary remains exactly as it was.
            let after = backend.machine.agent_session(id).cloned().unwrap();
            assert_eq!(after, before);
        }
    }

    #[test]
    fn a_resumed_agent_whose_tab_is_refused_is_ended() {
        use tty7_core::daemon::control::{WireError, WireErrorKind};
        for subcommand in ["resume", "fork"] {
            let mut machine = two_workspace_machine();
            let id = resumable_summary(&mut machine, "claude", "abc-123").to_string();
            let mut backend = MockBackend::with_machine(machine);
            let gone = WireError::new(WireErrorKind::NotFound, "no such workspace");
            backend.control_errors.push_back(gone.into_io().into());
            let args = ["tty7", "agent-session", subcommand, &id];
            let err = run(&args, &Context::default(), &mut backend).expect_err(subcommand);
            assert_eq!(backend.spawned_commands.len(), 1);
            assert_eq!(backend.killed, [6], "{subcommand}: {err:#}");
        }
    }

    #[test]
    fn resume_and_fork_gate_rejections_clear_and_never_spawn() {
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let id = resumable_summary(&mut backend.machine, "claude", "abc-123");
        let row = backend.machine.workspaces[0]
            .agent_sessions
            .iter_mut()
            .find(|s| s.id == id)
            .unwrap();
        row.phase = SessionPhase::Running;
        let id_arg = id.to_string();
        for subcommand in ["resume", "fork"] {
            let err = run(
                &["tty7", "agent-session", subcommand, &id_arg],
                &Context::default(),
                &mut backend,
            )
            .unwrap_err();
            let message = err.to_string();
            assert!(message.contains("still running"), "{message}");
            assert!(message.contains(subcommand), "{message}");
        }
        assert!(backend.spawned_commands.is_empty());
        assert!(backend.spawned.is_empty());

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let id = resumable_summary(&mut backend.machine, "claude", "abc-123");
        backend.remote = true;
        let err = run(
            &["tty7", "agent-session", "resume", &id.to_string()],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(err.to_string().contains("remote workspace"), "{err:#}");
        assert!(backend.spawned_commands.is_empty());

        backend.remote = false;
        backend.machine.workspaces[0]
            .agent_sessions
            .iter_mut()
            .find(|s| s.id == id)
            .unwrap()
            .resumable = false;
        let err = run(
            &["tty7", "agent-session", "resume", &id.to_string()],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(err.to_string().contains("--no-session"), "{err:#}");
        assert!(backend.spawned_commands.is_empty());
    }

    #[test]
    fn input_and_status_send_raw_text_and_report_acceptance_without_completion() {
        use tty7_core::core::agent_input::{
            AGENT_SESSION_INPUT_PROTOCOL_VERSION, AgentSessionInputAck,
            AgentSessionInputCapabilityAck, AgentSessionInputLimits, AgentSessionInputState,
            AgentSessionInputStatusReply,
        };
        let mut backend = MockBackend::default();
        let id = AgentSessionId::new();
        let id_arg = id.to_string();
        let message_id = "11111111-1111-4111-8111-111111111111";
        let raw = "/model raw é\n trailing  ";
        backend
            .replies
            .push_back(ReplyOk::AgentSessionInput(AgentSessionInputAck {
                id,
                message_id: message_id.into(),
                created_at_ms: 100,
                expires_at_ms: 300_100,
                queue_len: 1,
            }));
        let out = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "input",
                &id_arg,
                "--text",
                raw,
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        let Outcome::Report(report) = out else {
            panic!("input should report");
        };
        assert_eq!(report.json["message_id"], message_id);
        assert_eq!(report.json["queue_len"], 1);
        assert!(report.human.contains("queued"), "{}", report.human);
        assert!(!report.human.contains("/model"), "raw text not echoed");
        let sent = backend.control_calls.last().expect("request sent");
        assert_eq!(
            sent,
            &ControlRequest::AgentSessionInput {
                id,
                text: raw.into(),
            }
        );

        backend.replies.push_back(ReplyOk::AgentSessionInputStatus(
            AgentSessionInputStatusReply {
                id,
                message_id: message_id.into(),
                state: AgentSessionInputState::Accepted,
                acked_at_ms: Some(200),
                expires_at_ms: Some(300_100),
            },
        ));
        let out = run(
            &[
                "tty7",
                "--json",
                "agent-session",
                "input-status",
                &id_arg,
                message_id,
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        let Outcome::Report(report) = out else {
            panic!("input-status should report");
        };
        assert_eq!(report.human.trim(), "accepted");
        assert_eq!(report.json["state"], "accepted");
        assert_eq!(report.json["acked_at_ms"], 200);
        assert!(!report.human.to_lowercase().contains("complete"));

        // Capability parsing also works (protocol version carried explicitly).
        let cap = AgentSessionInputCapabilityAck {
            id,
            revision: 1,
            enabled: true,
            protocol_version: AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            queue_dir: "/q".into(),
            limits: AgentSessionInputLimits::default(),
        };
        assert_eq!(cap.protocol_version, 1);
        assert_eq!(cap.limits, AgentSessionInputLimits::default());

        // A server without the feature is refused before sending any new
        // request variant.
        backend
            .features
            .retain(|f| f != feature::AGENT_SESSION_INPUT);
        backend.control_calls.clear();
        let err = run(
            &["tty7", "agent-session", "input", &id_arg, "--text", "x"],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not support virtual agent session input"),
            "{err}"
        );
        assert!(backend.control_calls.is_empty());
        let err = run(
            &["tty7", "agent-session", "input-status", &id_arg, message_id],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not support virtual agent session input"),
            "{err}"
        );
        assert!(backend.control_calls.is_empty());

        // Explicitly routing input to another machine is refused before any
        // request: sensitive text and queues stay local to one daemon.
        backend.features.push(feature::AGENT_SESSION_INPUT.into());
        backend.control_calls.clear();
        let err = run(
            &[
                "tty7",
                "-m",
                "remote-box",
                "agent-session",
                "input",
                &id_arg,
                "--text",
                "x",
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap_err();
        assert!(err.to_string().contains("local-only"), "{err}");
        assert!(backend.control_calls.is_empty());

        // Parsing accepts a leading hyphen in --text but still validates ID.
        let args = Cli::try_parse_from([
            "tty7",
            "agent-session",
            "input",
            &id_arg,
            "--text",
            "-starts-with-dash",
        ])
        .expect("hyphen text parses");
        match args.command {
            Some(crate::cli::Command::AgentSession(crate::cli::AgentSessionCmd::Input(a))) => {
                assert_eq!(a.text.as_deref(), Some("-starts-with-dash"));
            }
            other => panic!("unexpected parse: {other:?}"),
        }
        let bad = run(
            &[
                "tty7",
                "agent-session",
                "input",
                "not-a-uuid",
                "--text",
                "x",
            ],
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(bad, Outcome::Usage(_)), "{bad:?}");
    }
}
