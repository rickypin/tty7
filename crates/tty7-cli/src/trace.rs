//! `tty7 trace`: a transparent wrapper that reports a virtual session's
//! lifecycle. For Pi/Claude/Codex/Gemini/Qwen/OpenCode it tees stdout through
//! a stream adapter: the child's bytes are forwarded immediately and unchanged
//! while a copy is parsed into normalized events. The generic adapter parses
//! no stdout.
//! Daemon unreachable, an old daemon, or report errors are fail-open.

use std::collections::HashMap;
use std::io::Read as _;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tty7_core::core::agent_input::{
    AGENT_SESSION_ID_ENV, AGENT_SESSION_INPUT_ENV, AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
    input_queue_dir,
};
use tty7_core::core::agent_session::{
    AgentSessionEventKind, AgentSessionId, AgentSessionIdentity, ParentRef, ReportedBy,
    SessionOutcome, may_read_session_input, normalize_agent_key, outcome_from_exit_status,
};
use tty7_core::core::agent_stream::{AgentStreamAdapter, AgentStreamAdapterKind, AgentStreamEvent};
use tty7_core::core::cli_agent::CLIAgent;
use tty7_core::daemon::control::{AgentSessionReport, ControlRequest, ReplyOk, feature};

use crate::address::Context;
use crate::backend::Backend;
use crate::child::{Ended, Signals, Watch};
use crate::cli::{TraceAdapterArg, TraceArgs};
use crate::commands::{Outcome, Report};
use crate::virtual_session::{Placement, resolve_parent, resolve_placement};

/// How often the main loop checks a child that is still running while it
/// drains events from the stdout reader thread.
const CHILD_POLL: Duration = Duration::from_millis(5);
/// Read buffer for the tee copy. Output is flushed after every read so a
/// child that prints a line and then waits is visible immediately.
const TEE_CHUNK_BYTES: usize = 16 * 1024;
/// Bounded channel between the stdout tee thread and the reporter loop, so a
/// child that emits normalized events faster than the daemon accepts them
/// applies backpressure instead of growing an unbounded queue.
const TRACE_EVENT_CHANNEL_CAPACITY: usize = 64;
/// Hard cap on child/subagent rows one trace invocation can create. Failed
/// starts stay recorded in the map as `None` so they are not retried.
const MAX_TRACE_SUBAGENTS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TraceAdapter {
    Generic,
    Pi,
    Claude,
    Codex,
    Gemini,
    Qwen,
    OpenCode,
}

impl TraceAdapter {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TraceAdapter::Generic => "generic",
            TraceAdapter::Pi => "pi",
            TraceAdapter::Claude => "claude",
            TraceAdapter::Codex => "codex",
            TraceAdapter::Gemini => "gemini",
            TraceAdapter::Qwen => "qwen",
            TraceAdapter::OpenCode => "opencode",
        }
    }

    fn stream_kind(self) -> Option<AgentStreamAdapterKind> {
        match self {
            TraceAdapter::Generic => None,
            TraceAdapter::Pi => Some(AgentStreamAdapterKind::Pi),
            TraceAdapter::Claude => Some(AgentStreamAdapterKind::Claude),
            TraceAdapter::Codex => Some(AgentStreamAdapterKind::Codex),
            TraceAdapter::Gemini => Some(AgentStreamAdapterKind::Gemini),
            TraceAdapter::Qwen => Some(AgentStreamAdapterKind::Qwen),
            TraceAdapter::OpenCode => Some(AgentStreamAdapterKind::OpenCode),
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
            Some(CLIAgent::Gemini) => ("gemini".to_string(), TraceAdapter::Gemini),
            Some(CLIAgent::Qwen) => ("qwen".to_string(), TraceAdapter::Qwen),
            Some(CLIAgent::OpenCode) => ("opencode".to_string(), TraceAdapter::OpenCode),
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
            "gemini" => TraceAdapter::Gemini,
            "qwen" => TraceAdapter::Qwen,
            "opencode" => TraceAdapter::OpenCode,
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
            TraceAdapterArg::Gemini => TraceAdapter::Gemini,
            TraceAdapterArg::Qwen => TraceAdapter::Qwen,
            TraceAdapterArg::OpenCode => TraceAdapter::OpenCode,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TraceStartErrorKind {
    /// An explicit placement/identity flag could not be resolved. Normal mode
    /// tells the user on stderr while still running the child fail-open.
    Flag,
    /// The daemon is unreachable, old, or answered the report unexpectedly.
    /// Normal mode stays silent; `--json` diagnostics carry the reason.
    Server,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TraceStartError {
    kind: TraceStartErrorKind,
    message: String,
}

impl TraceStartError {
    fn flag(message: impl Into<String>) -> Self {
        Self {
            kind: TraceStartErrorKind::Flag,
            message: message.into(),
        }
    }

    fn server(message: impl Into<String>) -> Self {
        Self {
            kind: TraceStartErrorKind::Server,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for TraceStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone)]
struct TraceStarted {
    id: AgentSessionId,
    placement: Placement,
    identity: AgentSessionIdentity,
}

enum TraceStreamMsg {
    Events(Vec<AgentStreamEvent>),
    ReadError(String),
}

/// Reports adapter output for one trace invocation: metadata updates on the
/// main row, Claude subagent rows, normalized events, and the final End.
struct TraceReporter {
    main_id: AgentSessionId,
    placement: Placement,
    base_identity: AgentSessionIdentity,
    resumable: bool,
    subagents: HashMap<String, Option<AgentSessionId>>,
    completed_subagents: std::collections::HashSet<String>,
    errors: Arc<Diagnostics>,
    enabled: bool,
    main_ended: bool,
}

impl TraceReporter {
    fn new(started: TraceStarted, resumable: bool, errors: Arc<Diagnostics>) -> Self {
        Self {
            main_id: started.id,
            placement: started.placement,
            base_identity: started.identity,
            resumable,
            subagents: HashMap::new(),
            completed_subagents: std::collections::HashSet::new(),
            errors,
            enabled: true,
            main_ended: false,
        }
    }

    fn handle_event(&mut self, backend: &mut dyn Backend, event: AgentStreamEvent) {
        if !self.enabled {
            return;
        }
        match event {
            AgentStreamEvent::Metadata(metadata) => self.report_metadata(backend, metadata),
            AgentStreamEvent::SubagentStart {
                session_id,
                agent_id,
                agent_type,
                cwd,
            } => {
                let _ = self.start_subagent(
                    backend,
                    &agent_id,
                    session_id.as_deref(),
                    agent_type.as_deref(),
                    cwd.as_deref(),
                );
            }
            AgentStreamEvent::SubagentStop { agent_id, outcome } => {
                if self.completed_subagents.contains(&agent_id) {
                    return;
                }
                if let Some(id) = self.ensure_subagent(backend, &agent_id) {
                    self.completed_subagents.insert(agent_id);
                    self.report_end(backend, id, outcome);
                }
            }
            AgentStreamEvent::Event { target, kind } => match target {
                tty7_core::core::agent_stream::AgentStreamTarget::Main => {
                    if let AgentSessionEventKind::End { outcome } = kind {
                        self.report_end(backend, self.main_id, outcome);
                    } else {
                        self.report_event(backend, self.main_id, kind);
                    }
                }
                tty7_core::core::agent_stream::AgentStreamTarget::Subagent { agent_id } => {
                    let Some(id) = self.ensure_subagent(backend, &agent_id) else {
                        return;
                    };
                    if let AgentSessionEventKind::End { outcome } = kind {
                        self.report_end(backend, id, outcome);
                    } else {
                        self.report_event(backend, id, kind);
                    }
                }
            },
        }
    }

    fn report_metadata(
        &mut self,
        backend: &mut dyn Backend,
        metadata: tty7_core::core::agent_stream::AgentStreamMetadata,
    ) {
        let mut identity = self.base_identity.clone();
        let new_external_id = metadata.external_id.clone();
        if let Some(external_id) = new_external_id.as_ref() {
            identity.external_id = Some(external_id.clone());
        }
        let identity = match identity.normalize() {
            Ok(identity) => identity,
            Err(error) => {
                self.errors
                    .push(format!("invalid trace metadata identity: {error}"));
                return;
            }
        };
        let report = AgentSessionReport::Start {
            id: Some(self.main_id),
            identity: identity.clone(),
            title: None,
            cwd: metadata.cwd,
            project_root: None,
            group: None,
            workspace: None,
            resumable: self.resumable,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        };
        match backend.control(ControlRequest::AgentSessionReport { report }) {
            Ok(ReplyOk::AgentSessionReport(_)) => {
                self.base_identity = identity;
            }
            Ok(other) => self.errors.push(format!(
                "the server answered AgentSessionReport with {other:?}"
            )),
            Err(error) => self
                .errors
                .push(format!("reporting trace metadata: {error:#}")),
        }
    }

    fn start_subagent(
        &mut self,
        backend: &mut dyn Backend,
        agent_id: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        cwd: Option<&str>,
    ) -> Option<AgentSessionId> {
        if let Some(existing) = self.subagents.get(agent_id) {
            return *existing;
        }
        if self.subagents.len() >= MAX_TRACE_SUBAGENTS {
            return None;
        }
        let parent = match session_id {
            Some(native) => match self.base_identity.external_id.as_deref() {
                Some(main_native) if main_native == native => {
                    Some(ParentRef::Session { id: self.main_id })
                }
                _ => self.base_identity.parent.clone(),
            },
            None => Some(ParentRef::Session { id: self.main_id }),
        };
        let external_id = session_id
            .map(str::to_string)
            .or_else(|| self.base_identity.external_id.clone());
        let identity = AgentSessionIdentity {
            parent,
            agent: self.base_identity.agent.clone(),
            external_id,
            external_sub_id: Some(agent_id.to_string()),
            instance: None,
        };
        let identity = match identity.normalize() {
            Ok(identity) => identity,
            Err(error) => {
                self.errors
                    .push(format!("invalid trace subagent identity: {error}"));
                self.subagents.insert(agent_id.to_string(), None);
                return None;
            }
        };
        let report = AgentSessionReport::Start {
            id: None,
            identity,
            title: title.map(str::to_string),
            cwd: cwd.map(str::to_string),
            project_root: self.placement.project_root.clone(),
            group: self.placement.group.clone(),
            workspace: Some(self.placement.workspace),
            resumable: false,
            capabilities: Default::default(),
            reported_by: ReportedBy::Trace,
        };
        let result = match backend.control(ControlRequest::AgentSessionReport { report }) {
            Ok(ReplyOk::AgentSessionReport(ack)) => Some(ack.id),
            Ok(other) => {
                self.errors.push(format!(
                    "the server answered AgentSessionReport with {other:?}"
                ));
                None
            }
            Err(error) => {
                self.errors
                    .push(format!("reporting trace subagent start: {error:#}"));
                None
            }
        };
        // Remember failed starts as None so repeated events for the same
        // agent_id do not retry the control request forever.
        self.subagents.insert(agent_id.to_string(), result);
        result
    }

    fn ensure_subagent(
        &mut self,
        backend: &mut dyn Backend,
        agent_id: &str,
    ) -> Option<AgentSessionId> {
        if let Some(existing) = self.subagents.get(agent_id) {
            return *existing;
        }
        self.start_subagent(backend, agent_id, None, None, None)
    }

    /// Close any child row that never received its own `SubagentStop` when
    /// the main process ends, with the unknown outcome.
    fn finish_open_subagents(&mut self, backend: &mut dyn Backend) {
        let open: Vec<(String, AgentSessionId)> = self
            .subagents
            .iter()
            .filter_map(|(agent_id, id)| {
                let id = (*id)?;
                (!self.completed_subagents.contains(agent_id)).then(|| (agent_id.clone(), id))
            })
            .collect();
        for (agent_id, id) in open {
            self.completed_subagents.insert(agent_id);
            self.report_end(backend, id, SessionOutcome::Unknown);
        }
    }

    fn report_event(
        &mut self,
        backend: &mut dyn Backend,
        id: AgentSessionId,
        event: AgentSessionEventKind,
    ) {
        let report = AgentSessionReport::Event {
            id,
            event,
            reported_by: Some(ReportedBy::Trace),
        };
        match backend.control(ControlRequest::AgentSessionReport { report }) {
            Ok(ReplyOk::AgentSessionReport(_)) => {}
            Ok(other) => {
                self.errors.push(format!(
                    "the server answered AgentSessionReport with {other:?}"
                ));
                self.enabled = false;
            }
            Err(error) => {
                self.errors
                    .push(format!("reporting trace event: {error:#}"));
                self.enabled = false;
            }
        }
    }

    fn report_end(
        &mut self,
        backend: &mut dyn Backend,
        id: AgentSessionId,
        outcome: SessionOutcome,
    ) {
        if id == self.main_id {
            if self.main_ended {
                return;
            }
            self.main_ended = true;
            self.finish_open_subagents(backend);
        }
        if let Err(error) = report_trace_end(backend, id, outcome) {
            self.errors.push(format!("reporting trace end: {error:#}"));
            self.enabled = false;
        }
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

    let Some((program, command_args)) = args.cmd.split_first() else {
        unreachable!("checked above");
    };
    let trace_session_id = AgentSessionId::new();
    let stream_kind = selection.adapter.stream_kind();
    let mut command = Command::new(program);
    command
        .args(command_args)
        .env("TTY7_TRACED", "1")
        .stdin(Stdio::inherit())
        .stdout(if stream_kind.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::inherit());
    // The Pi extension consumes these only when the session exists and the
    // daemon knows where its private queue lives. Without them the input
    // channel stays off. The generated id is sent with Start below, so a new
    // trace session gets exactly the id the child was given. The ones this
    // process inherited are of another session, which it was started in.
    for name in [
        AGENT_SESSION_ID_ENV,
        AGENT_SESSION_INPUT_ENV,
        AGENT_SESSION_INPUT_QUEUE_DIR_ENV,
    ] {
        command.env_remove(name);
    }
    let config_dir = ctx
        .config_dir
        .as_deref()
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(tty7_core::core::config::config_dir_path);
    if may_read_session_input(&selection.agent)
        && let Some(queue_dir) = config_dir.map(|dir| input_queue_dir(&dir))
    {
        command
            .env(AGENT_SESSION_ID_ENV, trace_session_id.to_string())
            .env(AGENT_SESSION_INPUT_ENV, "1")
            .env(AGENT_SESSION_INPUT_QUEUE_DIR_ENV, queue_dir);
    }
    let diagnostics = Arc::new(Diagnostics::new(&selection, json_mode, quiet));
    let signals = Signals::catch();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            signals.release();
            // The successful path reports Start after spawning so child output
            // is never delayed by the daemon. If spawn itself failed there is
            // no child to delay, so still record the attempt when the daemon
            // accepts it; reporting remains fail-open and silent.
            if let Ok(started) = report_trace_start_with_context_and_id(
                &args,
                parent.as_ref(),
                &selection,
                cwd.as_deref(),
                instance,
                ctx.ws.as_deref(),
                backend,
                Some(trace_session_id),
            ) {
                let _ = report_trace_end(backend, started.id, SessionOutcome::Failed);
                diagnostics.reported_as(started.id);
            }
            diagnostics.complain(format!("could not run {program}: {error}"));
            diagnostics.emit();
            return Ok(Outcome::Exit(127, empty_report()));
        }
    };

    let child_stdout = child.stdout.take();
    let child = Watch::new(child, signals, {
        let (diagnostics, program) = (diagnostics.clone(), program.clone());
        move |pid| {
            if crate::stdio::can_complain() {
                diagnostics.runs_on(&program, pid);
            }
        }
    });

    // Start the tee before reporting Start: the child's stdout is forwarded
    // by this thread immediately, even if the daemon is slow or unreachable.
    let mut reader = None;
    if let Some(kind) = stream_kind {
        let mut stdout = Some(child_stdout.expect("piped child stdout is present"));
        let (tx, rx) = mpsc::sync_channel::<TraceStreamMsg>(TRACE_EVENT_CHANNEL_CAPACITY);
        // Not the thread's own: what the child started can keep the thread
        // reading after the child has ended.
        let adapter = Arc::new(Mutex::new(AgentStreamAdapter::new(kind)));
        let feeds = adapter.clone();
        let output = child.output();
        let handle = thread::Builder::new()
            .name("tty7-trace-tee".into())
            .spawn(move || {
                let mut buf = [0u8; TEE_CHUNK_BYTES];
                let mut lost = false;
                while let Some(from) = &mut stdout {
                    match from.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let wrote = match lost {
                                false => crate::stdio::try_out(&buf[..n]),
                                true => Ok(()),
                            };
                            match wrote {
                                Ok(()) => {}
                                // The child finds out when it writes again, as
                                // it would with nothing in between. At once,
                                // since what follows can wait for the server.
                                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                                    output.reader_gone.store(true, Ordering::SeqCst);
                                    stdout = None;
                                }
                                // Still read, or the child would be ended.
                                Err(error) => {
                                    lost = true;
                                    output.lost.store(true, Ordering::SeqCst);
                                    eprintln!("tty7: writing to stdout: {error}");
                                }
                            }
                            let events = lock(&feeds).feed(&buf[..n]);
                            if !events.is_empty()
                                && tx.send(TraceStreamMsg::Events(events)).is_err()
                            {
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => {
                            let _ = tx.send(TraceStreamMsg::ReadError(error.to_string()));
                            break;
                        }
                    }
                }
            })
            .expect("spawn trace stdout reader");
        reader = Some((rx, handle, adapter));
    }

    let started = match report_trace_start_with_context_and_id(
        &args,
        parent.as_ref(),
        &selection,
        cwd.as_deref(),
        instance,
        ctx.ws.as_deref(),
        backend,
        Some(trace_session_id),
    ) {
        Ok(started) => {
            diagnostics.reported_as(started.id);
            Some(started)
        }
        Err(error) => {
            if error.kind == TraceStartErrorKind::Flag && !json_mode && !quiet {
                eprintln!("tty7: trace: {}", error.message);
            }
            diagnostics.push(error.message);
            None
        }
    };
    let mut reporter =
        started.map(|started| TraceReporter::new(started, args.resumable, diagnostics.clone()));

    let mut adapter = None;
    let ended = match reader {
        Some((rx, handle, shared_adapter)) => {
            adapter = Some(shared_adapter);
            let mut channel_done = false;
            let mut ended: Option<Ended> = None;
            loop {
                if ended.is_none() {
                    ended = child.ended();
                }
                let mut idle = false;
                if !channel_done {
                    match rx.recv_timeout(CHILD_POLL) {
                        Ok(TraceStreamMsg::Events(events)) => {
                            if let Some(reporter) = reporter.as_mut() {
                                for event in events {
                                    // One read can bring a hundred of them.
                                    if child.output_is_late(false) {
                                        break;
                                    }
                                    reporter.handle_event(backend, event);
                                }
                            }
                        }
                        Ok(TraceStreamMsg::ReadError(message)) => {
                            if reporter.is_some() {
                                diagnostics.push(format!("reading child stdout: {message}"));
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => idle = true,
                        Err(RecvTimeoutError::Disconnected) => channel_done = true,
                    }
                } else if ended.is_none() {
                    ended = Some(child.wait());
                }
                match &ended {
                    None => {}
                    Some(Ended::NotYet { .. }) => break,
                    Some(_) if channel_done || child.output_is_late(idle) => break,
                    Some(_) => {}
                }
            }
            if channel_done && handle.join().is_err() {
                diagnostics.push("trace stdout reader stopped unexpectedly".to_string());
                adapter = None;
            }
            ended.expect("the loop ends with the child")
        }
        None => child.wait(),
    };

    let outcome = match &ended {
        Ended::With(status) => outcome_from_exit_status(*status),
        Ended::Unknown(_) | Ended::NotYet { .. } => SessionOutcome::Unknown,
    };
    if let Some(reporter) = reporter.as_mut() {
        if let Some(adapter) = adapter {
            let finish = lock(&adapter).finish_with_outcome(outcome);
            for event in finish {
                // A last record without a newline can bring a hundred, too. The
                // end is reported all the same.
                if child.output_is_late(false) {
                    break;
                }
                reporter.handle_event(backend, event);
            }
        }
        if !reporter.main_ended {
            reporter.report_end(backend, reporter.main_id, outcome);
        }
    }
    match &ended {
        Ended::With(_) => {}
        Ended::Unknown(error) => diagnostics.complain(format!("waiting for {program}: {error}")),
        // Said by now, if stderr could be written at once.
        Ended::NotYet { pid, .. } => diagnostics.runs_on(&program, *pid),
    }
    diagnostics.emit();
    Ok(Outcome::Exit(child.pass_on(&ended), empty_report()))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn empty_report() -> Report {
    Report {
        human: String::new(),
        json: Value::Null,
    }
}

#[cfg(test)]
pub(crate) fn report_trace_start(
    args: &TraceArgs,
    parent: Option<&ParentRef>,
    selection: &TraceSelection,
    cwd: Option<&str>,
    instance: Option<String>,
    env_workspace: Option<&str>,
    backend: &mut dyn Backend,
) -> std::result::Result<AgentSessionId, String> {
    report_trace_start_with_context(
        args,
        parent,
        selection,
        cwd,
        instance,
        env_workspace,
        backend,
    )
    .map(|started| started.id)
    .map_err(|error| error.message)
}

#[cfg(test)]
fn report_trace_start_with_context(
    args: &TraceArgs,
    parent: Option<&ParentRef>,
    selection: &TraceSelection,
    cwd: Option<&str>,
    instance: Option<String>,
    env_workspace: Option<&str>,
    backend: &mut dyn Backend,
) -> std::result::Result<TraceStarted, TraceStartError> {
    report_trace_start_with_context_and_id(
        args,
        parent,
        selection,
        cwd,
        instance,
        env_workspace,
        backend,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn report_trace_start_with_context_and_id(
    args: &TraceArgs,
    parent: Option<&ParentRef>,
    selection: &TraceSelection,
    cwd: Option<&str>,
    instance: Option<String>,
    env_workspace: Option<&str>,
    backend: &mut dyn Backend,
    preferred_id: Option<AgentSessionId>,
) -> std::result::Result<TraceStarted, TraceStartError> {
    let hello = backend
        .hello()
        .map_err(|e| TraceStartError::server(format!("could not reach tty7 server: {e:#}")))?;
    if !hello.has_feature(feature::AGENT_SESSIONS) {
        return Err(TraceStartError::server(
            "server does not support virtual agent sessions",
        ));
    }
    let machine = match backend.control(ControlRequest::MachineGet) {
        Ok(ReplyOk::MachineTree(machine)) => *machine,
        Ok(other) => {
            return Err(TraceStartError::server(format!(
                "the server answered MachineGet with {other:?}"
            )));
        }
        Err(e) => {
            return Err(TraceStartError::server(format!(
                "reading the machine tree: {e:#}"
            )));
        }
    };
    let placement = resolve_placement(
        &machine,
        parent,
        args.workspace.as_deref(),
        env_workspace,
        cwd,
        args.project.as_deref(),
    )
    .map_err(|e| TraceStartError::flag(format!("resolving trace placement: {e:#}")))?;
    let identity = AgentSessionIdentity {
        parent: parent.cloned(),
        agent: selection.agent.clone(),
        external_id: args.external_id.clone(),
        external_sub_id: args.external_sub_id.clone(),
        instance,
    }
    .normalize()
    .map_err(|e| TraceStartError::flag(format!("invalid trace identity: {e}")))?;
    let report = AgentSessionReport::Start {
        id: preferred_id,
        identity: identity.clone(),
        title: args.name.clone(),
        cwd: cwd.map(str::to_string),
        project_root: placement.project_root.clone(),
        group: placement.group.clone(),
        workspace: Some(placement.workspace),
        resumable: args.resumable,
        capabilities: Default::default(),
        reported_by: ReportedBy::Trace,
    };
    let reply = match backend.control(ControlRequest::AgentSessionReport {
        report: report.clone(),
    }) {
        Ok(reply) => Ok(reply),
        // Older daemons know only explicit-id updates and answer NotFound for
        // a new id. Retry without the preassigned id so trace stays fail-open
        // and old daemons still see the lifecycle; those daemons have no
        // input feature, so the child's input channel stays inert.
        Err(error)
            if preferred_id.is_some()
                && error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                }) =>
        {
            let mut retry = report.clone();
            if let AgentSessionReport::Start { id, .. } = &mut retry {
                *id = None;
            }
            backend.control(ControlRequest::AgentSessionReport { report: retry })
        }
        Err(error) => Err(error),
    }
    .map_err(|e| TraceStartError::server(format!("reporting trace start: {e:#}")))?;
    match reply {
        ReplyOk::AgentSessionReport(ack) => Ok(TraceStarted {
            id: ack.id,
            placement,
            identity,
        }),
        other => Err(TraceStartError::server(format!(
            "the server answered AgentSessionReport with {other:?}"
        ))),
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

pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// What went wrong, for one object on stderr with `--json`. Shared, since the
/// thread that waits for the child has to have its say while the server holds
/// the others up.
struct Diagnostics {
    json_mode: bool,
    quiet: bool,
    selection: TraceSelection,
    noted: Mutex<Noted>,
}

#[derive(Default)]
struct Noted {
    session_id: Option<AgentSessionId>,
    errors: Vec<String>,
    runs_on: bool,
    emitted: bool,
}

impl Diagnostics {
    fn new(selection: &TraceSelection, json_mode: bool, quiet: bool) -> Self {
        Self {
            json_mode,
            quiet,
            selection: selection.clone(),
            noted: Mutex::default(),
        }
    }

    fn reported_as(&self, id: AgentSessionId) {
        lock(&self.noted).session_id = Some(id);
    }

    fn push(&self, error: String) {
        lock(&self.noted).errors.push(error);
    }

    #[cfg(test)]
    fn noted(&self) -> Vec<String> {
        lock(&self.noted).errors.clone()
    }

    /// Without `--json`, says it at once.
    fn complain(&self, message: String) {
        if !self.json_mode {
            eprintln!("tty7: trace: {message}");
        }
        self.push(message);
    }

    /// Says that the child is left running, once, and not only when all else is
    /// done, which the server may never let happen.
    fn runs_on(&self, program: &str, pid: u32) {
        if !std::mem::replace(&mut lock(&self.noted).runs_on, true) {
            self.complain(format!(
                "{program} has not stopped (pid {pid}) and is left running"
            ));
            self.emit();
        }
    }

    /// Writes the object, unless there is nothing in it or it is out already.
    fn emit(&self) {
        let mut noted = lock(&self.noted);
        if !self.json_mode || self.quiet || noted.errors.is_empty() || noted.emitted {
            return;
        }
        noted.emitted = true;
        let value = json!({
            "kind": "trace",
            "agent": self.selection.agent,
            "adapter": self.selection.adapter.as_str(),
            "session_id": noted.session_id.map(|id| id.to_string()),
            "reported": noted.session_id.is_some(),
            "errors": noted.errors,
        });
        eprintln!("{value}");
    }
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
            (vec!["gemini", "-p"], "gemini", TraceAdapter::Gemini),
            (vec!["gemini-cli"], "gemini", TraceAdapter::Gemini),
            (vec!["qwen", "-p"], "qwen", TraceAdapter::Qwen),
            (vec!["qwen-code"], "qwen", TraceAdapter::Qwen),
            (vec!["opencode", "run"], "opencode", TraceAdapter::OpenCode),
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
            ("gemini-cli", "gemini", TraceAdapter::Gemini),
            ("qwen-code", "qwen", TraceAdapter::Qwen),
            ("opencode", "opencode", TraceAdapter::OpenCode),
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
    fn trace_reporter_ends_open_subagents_unknown_and_does_not_retry_failed_starts() {
        use tty7_core::core::agent_session::{AgentSessionEventKind, SessionOutcome};
        use tty7_core::core::agent_stream::{AgentStreamEvent, AgentStreamTarget};

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let selection = TraceSelection {
            agent: "claude".into(),
            adapter: TraceAdapter::Claude,
        };
        let (mut reporter, main_id) = test_reporter(&mut backend, &selection, None, None);
        let child_id = AgentSessionId::new();
        let ack = |id, revision| {
            ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id,
                revision,
                created: false,
                applied: true,
            })
        };
        backend.replies.push_back(ack(child_id, 2)); // subagent start
        backend.replies.push_back(ack(child_id, 3)); // subagent event
        backend.replies.push_back(ack(child_id, 4)); // auto subagent End
        backend.replies.push_back(ack(main_id, 5)); // main End

        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStart {
                session_id: None,
                agent_id: "child-open".into(),
                agent_type: Some("Explore".into()),
                cwd: None,
            },
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::subagent(
                "child-open",
                AgentSessionEventKind::Prompt {
                    text: "work".into(),
                },
            ),
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        );
        let reports: Vec<_> = backend
            .control_calls
            .iter()
            .filter_map(|req| match req {
                ControlRequest::AgentSessionReport { report } => Some(report),
                _ => None,
            })
            .collect();
        assert!(reports.iter().any(|report| matches!(
            report,
            AgentSessionReport::End {
                id,
                outcome: SessionOutcome::Unknown,
                ..
            } if *id == child_id
        )));
        assert!(matches!(
            reports.last(),
            Some(AgentSessionReport::End {
                id,
                outcome: SessionOutcome::Succeeded,
                ..
            }) if *id == main_id
        ));

        // A failed subagent Start is remembered as None: later events for the
        // same agent_id must not retry the control request.
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let (mut reporter, _) = test_reporter(&mut backend, &selection, None, None);
        backend.replies.push_back(ReplyOk::Unit); // wrong reply for Start
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStart {
                session_id: None,
                agent_id: "child-failed".into(),
                agent_type: None,
                cwd: None,
            },
        );
        let after_failure = backend.control_calls.len();
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::Event {
                target: AgentStreamTarget::Subagent {
                    agent_id: "child-failed".into(),
                },
                kind: AgentSessionEventKind::TurnDone,
            },
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStop {
                agent_id: "child-failed".into(),
                outcome: SessionOutcome::Failed,
            },
        );
        assert_eq!(
            backend.control_calls.len(),
            after_failure,
            "failed subagent start must not be retried"
        );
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

    fn ack_queue(backend: &mut MockBackend, id: AgentSessionId, count: usize) {
        for revision in 1..=count as u64 {
            backend
                .replies
                .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                    id,
                    revision,
                    created: revision == 1,
                    applied: true,
                }));
        }
    }

    fn test_reporter(
        backend: &mut MockBackend,
        selection: &TraceSelection,
        parent: Option<ParentRef>,
        external_id: Option<&str>,
    ) -> (TraceReporter, AgentSessionId) {
        let id = AgentSessionId::new();
        let placement = Placement {
            workspace: backend.machine.workspaces[0].id,
            project_root: Some("/proj".into()),
            group: Some(SessionGroup::Repo {
                root: "/proj".into(),
            }),
        };
        let identity = AgentSessionIdentity {
            parent,
            agent: selection.agent.clone(),
            external_id: external_id.map(str::to_string),
            external_sub_id: None,
            instance: Some("trace-test".into()),
        };
        let started = TraceStarted {
            id,
            placement,
            identity: identity.normalize().unwrap(),
        };
        (
            TraceReporter::new(
                started,
                true,
                Arc::new(Diagnostics::new(selection, true, true)),
            ),
            id,
        )
    }

    #[test]
    fn trace_reporter_maps_metadata_events_subagents_and_end() {
        use tty7_core::core::agent_session::{ActivityPhase, AgentSessionEventKind};
        use tty7_core::core::agent_stream::{
            AgentStreamEvent, AgentStreamMetadata, AgentStreamTarget,
        };

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let selection = TraceSelection {
            agent: "claude".into(),
            adapter: TraceAdapter::Claude,
        };
        let (mut reporter, main_id) = test_reporter(
            &mut backend,
            &selection,
            Some(ParentRef::Pane { pane: 3 }),
            None,
        );
        let child_id = AgentSessionId::new();
        let replies: Vec<ReplyOk> = [
            main_id,  // metadata Start with id
            main_id,  // prompt
            main_id,  // activity
            child_id, // subagent Start
            child_id, // subagent reply
            child_id, // subagent End
            main_id,  // main End
        ]
        .into_iter()
        .enumerate()
        .map(|(i, id)| {
            ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id,
                revision: i as u64 + 2,
                created: false,
                applied: true,
            })
        })
        .collect();
        backend.replies.extend(replies);

        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::Metadata(AgentStreamMetadata {
                external_id: Some("native-claude-1".into()),
                cwd: Some("/work/demo".into()),
            }),
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::Prompt {
                text: "hello".into(),
            }),
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some("Bash".into()),
                summary: "ls".into(),
                call: None,
            }),
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStart {
                session_id: Some("native-claude-1".into()),
                agent_id: "agent-1".into(),
                agent_type: Some("Explore".into()),
                cwd: Some("/work/demo/sub".into()),
            },
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::Event {
                target: AgentStreamTarget::Subagent {
                    agent_id: "agent-1".into(),
                },
                kind: AgentSessionEventKind::Reply {
                    text: "child answer".into(),
                },
            },
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStop {
                agent_id: "agent-1".into(),
                outcome: SessionOutcome::Unknown,
            },
        );
        // Adapter finish emits an End event; it maps to the End report once.
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        );
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded,
            }),
        );
        assert_eq!(reporter.errors.noted(), [""; 0]);

        let calls = &backend.control_calls;
        assert_eq!(calls.len(), 7, "{calls:?}");
        let AgentSessionReport::Start {
            id,
            identity,
            cwd,
            project_root,
            group,
            workspace,
            resumable,
            ..
        } = (match &calls[0] {
            ControlRequest::AgentSessionReport { report } => report,
            other => panic!("expected Start metadata, got {other:?}"),
        })
        else {
            panic!("expected Start metadata");
        };
        assert_eq!(*id, Some(main_id));
        assert_eq!(identity.external_id.as_deref(), Some("native-claude-1"));
        assert_eq!(identity.agent, "claude");
        assert_eq!(identity.instance.as_deref(), Some("trace-test"));
        assert_eq!(cwd.as_deref(), Some("/work/demo"));
        assert!(project_root.is_none() && group.is_none() && workspace.is_none());
        assert!(*resumable);

        assert!(matches!(
            &calls[1],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Event {
                    id: seam,
                    event: AgentSessionEventKind::Prompt { text },
                    reported_by: Some(ReportedBy::Trace),
                }
            } if *seam == main_id && text == "hello"
        ));
        assert!(matches!(
            &calls[2],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Event {
                    event: AgentSessionEventKind::Activity { .. },
                    ..
                }
            }
        ));

        let AgentSessionReport::Start {
            id,
            identity,
            title,
            cwd,
            workspace,
            resumable,
            ..
        } = (match &calls[3] {
            ControlRequest::AgentSessionReport { report } => report,
            other => panic!("expected subagent Start, got {other:?}"),
        })
        else {
            panic!("expected subagent Start");
        };
        assert_eq!(*id, None);
        assert_eq!(
            identity.parent,
            Some(ParentRef::Session { id: main_id }),
            "matching native session nests the child under the trace row"
        );
        assert_eq!(identity.agent, "claude");
        assert_eq!(identity.external_id.as_deref(), Some("native-claude-1"));
        assert_eq!(identity.external_sub_id.as_deref(), Some("agent-1"));
        assert_eq!(identity.instance, None);
        assert_eq!(title.as_deref(), Some("Explore"));
        assert_eq!(cwd.as_deref(), Some("/work/demo/sub"));
        assert_eq!(*workspace, Some(backend.machine.workspaces[0].id));
        assert!(!*resumable);

        assert!(matches!(
            &calls[4],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Event {
                    id: child,
                    event: AgentSessionEventKind::Reply { .. },
                    ..
                }
            } if *child == child_id
        ));
        assert!(matches!(
            &calls[5],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    id: child,
                    outcome: SessionOutcome::Unknown,
                    ..
                }
            } if *child == child_id
        ));
        assert!(matches!(
            &calls[6],
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    id: main,
                    outcome: SessionOutcome::Succeeded,
                    ..
                }
            } if *main == main_id
        ));
    }

    #[test]
    fn trace_reporter_subagent_falls_back_to_pane_parent_and_lazily_creates() {
        use tty7_core::core::agent_session::AgentSessionEventKind;
        use tty7_core::core::agent_stream::{AgentStreamEvent, AgentStreamTarget};

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let selection = TraceSelection {
            agent: "claude".into(),
            adapter: TraceAdapter::Claude,
        };
        let (mut reporter, main_id) = test_reporter(
            &mut backend,
            &selection,
            Some(ParentRef::Pane { pane: 3 }),
            Some("native-main"),
        );
        let child_id = AgentSessionId::new();
        ack_queue(&mut backend, main_id, 1);
        // Replace the generic queue: metadata then child Start then event.
        backend.replies.clear();
        backend
            .replies
            .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id: main_id,
                revision: 2,
                created: false,
                applied: true,
            }));
        backend
            .replies
            .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id: child_id,
                revision: 1,
                created: true,
                applied: true,
            }));
        backend
            .replies
            .push_back(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id: child_id,
                revision: 2,
                created: false,
                applied: true,
            }));

        // Mismatched session_id uses the trace row's pane parent.
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::SubagentStart {
                session_id: Some("other-session".into()),
                agent_id: "agent-x".into(),
                agent_type: None,
                cwd: None,
            },
        );
        // An event for an unknown agent_id creates the child lazily using the
        // main row's native session id.
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::Event {
                target: AgentStreamTarget::Subagent {
                    agent_id: "agent-lazy".into(),
                },
                kind: AgentSessionEventKind::Reply {
                    text: "lazy".into(),
                },
            },
        );
        assert_eq!(reporter.errors.noted(), [""; 0]);
        let starts: Vec<&AgentSessionIdentity> = backend
            .control_calls
            .iter()
            .filter_map(|call| match call {
                ControlRequest::AgentSessionReport {
                    report: AgentSessionReport::Start { identity, .. },
                } => Some(identity),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 2, "{:?}", backend.control_calls);
        assert_eq!(starts[0].parent, Some(ParentRef::Pane { pane: 3 }));
        assert_eq!(starts[1].parent, Some(ParentRef::Session { id: main_id }));
        assert_eq!(starts[1].external_id.as_deref(), Some("native-main"));
        assert_eq!(starts[1].external_sub_id.as_deref(), Some("agent-lazy"));
    }

    #[test]
    fn trace_report_errors_are_fail_open_and_disable_further_reports() {
        use tty7_core::core::agent_session::AgentSessionEventKind;
        use tty7_core::core::agent_stream::AgentStreamEvent;

        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let selection = TraceSelection {
            agent: "pi".into(),
            adapter: TraceAdapter::Pi,
        };
        let (mut reporter, _main_id) = test_reporter(&mut backend, &selection, None, None);
        // No queued replies: MockBackend answers Unit, which is not a report
        // ack. The event is recorded as an error, later events are dropped,
        // and the reporter never panics.
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::Prompt { text: "hi".into() }),
        );
        assert!(!reporter.errors.noted().is_empty());
        assert!(!reporter.enabled);
        let before = backend.control_calls.len();
        reporter.handle_event(
            &mut backend,
            AgentStreamEvent::main(AgentSessionEventKind::Reply {
                text: "late".into(),
            }),
        );
        assert_eq!(backend.control_calls.len(), before);
    }

    #[test]
    fn trace_start_classifies_explicit_flags_apart_from_daemon_errors() {
        let blank = tempfile::tempdir().unwrap();
        let args = trace_args(&[
            "--agent",
            "generic",
            "--workspace",
            "does-not-exist",
            "--",
            "echo",
            "hi",
        ]);
        let selection = select_trace(&args.agent, args.adapter, &args.cmd);
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let error = report_trace_start_with_context(
            &args,
            None,
            &selection,
            blank.path().to_str(),
            Some("trace-x".into()),
            None,
            &mut backend,
        )
        .unwrap_err();
        assert_eq!(error.kind, TraceStartErrorKind::Flag, "{error:?}");

        let bad_project = trace_args(&[
            "--agent",
            "generic",
            "--workspace",
            "api",
            "--project",
            "/definitely/not/a/project",
            "--",
            "echo",
            "hi",
        ]);
        let selection = select_trace(&bad_project.agent, bad_project.adapter, &bad_project.cmd);
        let mut backend = MockBackend::with_machine(two_workspace_machine());
        let error = report_trace_start_with_context(
            &bad_project,
            None,
            &selection,
            blank.path().to_str(),
            Some("trace-x".into()),
            None,
            &mut backend,
        )
        .unwrap_err();
        assert_eq!(error.kind, TraceStartErrorKind::Flag, "{error:?}");

        let mut backend = MockBackend::default();
        backend.unreachable = true;
        let error = report_trace_start_with_context(
            &args,
            None,
            &selection,
            blank.path().to_str(),
            Some("trace-x".into()),
            None,
            &mut backend,
        )
        .unwrap_err();
        assert_eq!(error.kind, TraceStartErrorKind::Server, "{error:?}");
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

    /// Panes and workspaces of this machine mean nothing on another one, so a
    /// session reported there gets neither from this shell. Told of no
    /// workspace, it is not reported at all, and the command runs all the same.
    #[test]
    fn a_trace_for_another_machine_takes_nothing_from_this_shell() {
        let machine = two_workspace_machine();
        let ws = machine.workspaces[0].id.to_string();
        let ctx = Context {
            pane: Some("1".into()),
            ws: Some(ws.clone()),
            ..Context::default()
        };
        // The one that cannot be run is reported from another place.
        let mut programs = vec![("/definitely/not/a/real/tty7-trace-program", 127)];
        if cfg!(unix) {
            programs.push(("/bin/sh", 0));
        }
        for (program, code) in programs {
            for named in [true, false] {
                let mut backend = MockBackend::with_machine(machine.clone());
                ack_queue(&mut backend, AgentSessionId::new(), 2);
                let mut line = vec!["tty7", "-m", "devbox", "--quiet", "trace"];
                if named {
                    line.extend(["--workspace", &ws]);
                }
                line.extend(["--agent", "generic", "--", program, "-c", "exit 0"]);
                let out = execute(Cli::try_parse_from(line).unwrap(), &ctx, &mut backend).unwrap();
                assert!(
                    matches!(out, Outcome::Exit(seen, _) if seen == code),
                    "{out:?}"
                );
                let starts: Vec<_> = backend
                    .control_calls
                    .iter()
                    .filter_map(|call| match call {
                        ControlRequest::AgentSessionReport {
                            report: AgentSessionReport::Start { identity, .. },
                        } => Some(&identity.parent),
                        _ => None,
                    })
                    .collect();
                let expected: &[&Option<ParentRef>] = if named { &[&None] } else { &[] };
                assert_eq!(starts, expected, "{program}, --workspace: {named}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn trace_spawn_failure_without_a_daemon_stays_fail_open() {
        let mut backend = MockBackend::default();
        backend.unreachable = true;
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "--json",
                "trace",
                "--agent",
                "generic",
                "--workspace",
                "ignored",
                "--",
                "/definitely/not/a/real/tty7-trace-program",
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(127, _)), "{out:?}");
        assert!(backend.control_calls.is_empty());

        let mut backend = MockBackend::default();
        backend.features.retain(|f| f != feature::AGENT_SESSIONS);
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "trace",
                "--agent",
                "generic",
                "--",
                "/definitely/not/a/real/tty7-trace-program",
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(127, _)), "{out:?}");
        assert!(backend.control_calls.is_empty());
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
    #[test]
    fn trace_retries_without_the_reserved_id_on_an_old_daemon() {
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
        // An older daemon only knows explicit-id updates and answers NotFound
        // for the reserved id; trace retries without id and still reports.
        backend
            .control_errors
            .push_back(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such agent session",
            )));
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
                "exit 0",
            ])
            .unwrap(),
            &Context::default(),
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(0, _)), "{out:?}");
        let reports: Vec<&AgentSessionReport> = backend
            .control_calls
            .iter()
            .filter_map(|req| match req {
                ControlRequest::AgentSessionReport { report } => Some(report),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 3, "{:?}", backend.control_calls);
        assert!(matches!(
            reports[0],
            AgentSessionReport::Start { id: Some(_), .. }
        ));
        assert!(matches!(
            reports[1],
            AgentSessionReport::Start { id: None, .. }
        ));
        assert!(matches!(
            reports[2],
            AgentSessionReport::End { id: seen, .. } if *seen == id
        ));
    }

    #[test]
    fn only_a_session_of_another_known_agent_has_no_input_channel() {
        for (args, agent, reads) in [
            (&["--", "pi", "-p"][..], "pi", true),
            (&["--agent", "omp", "--", "./run.sh"], "omp", true),
            // What tty7 does not recognize may well start a Pi.
            (
                &["--", "npx", "@earendil-works/pi-coding-agent"],
                "generic",
                true,
            ),
            (&["--", "npx", "@oh-my-pi/pi-coding-agent"], "generic", true),
            (&["--", "npm", "exec", "--", "pi"], "generic", true),
            (&["--", "./run.sh"], "generic", true),
            (&["--agent", "reviewer", "--", "./run.sh"], "reviewer", true),
            // No Pi either of them. That the first is taken for one gives it
            // nothing that it would not get anyway.
            (&["--", "node", "worker.js", "/tmp/pi/data"], "pi", true),
            (&["--", "node", "worker.js", "/tmp/data"], "generic", true),
            (&["--", "claude", "-p", "ask pi"], "claude", false),
            (&["--", "npx", "@openai/codex", "exec"], "codex", false),
            (&["--agent", "claude", "--", "./run.sh"], "claude", false),
            (&["--agent", "Claude-Code", "--", "pi"], "claude", false),
            (&["--agent", "goose", "--", "./run.sh"], "goose", false),
            (
                &["--agent", "claude", "--adapter", "pi", "--", "pi"],
                "claude",
                false,
            ),
        ] {
            let args = trace_args(args);
            let selection = select_trace(&args.agent, args.adapter, &args.cmd);
            assert_eq!(selection.agent, agent, "{args:?}");
            assert_eq!(may_read_session_input(agent), reads, "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn trace_gives_the_child_the_input_channel_session_and_private_queue_env() {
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
        let dir = tempfile::tempdir().unwrap();
        let queue_dir = tty7_core::core::agent_input::input_queue_dir(dir.path());
        let id_file = dir.path().join("env-session-id");
        let script = format!(
            r#"test "$TTY7_TRACED" = 1 && test "$TTY7_AGENT_INPUT" = 1 && test "$TTY7_AGENT_INPUT_QUEUE_DIR" = "{}" && printf '%s' "$TTY7_AGENT_SESSION_ID" > "{}" && exit 13"#,
            queue_dir.display(),
            id_file.display()
        );
        let ws_arg = ws.to_string();
        let ctx = Context {
            config_dir: Some(dir.path().to_string_lossy().into_owned()),
            ..Context::default()
        };
        let out = execute(
            Cli::try_parse_from([
                "tty7",
                "trace",
                "--agent",
                "pi",
                "--workspace",
                &ws_arg,
                "--",
                "/bin/sh",
                "-c",
                &script,
            ])
            .unwrap(),
            &ctx,
            &mut backend,
        )
        .unwrap();
        assert!(matches!(out, Outcome::Exit(13, _)), "{out:?}");
        let env_id: AgentSessionId = std::fs::read_to_string(&id_file)
            .unwrap()
            .parse()
            .expect("child got a canonical session id");
        let starts: Vec<&AgentSessionReport> = backend
            .control_calls
            .iter()
            .filter_map(|req| match req {
                ControlRequest::AgentSessionReport { report } => Some(report),
                _ => None,
            })
            .collect();
        assert_eq!(starts.len(), 2, "{:?}", backend.control_calls);
        assert!(matches!(
            starts[0],
            AgentSessionReport::Start { id: Some(seen), .. } if *seen == env_id
        ));
    }
}
