//! Runtime registry for virtual agent sessions.
//!
//! Summaries live in the machine tree ([`MachineStore`]); this registry owns
//! the per-session in-memory log rings, the normalized dedup index, lifecycle
//! and TTL cleanup, and the report reducers. Rings are memory-only and never
//! written to disk. Virtual-session operations never touch panes or tabs and
//! never modify a parent pane's agent state.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::agent_hook_route::{
    HookChildRoute, HookEventName, HookPayload, HookSessionPlan, plan_hook_session,
};
use crate::core::agent_session::{
    AgentSessionDecision, AgentSessionDedupKey, AgentSessionEventKind, AgentSessionId,
    AgentSessionIdentity, AgentSessionLogEntry, AgentSessionSummary, MAX_AGENT_SESSION_LOG_ENTRIES,
    ParentRef, ReportedBy, SessionCapabilities, SessionGroup, SessionOutcome, SessionPhase,
    WaitingKind, agent_supports_hook_decisions, append_agent_session_log_entry,
    clamp_virtual_agent_session_ttl_secs, initial_agent_session_title, normalize_agent_key,
    normalize_title, validate_agent_session_path, validate_decision_request_id,
};
use crate::core::agent_session_history::{
    AgentSessionHistorySettings, AgentSessionHistoryState, AgentSessionHistoryStore,
    HISTORY_DIR_NAME,
};
use crate::core::cli_agent::AgentStatus;
use crate::core::config::Config;
use crate::core::group_key::{AutoKey, pinned_folder_for};
use crate::core::machine::{
    AgentSessionLimitError, AgentSessionLimitScope, Machine, MachineStore, Workspace,
};
use crate::core::session::WorkspaceId;
use crate::daemon::control::{
    AgentSessionDecisionAck, AgentSessionLogReply, AgentSessionReport, AgentSessionReportAck,
    feature,
};
use crate::host::Host;

/// Background TTL sweep cadence. Capacity checks and reads also sweep lazily.
pub const AGENT_SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// Pending decision limits. Over any limit the hook bridge gets no decision
/// and falls back to the agent's normal approval flow (fail-open).
pub const DEFAULT_AGENT_DECISION_MAX_PER_SESSION: usize = 4;
pub const DEFAULT_AGENT_DECISION_MAX_PER_DAEMON: usize = 32;
/// How long a pending permission/question stays answerable before the daemon
/// resolves it to "no decision" and the hook bails out.
pub const DEFAULT_AGENT_DECISION_TIMEOUT_MS: u64 = 60_000;
/// Hard cap on a hook's requested wait, even if a report asks for more.
pub const MAX_AGENT_DECISION_WAIT_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentDecisionLimits {
    pub max_per_session: usize,
    pub max_per_daemon: usize,
    pub timeout_ms: u64,
    pub max_wait_ms: u64,
}

impl Default for AgentDecisionLimits {
    fn default() -> Self {
        Self {
            max_per_session: DEFAULT_AGENT_DECISION_MAX_PER_SESSION,
            max_per_daemon: DEFAULT_AGENT_DECISION_MAX_PER_DAEMON,
            timeout_ms: DEFAULT_AGENT_DECISION_TIMEOUT_MS,
            max_wait_ms: MAX_AGENT_DECISION_WAIT_MS,
        }
    }
}

#[derive(Default)]
struct DecisionSlotState {
    done: bool,
    decision: Option<AgentSessionDecision>,
}

#[derive(Default)]
struct DecisionSlot {
    state: Mutex<DecisionSlotState>,
    ready: Condvar,
}

impl DecisionSlot {
    fn resolve(&self, decision: Option<AgentSessionDecision>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.done {
            return;
        }
        state.done = true;
        state.decision = decision;
        self.ready.notify_all();
    }

    fn wait(&self, timeout: Duration) -> Option<AgentSessionDecision> {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.done {
                return state.decision;
            }
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return None;
            };
            if remaining.is_zero() {
                return None;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }
}

struct PendingDecision {
    session_id: AgentSessionId,
    request_id: String,
    kind: WaitingKind,
    source_pane: u64,
    source_pid: u32,
    created_at_ms: u64,
    expires_at_ms: u64,
    slot: Arc<DecisionSlot>,
}

/// A hook bridge's handle to one pending decision. Awaiting it either returns
/// allow/deny or `None` when the request timed out, was cancelled, or the
/// session ended.
pub struct PendingDecisionWait {
    session_id: AgentSessionId,
    request_id: String,
    timeout: Duration,
    slot: Arc<DecisionSlot>,
}

impl PendingDecisionWait {
    pub fn session_id(&self) -> AgentSessionId {
        self.session_id
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// Clock used by the registry; returns Unix epoch milliseconds.
pub type AgentSessionClock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// A registry operation failed. Mapped to wire errors at the control boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSessionError {
    NotFound(String),
    InvalidInput(String),
    LimitExceeded { message: String },
    Internal(String),
}

impl AgentSessionError {
    pub fn from_io(error: &std::io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref::<Self>()
    }

    pub fn message(&self) -> &str {
        match self {
            AgentSessionError::NotFound(m)
            | AgentSessionError::InvalidInput(m)
            | AgentSessionError::LimitExceeded { message: m }
            | AgentSessionError::Internal(m) => m,
        }
    }

    fn not_found() -> Self {
        AgentSessionError::NotFound("no such agent session".to_string())
    }

    fn invalid(message: impl Into<String>) -> Self {
        AgentSessionError::InvalidInput(message.into())
    }

    fn internal(message: impl Into<String>) -> Self {
        AgentSessionError::Internal(message.into())
    }

    pub fn wire_kind(&self) -> crate::daemon::control::WireErrorKind {
        use crate::daemon::control::WireErrorKind;
        match self {
            AgentSessionError::NotFound(_) => WireErrorKind::NotFound,
            AgentSessionError::InvalidInput(_) => WireErrorKind::InvalidInput,
            AgentSessionError::LimitExceeded { .. } => WireErrorKind::LimitExceeded,
            AgentSessionError::Internal(_) => WireErrorKind::Other,
        }
    }
}

impl std::fmt::Display for AgentSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for AgentSessionError {}

impl From<AgentSessionError> for std::io::Error {
    fn from(error: AgentSessionError) -> Self {
        let kind = match error {
            AgentSessionError::NotFound(_) => std::io::ErrorKind::NotFound,
            AgentSessionError::InvalidInput(_) | AgentSessionError::LimitExceeded { .. } => {
                std::io::ErrorKind::InvalidInput
            }
            AgentSessionError::Internal(_) => std::io::ErrorKind::Other,
        };
        std::io::Error::new(kind, error)
    }
}

type ActivitySink = Arc<dyn Fn(AgentSessionId, u64) + Send + Sync>;

struct Inner {
    rings: HashMap<AgentSessionId, Vec<AgentSessionLogEntry>>,
    dedup: HashMap<AgentSessionDedupKey, AgentSessionId>,
    workspaces: HashMap<AgentSessionId, WorkspaceId>,
    activity: HashMap<u64, ActivitySink>,
    next_subscriber: u64,
    pending_decisions: HashMap<String, PendingDecision>,
}

pub struct AgentSessionActivitySubscription {
    registry: Weak<AgentSessionRegistry>,
    id: u64,
}

impl Drop for AgentSessionActivitySubscription {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade()
            && let Ok(mut inner) = registry.inner.lock()
        {
            inner.activity.remove(&self.id);
        }
    }
}

pub struct AgentSessionRegistry {
    store: Arc<MachineStore>,
    ttl_ms: u64,
    notify_on_waiting: bool,
    history: Option<AgentSessionHistoryStore>,
    clock: AgentSessionClock,
    decision_limits: AgentDecisionLimits,
    inner: Mutex<Inner>,
}

impl AgentSessionRegistry {
    /// System clock and default TTL (1 hour).
    pub fn new(store: Arc<MachineStore>, ttl_secs: u64) -> Arc<Self> {
        Self::with_clock(store, ttl_secs, system_now_ms)
    }

    /// Registry with an injected millisecond clock.
    pub fn with_clock<F>(store: Arc<MachineStore>, ttl_secs: u64, clock: F) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_clock_and_settings(store, ttl_secs, true, clock)
    }

    /// Daemon startup defaults: TTL, notification switch, and optional local
    /// history settings read leniently from the config file.
    pub fn from_config(store: Arc<MachineStore>) -> Arc<Self> {
        let cfg = Config::load();
        let history_settings = AgentSessionHistorySettings::from_values(
            cfg.agent_session_history,
            cfg.agent_session_history_max_entries,
            cfg.agent_session_history_max_bytes,
            cfg.agent_session_history_max_total_bytes,
            cfg.agent_session_history_ttl_secs,
        );
        let history = if history_settings.enabled {
            crate::core::config::config_path(HISTORY_DIR_NAME)
                .map(|dir| AgentSessionHistoryStore::new(dir, history_settings.clone()))
        } else {
            None
        };
        Self::with_clock_and_settings_and_history(
            store,
            cfg.virtual_agent_session_ttl_secs,
            cfg.notify_on_agent_session_waiting,
            history,
            system_now_ms,
        )
    }

    pub fn with_clock_and_settings<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        clock: F,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_clock_and_settings_and_limits_and_history(
            store,
            ttl_secs,
            notify_on_waiting,
            None,
            clock,
            AgentDecisionLimits::default(),
        )
    }

    pub fn with_clock_and_settings_and_limits<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        clock: F,
        decision_limits: AgentDecisionLimits,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_clock_and_settings_and_limits_and_history(
            store,
            ttl_secs,
            notify_on_waiting,
            None,
            clock,
            decision_limits,
        )
    }

    pub fn with_clock_and_settings_and_history<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        history: Option<AgentSessionHistoryStore>,
        clock: F,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_clock_and_settings_and_limits_and_history(
            store,
            ttl_secs,
            notify_on_waiting,
            history,
            clock,
            AgentDecisionLimits::default(),
        )
    }

    pub fn with_clock_and_settings_and_limits_and_history<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        history: Option<AgentSessionHistoryStore>,
        clock: F,
        decision_limits: AgentDecisionLimits,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        let clock: AgentSessionClock = Arc::new(clock);
        let ttl_secs = clamp_virtual_agent_session_ttl_secs(ttl_secs);
        let registry = Arc::new(Self {
            store: Arc::clone(&store),
            ttl_ms: ttl_secs.saturating_mul(1000),
            notify_on_waiting,
            history,
            clock,
            decision_limits,
            inner: Mutex::new(Inner {
                rings: HashMap::new(),
                dedup: HashMap::new(),
                workspaces: HashMap::new(),
                activity: HashMap::new(),
                next_subscriber: 1,
                pending_decisions: HashMap::new(),
            }),
        });
        registry.recover(store);
        registry
    }

    /// Daemon boot/handoff-adopt/exec recovery: active summaries become lost
    /// at boot time, ended summaries stay, rings are empty, and the dedup index
    /// is rebuilt. No in-memory ring crosses a restart.
    fn recover(&self, store: Arc<MachineStore>) {
        let now = (self.clock)();
        let machine = store.machine();
        let mut active = Vec::new();
        for ws in &machine.workspaces {
            for summary in &ws.agent_sessions {
                if matches!(
                    summary.phase,
                    SessionPhase::Starting | SessionPhase::Running
                ) {
                    active.push((ws.id, summary.id));
                }
            }
        }
        for (workspace, id) in active {
            let Some(mut summary) = store.agent_session(id) else {
                continue;
            };
            summary.phase = SessionPhase::Lost;
            summary.status = AgentStatus::Idle;
            summary.outcome = None;
            summary.waiting = None;
            summary.current = None;
            summary.lost_at = Some(now);
            summary.revision = summary.revision.saturating_add(1);
            if let Err(e) = store.agent_session_upsert(workspace, summary, None) {
                log::warn!("could not mark agent session {id} lost at startup: {e}");
            }
        }

        self.sweep_history(now);

        let machine = store.machine();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for ws in &machine.workspaces {
            for summary in &ws.agent_sessions {
                inner.workspaces.insert(summary.id, ws.id);
                inner.rings.insert(summary.id, Vec::new());
                let key = summary_dedup_key(summary);
                if let Some(other) = inner.dedup.insert(key, summary.id)
                    && other != summary.id
                {
                    log::warn!(
                        "persisted agent sessions {} and {} share an identity key",
                        other,
                        summary.id
                    );
                    inner.dedup.insert(summary_dedup_key(summary), other);
                }
            }
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_ms / 1000
    }

    pub fn notify_on_agent_session_waiting(&self) -> bool {
        self.notify_on_waiting
    }

    pub fn store(&self) -> &Arc<MachineStore> {
        &self.store
    }

    /// Subscribe to applied-report activity (id + resulting revision).
    pub fn subscribe_activity<F>(self: &Arc<Self>, sink: F) -> AgentSessionActivitySubscription
    where
        F: Fn(AgentSessionId, u64) + Send + Sync + 'static,
    {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = inner.next_subscriber;
        inner.next_subscriber = inner.next_subscriber.saturating_add(1);
        inner.activity.insert(id, Arc::new(sink));
        AgentSessionActivitySubscription {
            registry: Arc::downgrade(self),
            id,
        }
    }

    fn notify_activity(&self, updates: &[(AgentSessionId, u64)]) {
        if updates.is_empty() {
            return;
        }
        let sinks: Vec<ActivitySink> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.activity.values().cloned().collect()
        };
        for (id, revision) in updates {
            for sink in &sinks {
                sink(*id, *revision);
            }
        }
    }

    pub fn sweep_expired(&self) -> Vec<AgentSessionId> {
        let now = (self.clock)();
        self.sweep_expired_at(now)
    }

    /// Remove expired `Ended`/`Lost` summaries and their rings at `now_ms`.
    /// Active sessions are never removed here.
    pub fn sweep_expired_at(&self, now_ms: u64) -> Vec<AgentSessionId> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now_ms)
    }

    fn sweep_locked(&self, inner: &mut Inner, now_ms: u64) -> Vec<AgentSessionId> {
        self.expire_pending_locked(inner, now_ms);
        let machine = self.store.machine();
        let mut retained = HashSet::new();
        let mut expired = Vec::new();
        for ws in &machine.workspaces {
            for summary in &ws.agent_sessions {
                retained.insert(summary.id);
                if expired_at(summary, self.ttl_ms, now_ms) {
                    expired.push((ws.id, summary.id));
                }
            }
        }

        // A workspace deleted outside this registry takes its summaries and
        // rings with it.
        let stale: Vec<AgentSessionId> = inner
            .workspaces
            .iter()
            .filter(|(id, _)| !retained.contains(id))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.forget_history(id);
            remove_session_state(inner, id);
        }

        let mut removed = Vec::new();
        for (_workspace, id) in expired {
            match self.store.remove_agent_session(id, None) {
                Ok(_) => {
                    self.forget_history(id);
                    remove_session_state(inner, id);
                    removed.push(id);
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        self.forget_history(id);
                        remove_session_state(inner, id);
                    } else {
                        log::warn!("could not expire agent session {id}: {e}");
                    }
                }
            }
        }
        self.sweep_history(now_ms);
        removed
    }

    /// Sum total delivered as a notification result for a waiting episode.
    pub fn report(
        &self,
        report: AgentSessionReport,
        host: &dyn Host,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let result = match report {
            AgentSessionReport::Start {
                id,
                identity,
                title,
                cwd,
                project_root,
                group,
                workspace,
                resumable,
                capabilities,
                reported_by,
            } => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                self.sweep_locked(&mut inner, now);
                let ack = match id {
                    Some(id) => self.start_with_id_locked(
                        &mut inner,
                        id,
                        identity,
                        title,
                        cwd,
                        project_root,
                        group,
                        resumable,
                        capabilities,
                        now,
                        &mut notifications,
                    )?,
                    None => self.start_resolve_locked(
                        &mut inner,
                        host,
                        identity,
                        title,
                        cwd,
                        project_root,
                        group,
                        workspace,
                        resumable,
                        capabilities,
                        reported_by,
                        now,
                        &mut notifications,
                    )?,
                };
                if ack.applied || ack.created {
                    self.persist_history_locked(&inner, ack.id);
                }
                drop(inner);
                ack
            }
            AgentSessionReport::Event {
                id,
                event,
                reported_by,
            } => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                self.sweep_locked(&mut inner, now);
                let ack =
                    self.event_locked(&mut inner, id, event, reported_by, now, &mut notifications)?;
                if ack.applied {
                    self.persist_history_locked(&inner, ack.id);
                }
                drop(inner);
                ack
            }
            AgentSessionReport::End {
                id,
                outcome,
                message,
                reported_by,
            } => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                self.sweep_locked(&mut inner, now);
                let ack = self.end_locked(
                    &mut inner,
                    id,
                    outcome,
                    message,
                    reported_by,
                    now,
                    &mut notifications,
                )?;
                if ack.applied {
                    self.persist_history_locked(&inner, ack.id);
                }
                drop(inner);
                ack
            }
        };
        self.notify_activity(&notifications);
        Ok(result)
    }

    /// Look up an existing virtual session by its normalized identity tuple.
    pub fn find_by_identity(&self, identity: &AgentSessionIdentity) -> Option<AgentSessionId> {
        let normalized = identity.normalize().ok()?;
        let key = normalized.dedup_key();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.dedup.get(&key).copied()
    }

    /// Find the main virtual session a Claude subagent belongs under: a row
    /// whose external_id is the subagent's session_id and which is not itself a
    /// subagent row. Active rows win over ended/lost ones, then the newest.
    pub fn find_parent_session(&self, external_id: &str) -> Option<AgentSessionId> {
        let needle = external_id.trim();
        if needle.is_empty() {
            return None;
        }
        let machine = self.store.machine();
        let mut candidates: Vec<&AgentSessionSummary> = machine
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agent_sessions.iter())
            .filter(|summary| {
                summary.external_sub_id.is_none()
                    && summary
                        .external_id
                        .as_deref()
                        .is_some_and(|id| id.trim() == needle)
            })
            .collect();
        candidates.sort_by_key(|summary| {
            (
                matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost),
                std::cmp::Reverse(summary.last_activity_at),
                summary.id,
            )
        });
        candidates.first().map(|summary| summary.id)
    }

    /// Apply a confirmed child hook plan. Identity merging and the reducer's
    /// idempotence are the same ones the control path uses, so a trace row and
    /// a hook report about one identity resolve to one summary.
    pub fn apply_hook_child(
        &self,
        child: &HookChildRoute,
        plan: &HookSessionPlan,
        host: &dyn Host,
    ) -> Result<(), AgentSessionError> {
        self.apply_hook_child_with_capabilities(child, plan, SessionCapabilities::default(), host)
    }

    pub fn apply_hook_child_with_capabilities(
        &self,
        child: &HookChildRoute,
        plan: &HookSessionPlan,
        capabilities: SessionCapabilities,
        host: &dyn Host,
    ) -> Result<(), AgentSessionError> {
        let identity = child
            .normalized_identity()
            .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
        let start_report = |title: Option<String>| AgentSessionReport::Start {
            id: None,
            identity: identity.clone(),
            title,
            cwd: child.cwd.clone(),
            project_root: None,
            group: None,
            workspace: None,
            resumable: false,
            capabilities: capabilities.clone(),
            reported_by: ReportedBy::Hook,
        };
        let existing = self.find_by_identity(&identity);
        match plan {
            HookSessionPlan::Ignore => Ok(()),
            HookSessionPlan::Start { title } => {
                self.report(start_report(title.clone()), host)?;
                Ok(())
            }
            HookSessionPlan::Events {
                events,
                create_if_missing,
            } => {
                let id = match existing {
                    Some(id) => Some(id),
                    None if *create_if_missing => {
                        Some(self.report(start_report(child.title.clone()), host)?.id)
                    }
                    None => None,
                };
                if let Some(id) = id {
                    for event in events {
                        self.report(
                            AgentSessionReport::Event {
                                id,
                                event: event.clone(),
                                reported_by: Some(ReportedBy::Hook),
                            },
                            host,
                        )?;
                    }
                }
                Ok(())
            }
            HookSessionPlan::End { outcome } => {
                if let Some(id) = existing {
                    self.report(
                        AgentSessionReport::End {
                            id,
                            outcome: *outcome,
                            message: None,
                            reported_by: Some(ReportedBy::Hook),
                        },
                        host,
                    )?;
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_resolve_locked(
        &self,
        inner: &mut Inner,
        host: &dyn Host,
        identity: AgentSessionIdentity,
        title: Option<String>,
        cwd: Option<String>,
        project_root: Option<String>,
        group: Option<SessionGroup>,
        workspace: Option<WorkspaceId>,
        resumable: bool,
        capabilities: SessionCapabilities,
        reported_by: ReportedBy,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let identity = identity
            .normalize()
            .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
        let key = identity.dedup_key();

        // Validate optional paths before touching anything.
        let cwd = validate_optional_path(cwd)?;
        let project_root = validate_optional_path(project_root)?;
        validate_group(&group)?;

        if let Some(existing_id) = inner.dedup.get(&key).copied()
            && let Some(mut summary) = self.store.agent_session(existing_id)
        {
            if matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost) {
                let changed_meta = merge_start_metadata(
                    &mut summary,
                    title.as_deref(),
                    cwd.as_deref(),
                    project_root.as_deref(),
                    group.as_ref(),
                    resumable,
                    &capabilities,
                );
                let _ = changed_meta;
                summary.phase = SessionPhase::Starting;
                summary.status = AgentStatus::Idle;
                summary.outcome = None;
                summary.ended_at = None;
                summary.lost_at = None;
                summary.waiting = None;
                summary.current = None;
                summary.started_at = None;
                summary.last_activity_at = now;
                summary.revision = summary.revision.saturating_add(1);
                let mut ring = Vec::new();
                append_agent_session_log_entry(&mut ring, now, AgentSessionEventKind::Start);
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
                    .map_err(|e| AgentSessionError::internal(e.to_string()))?;
                inner.rings.insert(existing_id, ring);
                notifications.push((existing_id, summary.revision));
                return Ok(AgentSessionReportAck {
                    id: existing_id,
                    revision: summary.revision,
                    created: false,
                    applied: true,
                });
            }

            let before = summary.clone();
            let _ = merge_start_metadata(
                &mut summary,
                title.as_deref(),
                cwd.as_deref(),
                project_root.as_deref(),
                group.as_ref(),
                resumable,
                &capabilities,
            );
            if summary != before {
                summary.last_activity_at = now;
                summary.revision = summary.revision.saturating_add(1);
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
                    .map_err(|e| AgentSessionError::internal(e.to_string()))?;
                notifications.push((existing_id, summary.revision));
                return Ok(AgentSessionReportAck {
                    id: existing_id,
                    revision: summary.revision,
                    created: false,
                    applied: true,
                });
            }
            return Ok(AgentSessionReportAck {
                id: existing_id,
                revision: summary.revision,
                created: false,
                applied: false,
            });
        }

        // Creating a new summary: validate parent/workspace/placement.
        let machine = self.store.machine();
        validate_parent_exists(&machine, identity.parent.as_ref())?;
        validate_parent_cycle(&machine, None, identity.parent.as_ref())?;
        let workspace = resolve_workspace(&machine, workspace, identity.parent.as_ref())?;
        let existing_ws = self
            .store
            .workspace(workspace)
            .map_err(|_| workspace_not_found(workspace))?;
        let (project_root, group) = resolve_placement(
            &existing_ws,
            &machine,
            host,
            identity.parent.as_ref(),
            cwd.as_deref(),
            project_root,
            group,
        )?;

        // Capacity counts all retained summaries; reclaim expired ended/lost
        // first, never evict active ones.
        self.sweep_locked(inner, now);
        let (workspace_retained, daemon_retained) = self
            .store
            .agent_session_counts(workspace)
            .map_err(|_| workspace_not_found(workspace))?;
        if workspace_retained >= crate::core::agent_session::MAX_AGENT_SESSIONS_PER_WORKSPACE {
            return Err(limit_exceeded(
                AgentSessionLimitScope::Workspace(workspace),
                crate::core::agent_session::MAX_AGENT_SESSIONS_PER_WORKSPACE,
            ));
        }
        if daemon_retained >= crate::core::agent_session::MAX_AGENT_SESSIONS_PER_DAEMON {
            return Err(limit_exceeded(
                AgentSessionLimitScope::Daemon,
                crate::core::agent_session::MAX_AGENT_SESSIONS_PER_DAEMON,
            ));
        }

        let id = AgentSessionId::new();
        let title = initial_agent_session_title(&identity.agent, title.as_deref());
        let summary = AgentSessionSummary {
            id,
            workspace,
            parent: identity.parent.clone(),
            agent: identity.agent.clone(),
            title,
            cwd,
            project_root,
            group,
            phase: SessionPhase::Starting,
            status: AgentStatus::Idle,
            outcome: None,
            current: None,
            waiting: None,
            created_at: now,
            started_at: None,
            last_activity_at: now,
            ended_at: None,
            lost_at: None,
            external_id: identity.external_id.clone(),
            external_sub_id: identity.external_sub_id.clone(),
            instance: identity.instance.clone(),
            resumable,
            capabilities,
            reported_by,
            revision: 1,
        };
        self.store
            .agent_session_upsert(workspace, summary.clone(), None)
            .map_err(|e| match AgentSessionLimitError::from_io(&e) {
                Some(limit) => limit_error(limit.scope.clone(), limit.limit),
                None => AgentSessionError::internal(e.to_string()),
            })?;
        let mut ring = Vec::new();
        append_agent_session_log_entry(&mut ring, now, AgentSessionEventKind::Start);
        inner.rings.insert(id, ring);
        inner.workspaces.insert(id, workspace);
        inner.dedup.insert(key, id);
        notifications.push((id, summary.revision));
        Ok(AgentSessionReportAck {
            id,
            revision: summary.revision,
            created: true,
            applied: true,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with_id_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        identity: AgentSessionIdentity,
        title: Option<String>,
        cwd: Option<String>,
        project_root: Option<String>,
        group: Option<SessionGroup>,
        resumable: bool,
        capabilities: SessionCapabilities,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let identity = identity
            .normalize()
            .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
        let cwd = validate_optional_path(cwd)?;
        let project_root = validate_optional_path(project_root)?;
        validate_group(&group)?;

        let effective_external_id = identity
            .external_id
            .clone()
            .or_else(|| summary.external_id.clone());
        let effective_external_sub_id = identity
            .external_sub_id
            .clone()
            .or_else(|| summary.external_sub_id.clone());
        let effective_instance = identity
            .instance
            .clone()
            .or_else(|| summary.instance.clone());
        let old_key = summary_dedup_key(&summary);
        let new_key: AgentSessionDedupKey = (
            summary.parent.clone(),
            summary.agent.clone(),
            effective_external_id.clone(),
            effective_external_sub_id.clone(),
            effective_instance.clone(),
        );
        if new_key != old_key
            && let Some(other) = inner.dedup.get(&new_key).copied()
            && other != id
        {
            return Err(AgentSessionError::invalid(
                "agent session identity collision",
            ));
        }

        let before = summary.clone();
        summary.external_id = effective_external_id;
        summary.external_sub_id = effective_external_sub_id;
        summary.instance = effective_instance;
        if let Some(title) = title.as_deref() {
            let title = normalize_title(title);
            if !title.is_empty() {
                summary.title = title;
            }
        }
        if let Some(cwd) = cwd {
            summary.cwd = Some(cwd);
        }
        if let Some(project_root) = project_root {
            summary.project_root = Some(project_root);
        }
        if let Some(group) = group {
            summary.group = Some(group);
        }
        summary.resumable = resumable;
        summary.capabilities = capabilities;

        if summary == before {
            return Ok(AgentSessionReportAck {
                id,
                revision: summary.revision,
                created: false,
                applied: false,
            });
        }
        summary.last_activity_at = now;
        summary.revision = summary.revision.saturating_add(1);
        if let Err(e) = self
            .store
            .agent_session_upsert(summary.workspace, summary.clone(), None)
        {
            return Err(match AgentSessionLimitError::from_io(&e) {
                Some(limit) => limit_error(limit.scope.clone(), limit.limit),
                None => AgentSessionError::internal(e.to_string()),
            });
        }
        if new_key != old_key {
            if inner.dedup.get(&old_key) == Some(&id) {
                inner.dedup.remove(&old_key);
            }
            inner.dedup.insert(new_key, id);
        }
        notifications.push((id, summary.revision));
        Ok(AgentSessionReportAck {
            id,
            revision: summary.revision,
            created: false,
            applied: true,
        })
    }

    fn event_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        event: AgentSessionEventKind,
        reported_by: Option<ReportedBy>,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let mut ring = inner.rings.remove(&id).unwrap_or_default();
        let result = summary.apply_event(&mut ring, &event, now, reported_by);
        if result.applied {
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                inner.rings.insert(id, ring);
                return Err(AgentSessionError::internal(e.to_string()));
            }
            reconcile_pending_for_summary_locked(inner, &summary);
            notifications.push((id, result.revision));
        }
        inner.rings.insert(id, ring);
        Ok(AgentSessionReportAck {
            id,
            revision: result.revision,
            created: false,
            applied: result.applied,
        })
    }

    fn end_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        outcome: SessionOutcome,
        message: Option<String>,
        reported_by: Option<ReportedBy>,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let mut ring = inner.rings.remove(&id).unwrap_or_default();
        let result =
            summary.apply_end_report(&mut ring, outcome, message.as_deref(), now, reported_by);
        if result.applied {
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                inner.rings.insert(id, ring);
                return Err(AgentSessionError::internal(e.to_string()));
            }
            cancel_pending_for_session_locked(inner, id);
            notifications.push((id, result.revision));
        }
        inner.rings.insert(id, ring);
        Ok(AgentSessionReportAck {
            id,
            revision: result.revision,
            created: false,
            applied: result.applied,
        })
    }

    pub fn log(
        &self,
        id: AgentSessionId,
        limit: Option<u32>,
    ) -> Result<AgentSessionLogReply, AgentSessionError> {
        if limit == Some(0) {
            return Err(AgentSessionError::invalid(
                "limit must be at least 1 and at most 200",
            ));
        }
        let now = (self.clock)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now);
        let Some(summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let retained = inner.rings.get(&id).cloned().unwrap_or_default();
        let max = MAX_AGENT_SESSION_LOG_ENTRIES;
        let limit = limit.map(|n| (n as usize).clamp(1, max)).unwrap_or(max);
        let truncated = retained.len() > limit;
        let entries = if truncated {
            retained[retained.len() - limit..].to_vec()
        } else {
            retained
        };
        Ok(AgentSessionLogReply {
            id,
            revision: summary.revision,
            entries,
            truncated,
        })
    }

    pub fn dismiss(&self, id: AgentSessionId) -> Result<(), AgentSessionError> {
        let now = (self.clock)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now);
        let Some(summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        match summary.phase {
            SessionPhase::Starting | SessionPhase::Running => {
                return Err(AgentSessionError::invalid(
                    "agent session is active; only ended or lost sessions can be dismissed",
                ));
            }
            SessionPhase::Ended | SessionPhase::Lost => {}
        }
        self.store.remove_agent_session(id, None).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AgentSessionError::not_found()
            } else {
                AgentSessionError::internal(e.to_string())
            }
        })?;
        self.forget_history(id);
        remove_session_state(&mut inner, id);
        Ok(())
    }

    /// Drop every ring and index entry belonging to a deleted workspace. The
    /// workspace deletion itself removes the summaries from the machine tree.
    pub fn forget_workspace(&self, workspace: WorkspaceId) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<AgentSessionId> = inner
            .workspaces
            .iter()
            .filter(|(_, ws)| **ws == workspace)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.forget_history(id);
            remove_session_state(&mut inner, id);
        }
    }

    pub fn decision_limits(&self) -> AgentDecisionLimits {
        self.decision_limits
    }

    pub fn pending_decision_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_decisions
            .len()
    }

    /// Resolve or drop pending decisions whose deadline passed or whose
    /// session is no longer waiting for that exact request.
    pub fn expire_pending_decisions_at(&self, now_ms: u64) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.pending_decisions.len();
        self.expire_pending_locked(&mut inner, now_ms);
        before.saturating_sub(inner.pending_decisions.len())
    }

    fn expire_pending_locked(&self, inner: &mut Inner, now_ms: u64) {
        if inner.pending_decisions.is_empty() {
            return;
        }
        let stale: Vec<String> = inner
            .pending_decisions
            .iter()
            .filter(|(_, pending)| {
                pending.expires_at_ms <= now_ms || !self.pending_matches_store(pending)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            if let Some(pending) = inner.pending_decisions.remove(&key) {
                log::debug!(
                    "agent decision {} expired or no longer matches its session",
                    pending.request_id
                );
                pending.slot.resolve(None);
            }
        }
    }

    fn pending_matches_store(&self, pending: &PendingDecision) -> bool {
        let Some(summary) = self.store.agent_session(pending.session_id) else {
            return false;
        };
        summary_waiting_matches(&summary, &pending.request_id, pending.kind)
    }

    /// Mark a virtual session as capable of returning decisions through its
    /// hook. Called only when a bridge actually sends a decision-wait report.
    fn ensure_decision_capability(&self, id: AgentSessionId) -> bool {
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let changed = {
            let _inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(mut summary) = self.store.agent_session(id) else {
                return false;
            };
            if summary.capabilities.decision_via_hook
                || !agent_supports_hook_decisions(&summary.agent)
            {
                return summary.capabilities.decision_via_hook;
            }
            summary.capabilities.decision_via_hook = true;
            summary.last_activity_at = now;
            summary.revision = summary.revision.saturating_add(1);
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                log::debug!("could not record decision capability for {id}: {e}");
                return false;
            }
            notifications.push((id, summary.revision));
            true
        };
        if changed {
            self.notify_activity(&notifications);
        }
        changed
    }

    /// Register a pending decision for one session. Returns `None` for an
    /// undeclared/unsupported agent, malformed or duplicate request id,
    /// mismatched waiting state, or any per-session/per-daemon limit. Callers
    /// treat `None` as fail-open.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_decision_wait(
        &self,
        session_id: AgentSessionId,
        request_id: &str,
        kind: WaitingKind,
        source_pane: u64,
        source_pid: u32,
        wait_ms: u64,
    ) -> Option<PendingDecisionWait> {
        if validate_decision_request_id(request_id).is_err() {
            return None;
        }
        if !matches!(kind, WaitingKind::Permission | WaitingKind::Question) {
            return None;
        }
        let now = (self.clock)();
        let effective_timeout = {
            let requested = if wait_ms == 0 {
                self.decision_limits.timeout_ms
            } else {
                wait_ms
            };
            requested
                .min(self.decision_limits.timeout_ms)
                .min(self.decision_limits.max_wait_ms)
                .max(1)
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_pending_locked(&mut inner, now);
        if inner.pending_decisions.contains_key(request_id) {
            log::debug!("duplicate agent decision request_id rejected");
            return None;
        }
        let summary = self.store.agent_session(session_id)?;
        if !matches!(
            summary.phase,
            SessionPhase::Starting | SessionPhase::Running
        ) || !summary.capabilities.decision_via_hook
            || !agent_supports_hook_decisions(&summary.agent)
            || !summary_waiting_matches(&summary, request_id, kind)
        {
            return None;
        }
        let per_session = inner
            .pending_decisions
            .values()
            .filter(|pending| pending.session_id == session_id)
            .count();
        if per_session >= self.decision_limits.max_per_session
            || inner.pending_decisions.len() >= self.decision_limits.max_per_daemon
        {
            log::debug!(
                "agent decision {} refused: pending limit reached",
                request_id
            );
            return None;
        }
        let slot = Arc::new(DecisionSlot::default());
        let pending = PendingDecision {
            session_id,
            request_id: request_id.to_string(),
            kind,
            source_pane,
            source_pid,
            created_at_ms: now,
            expires_at_ms: now.saturating_add(effective_timeout),
            slot: Arc::clone(&slot),
        };
        inner
            .pending_decisions
            .insert(request_id.to_string(), pending);
        Some(PendingDecisionWait {
            session_id,
            request_id: request_id.to_string(),
            timeout: Duration::from_millis(effective_timeout),
            slot,
        })
    }

    /// Register a pending decision carried by a hook report after its waiting
    /// event landed on `session_id`.
    pub fn begin_pending_decision_from_hook(
        &self,
        session_id: AgentSessionId,
        payload: &HookPayload,
        pane_id: u64,
        pid: u32,
    ) -> Option<PendingDecisionWait> {
        if !payload.decision_via_hook || !agent_supports_hook_decisions(&payload.agent_key) {
            return None;
        }
        let kind = match payload.event {
            HookEventName::PermissionRequest => WaitingKind::Permission,
            HookEventName::QuestionAsked => WaitingKind::Question,
            _ => return None,
        };
        let request_id = payload.request_id.as_deref()?;
        if validate_decision_request_id(request_id).is_err() {
            return None;
        }
        if !self.ensure_decision_capability(session_id) {
            return None;
        }
        self.begin_decision_wait(session_id, request_id, kind, pane_id, pid, 0)
    }

    /// A pane-routed hook (Claude/Codex main session) may still have an
    /// explicit/trace virtual row with the same external id. Apply the waiting
    /// event to that row and return a pending wait; the pane's own state is
    /// untouched here. No matching row means fail-open (`Ok(None)`).
    pub fn apply_pane_hook_decision(
        &self,
        pane_id: u64,
        payload: &HookPayload,
        pid: u32,
        host: &dyn Host,
    ) -> Result<Option<PendingDecisionWait>, AgentSessionError> {
        if !payload.decision_via_hook
            || !agent_supports_hook_decisions(&payload.agent_key)
            || !matches!(
                payload.event,
                HookEventName::PermissionRequest | HookEventName::QuestionAsked
            )
            || payload.request_id.is_none()
            || payload.agent_id.is_some()
            || payload.is_sidechain
        {
            return Ok(None);
        }
        let Some(session_id) = self.find_pane_virtual_session(pane_id, payload) else {
            return Ok(None);
        };
        if let HookSessionPlan::Events { events, .. } = plan_hook_session(payload) {
            for event in events {
                self.report(
                    AgentSessionReport::Event {
                        id: session_id,
                        event,
                        reported_by: Some(ReportedBy::Hook),
                    },
                    host,
                )?;
            }
        }
        Ok(self.begin_pending_decision_from_hook(session_id, payload, pane_id, pid))
    }

    fn find_pane_virtual_session(
        &self,
        pane_id: u64,
        payload: &HookPayload,
    ) -> Option<AgentSessionId> {
        let external = payload.session_id.as_deref()?.trim();
        if external.is_empty() {
            return None;
        }
        let agent = normalize_agent_key(&payload.agent_key);
        let machine = self.store.machine();
        let mut candidates: Vec<&AgentSessionSummary> = machine
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agent_sessions.iter())
            .filter(|summary| {
                summary.parent == Some(ParentRef::Pane { pane: pane_id })
                    && normalize_agent_key(&summary.agent) == agent
                    && summary.external_id.as_deref().map(str::trim) == Some(external)
                    && !matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost)
            })
            .collect();
        candidates.sort_by_key(|summary| (std::cmp::Reverse(summary.last_activity_at), summary.id));
        candidates.first().map(|summary| summary.id)
    }

    /// Apply one allow/deny reply. The pending entry is single-use; an expired,
    /// already resolved, or cross-session request is rejected without changing
    /// the summary. The waiting state is cleared only after the reply was
    /// persisted, and the activity notification lets every UI refresh from the
    /// authoritative summary rather than an optimistic local update.
    pub fn decide(
        &self,
        id: AgentSessionId,
        request_id: &str,
        decision: AgentSessionDecision,
    ) -> Result<AgentSessionDecisionAck, AgentSessionError> {
        validate_decision_request_id(request_id)
            .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let outcome = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.expire_pending_locked(&mut inner, now);
            let Some(pending) = inner.pending_decisions.get(request_id) else {
                return Err(AgentSessionError::NotFound(
                    "decision request is no longer pending".to_string(),
                ));
            };
            if pending.session_id != id {
                return Err(AgentSessionError::invalid(
                    "decision request belongs to another session",
                ));
            }
            let kind = pending.kind;
            let Some(mut summary) = self.store.agent_session(id) else {
                if let Some(pending) = inner.pending_decisions.remove(request_id) {
                    pending.slot.resolve(None);
                }
                return Err(AgentSessionError::not_found());
            };
            if !summary_waiting_matches(&summary, request_id, kind) {
                if let Some(pending) = inner.pending_decisions.remove(request_id) {
                    pending.slot.resolve(None);
                }
                return Err(AgentSessionError::NotFound(
                    "decision request is no longer pending".to_string(),
                ));
            }
            let pending = inner
                .pending_decisions
                .remove(request_id)
                .expect("checked present under the same lock");
            log::debug!(
                "agent decision {} for session {} (pane {} pid {}, created {}) resolved",
                request_id,
                id,
                pending.source_pane,
                pending.source_pid,
                pending.created_at_ms
            );
            summary.waiting = None;
            summary.status = AgentStatus::Working;
            summary.current = None;
            summary.last_activity_at = now;
            summary.revision = summary.revision.saturating_add(1);
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                inner
                    .pending_decisions
                    .insert(request_id.to_string(), pending);
                return Err(AgentSessionError::internal(e.to_string()));
            }
            pending.slot.resolve(Some(decision));
            notifications.push((id, summary.revision));
            AgentSessionDecisionAck {
                id,
                request_id: request_id.to_string(),
                revision: summary.revision,
            }
        };
        self.notify_activity(&notifications);
        Ok(outcome)
    }

    /// Wait for a pending decision. Returns `None` on timeout or cancellation;
    /// on timeout the request is removed before returning so a later decide
    /// cannot race the hook's fail-open fallback.
    pub fn await_decision(&self, wait: PendingDecisionWait) -> Option<AgentSessionDecision> {
        let decision = wait.slot.wait(wait.timeout);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .pending_decisions
            .get(&wait.request_id)
            .is_some_and(|pending| Arc::ptr_eq(&pending.slot, &wait.slot))
            && let Some(pending) = inner.pending_decisions.remove(&wait.request_id)
        {
            pending.slot.resolve(None);
        }
        decision
    }

    pub fn cancel_all_pending_decisions(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pending = std::mem::take(&mut inner.pending_decisions);
        for (_, pending) in pending {
            pending.slot.resolve(None);
        }
    }

    fn persist_history_locked(&self, inner: &Inner, id: AgentSessionId) {
        let Some(history) = self.history.as_ref() else {
            return;
        };
        let Some(entries) = inner.rings.get(&id) else {
            return;
        };
        if let Err(e) = history.write_session(id, entries) {
            log::warn!("could not write local history for agent session {id}: {e}");
        }
    }

    fn forget_history(&self, id: AgentSessionId) {
        if let Some(history) = self.history.as_ref() {
            history.remove_session(id);
        }
    }

    fn sweep_history(&self, now_ms: u64) {
        let Some(history) = self.history.as_ref() else {
            return;
        };
        let machine = self.store.machine();
        let mut states = HashMap::new();
        for ws in &machine.workspaces {
            for summary in &ws.agent_sessions {
                let state = match summary.phase {
                    SessionPhase::Ended => AgentSessionHistoryState::Terminal {
                        since_ms: summary.ended_at.unwrap_or(summary.last_activity_at),
                    },
                    SessionPhase::Lost => AgentSessionHistoryState::Terminal {
                        since_ms: summary.lost_at.unwrap_or(summary.last_activity_at),
                    },
                    SessionPhase::Starting | SessionPhase::Running => {
                        AgentSessionHistoryState::Active
                    }
                };
                states.insert(summary.id, state);
            }
        }
        history.sweep(&states, now_ms);
    }

    /// Start the 30-second background sweep. The thread ends once the registry
    /// is dropped.
    pub fn spawn_background_sweeper(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("tty7-agent-session-sweep".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(AGENT_SESSION_SWEEP_INTERVAL);
                    let Some(registry) = weak.upgrade() else {
                        return;
                    };
                    let removed = registry.sweep_expired();
                    if !removed.is_empty() {
                        log::debug!("expired {} virtual agent session(s)", removed.len());
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("could not start the virtual agent session sweep: {e}");
        }
    }
}

fn remove_session_state(inner: &mut Inner, id: AgentSessionId) {
    cancel_pending_for_session_locked(inner, id);
    inner.rings.remove(&id);
    inner.workspaces.remove(&id);
    inner.dedup.retain(|_, value| *value != id);
}

fn summary_waiting_matches(
    summary: &AgentSessionSummary,
    request_id: &str,
    kind: WaitingKind,
) -> bool {
    matches!(
        summary.phase,
        SessionPhase::Starting | SessionPhase::Running
    ) && summary.status == AgentStatus::Waiting
        && summary.waiting.as_ref().is_some_and(|waiting| {
            waiting.kind == kind && waiting.request_id.as_deref() == Some(request_id)
        })
}

fn cancel_pending_for_session_locked(inner: &mut Inner, id: AgentSessionId) {
    let keys: Vec<String> = inner
        .pending_decisions
        .iter()
        .filter(|(_, pending)| pending.session_id == id)
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        if let Some(pending) = inner.pending_decisions.remove(&key) {
            pending.slot.resolve(None);
        }
    }
}

fn reconcile_pending_for_summary_locked(inner: &mut Inner, summary: &AgentSessionSummary) {
    let keys: Vec<String> = inner
        .pending_decisions
        .iter()
        .filter(|(_, pending)| {
            pending.session_id == summary.id
                && !summary_waiting_matches(summary, &pending.request_id, pending.kind)
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        if let Some(pending) = inner.pending_decisions.remove(&key) {
            pending.slot.resolve(None);
        }
    }
}

fn summary_dedup_key(summary: &AgentSessionSummary) -> AgentSessionDedupKey {
    let identity = AgentSessionIdentity {
        parent: summary.parent.clone(),
        agent: summary.agent.clone(),
        external_id: summary.external_id.clone(),
        external_sub_id: summary.external_sub_id.clone(),
        instance: summary.instance.clone(),
    };
    match identity.normalize() {
        Ok(identity) => identity.dedup_key(),
        Err(_) => (
            summary.parent.clone(),
            summary.agent.clone(),
            summary.external_id.clone(),
            summary.external_sub_id.clone(),
            summary.instance.clone(),
        ),
    }
}

fn expired_at(summary: &AgentSessionSummary, ttl_ms: u64, now_ms: u64) -> bool {
    let Some(since) = (match summary.phase {
        SessionPhase::Ended => summary.ended_at,
        SessionPhase::Lost => summary.lost_at,
        SessionPhase::Starting | SessionPhase::Running => None,
    }) else {
        return false;
    };
    now_ms >= since.saturating_add(ttl_ms)
}

fn workspace_not_found(workspace: WorkspaceId) -> AgentSessionError {
    AgentSessionError::NotFound(format!("no workspace {workspace} on this machine"))
}

fn limit_error(scope: AgentSessionLimitScope, limit: usize) -> AgentSessionError {
    let err = AgentSessionLimitError { scope, limit };
    AgentSessionError::LimitExceeded {
        message: err.to_string(),
    }
}

fn limit_exceeded(scope: AgentSessionLimitScope, limit: usize) -> AgentSessionError {
    limit_error(scope, limit)
}

fn validate_optional_path(path: Option<String>) -> Result<Option<String>, AgentSessionError> {
    let Some(path) = path else {
        return Ok(None);
    };
    if path.trim().is_empty() {
        return Ok(None);
    }
    validate_agent_session_path(&path)
        .map(Some)
        .map_err(|e| AgentSessionError::invalid(e.to_string()))
}

fn validate_group(group: &Option<SessionGroup>) -> Result<(), AgentSessionError> {
    if let Some(group) = group {
        match group {
            SessionGroup::Pinned { .. } => {}
            SessionGroup::Repo { root } => {
                validate_agent_session_path(root)
                    .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
            }
            SessionGroup::SshHost { host } => {
                if host.len() > crate::core::agent_session::MAX_AGENT_SESSION_PATH_BYTES {
                    return Err(AgentSessionError::invalid(format!(
                        "host exceeds {} bytes",
                        crate::core::agent_session::MAX_AGENT_SESSION_PATH_BYTES
                    )));
                }
            }
        }
    }
    Ok(())
}

fn validate_parent_exists(
    machine: &Machine,
    parent: Option<&ParentRef>,
) -> Result<(), AgentSessionError> {
    if let Some(ParentRef::Session { id }) = parent
        && machine.agent_session(*id).is_none()
    {
        return Err(AgentSessionError::not_found());
    }
    Ok(())
}

fn validate_parent_cycle(
    machine: &Machine,
    child: Option<AgentSessionId>,
    parent: Option<&ParentRef>,
) -> Result<(), AgentSessionError> {
    let Some(ParentRef::Session { mut id }) = parent.cloned() else {
        return Ok(());
    };
    let mut seen = HashSet::new();
    loop {
        if child == Some(id) || !seen.insert(id) {
            return Err(AgentSessionError::invalid("agent session parent cycle"));
        }
        let Some(summary) = machine.agent_session(id) else {
            return Ok(());
        };
        match summary.parent.clone() {
            Some(ParentRef::Session { id: next }) => id = next,
            _ => return Ok(()),
        }
    }
}

fn resolve_workspace(
    machine: &Machine,
    explicit: Option<WorkspaceId>,
    parent: Option<&ParentRef>,
) -> Result<WorkspaceId, AgentSessionError> {
    if let Some(workspace) = explicit {
        return Ok(workspace);
    }
    match parent {
        Some(ParentRef::Pane { pane }) => machine
            .workspaces
            .iter()
            .find(|ws| ws.tabs.iter().any(|tab| tab.root.contains(*pane)))
            .map(|ws| ws.id)
            .ok_or_else(|| AgentSessionError::invalid("workspace required")),
        Some(ParentRef::Session { id }) => machine
            .agent_session(*id)
            .map(|summary| summary.workspace)
            .ok_or_else(AgentSessionError::not_found),
        None => Err(AgentSessionError::invalid("workspace required")),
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
            let group = pinned.or(auto_group);
            (project, group)
        }
        Some(ParentRef::Session { id }) => machine
            .agent_session(*id)
            .map(|summary| (summary.project_root.clone(), summary.group.clone()))
            .unwrap_or((None, None)),
        None => (None, None),
    }
}

fn resolve_placement(
    workspace: &Workspace,
    machine: &Machine,
    host: &dyn Host,
    parent: Option<&ParentRef>,
    cwd: Option<&str>,
    explicit_project: Option<String>,
    explicit_group: Option<SessionGroup>,
) -> Result<(Option<String>, Option<SessionGroup>), AgentSessionError> {
    let cwd_repo_root = match cwd {
        Some(cwd) if !cwd.is_empty() => {
            match crate::core::git::probe_repo(host, std::path::Path::new(cwd)) {
                crate::core::git::RepoProbe::Repo(snapshot) => {
                    let root = snapshot.home.to_string_lossy().into_owned();
                    validate_agent_session_path(&root)
                        .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
                    Some(root)
                }
                crate::core::git::RepoProbe::NotARepo | crate::core::git::RepoProbe::Failed => None,
            }
        }
        _ => None,
    };
    let explicit_project_present = explicit_project.is_some();
    let has_explicit_or_repo_project = explicit_project_present || cwd_repo_root.is_some();

    let (parent_project, parent_group) = if has_explicit_or_repo_project {
        (None, None)
    } else {
        parent_fallback(workspace, machine, parent)
    };
    let project_root = explicit_project.or(cwd_repo_root).or(parent_project);

    let group = if let Some(group) = explicit_group {
        Some(group)
    } else if has_explicit_or_repo_project {
        if let Some(id) = pinned_folder_for(
            &workspace.groups.pinned,
            cwd.map(std::path::Path::new),
            project_root.as_deref().map(std::path::Path::new),
        ) {
            Some(SessionGroup::Pinned { id })
        } else {
            project_root.clone().map(|root| SessionGroup::Repo { root })
        }
    } else {
        parent_group
    };

    Ok((project_root, group))
}

#[allow(clippy::too_many_arguments)]
fn merge_start_metadata(
    summary: &mut AgentSessionSummary,
    title: Option<&str>,
    cwd: Option<&str>,
    project_root: Option<&str>,
    group: Option<&SessionGroup>,
    resumable: bool,
    capabilities: &SessionCapabilities,
) -> bool {
    let before = summary.clone();
    if let Some(title) = title {
        let title = normalize_title(title);
        if !title.is_empty() {
            summary.title = title;
        }
    }
    if let Some(cwd) = cwd {
        summary.cwd = Some(cwd.to_string());
    }
    if let Some(project_root) = project_root {
        summary.project_root = Some(project_root.to_string());
    }
    if let Some(group) = group {
        summary.group = Some(group.clone());
    }
    if resumable {
        summary.resumable = true;
    }
    summary.capabilities.decision_via_hook |= capabilities.decision_via_hook;
    summary.capabilities.input_channel |= capabilities.input_channel;
    summary != &before
}

/// Whether this request is one of the feature-gated virtual agent-session
/// requests.
pub fn is_agent_session_request(request: &crate::daemon::control::ControlRequest) -> bool {
    matches!(
        request,
        crate::daemon::control::ControlRequest::AgentSessionReport { .. }
            | crate::daemon::control::ControlRequest::AgentSessionLog { .. }
            | crate::daemon::control::ControlRequest::AgentSessionDismiss { .. }
            | crate::daemon::control::ControlRequest::AgentSessionDecision { .. }
    )
}

pub fn is_agent_session_decision_request(request: &crate::daemon::control::ControlRequest) -> bool {
    matches!(
        request,
        crate::daemon::control::ControlRequest::AgentSessionDecision { .. }
    )
}

/// Whether a layout delta is one of the new feature-gated virtual-session
/// variants.
pub fn is_agent_session_delta(delta: &crate::core::machine::LayoutDelta) -> bool {
    matches!(
        delta,
        crate::core::machine::LayoutDelta::AgentSessionChanged { .. }
            | crate::core::machine::LayoutDelta::AgentSessionRemoved { .. }
    )
}

/// The feature a connection must declare to receive virtual-session wire
/// variants.
pub fn feature_name() -> &'static str {
    feature::AGENT_SESSIONS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::{ActivityPhase, SessionGroup, SessionOutcome, WaitingKind};
    use crate::core::cli_agent::CLIAgent;
    use crate::core::group_key::{PinnedGroup, WorkspaceGroups};
    use crate::core::machine::{AgentFacts, LayoutDelta, PaneSeed};
    use crate::host::local::LocalHost;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn store_at(dir: &tempfile::TempDir) -> Arc<MachineStore> {
        MachineStore::open(dir.path().join("machine.json"))
    }

    fn workspace(store: &Arc<MachineStore>, name: &str) -> Workspace {
        store
            .workspace_create(None, Some(name.to_string()), None)
            .unwrap()
    }

    fn identity(
        agent: &str,
        external: Option<&str>,
        instance: Option<&str>,
    ) -> AgentSessionIdentity {
        AgentSessionIdentity {
            parent: None,
            agent: agent.to_string(),
            external_id: external.map(str::to_string),
            external_sub_id: None,
            instance: instance.map(str::to_string),
        }
    }

    fn start_report(
        identity: AgentSessionIdentity,
        workspace: Option<WorkspaceId>,
    ) -> AgentSessionReport {
        AgentSessionReport::Start {
            id: None,
            identity,
            title: None,
            cwd: None,
            project_root: None,
            group: None,
            workspace,
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
        }
    }

    fn make_registry(
        store: Arc<MachineStore>,
        ttl: u64,
        clock: Arc<AtomicU64>,
    ) -> Arc<AgentSessionRegistry> {
        AgentSessionRegistry::with_clock(store, ttl, move || clock.load(Ordering::SeqCst))
    }

    fn event(
        registry: &AgentSessionRegistry,
        id: AgentSessionId,
        event: AgentSessionEventKind,
    ) -> AgentSessionReportAck {
        let host = LocalHost::shared();
        registry
            .report(
                AgentSessionReport::Event {
                    id,
                    event,
                    reported_by: None,
                },
                &*host,
            )
            .unwrap()
    }

    fn end(
        registry: &AgentSessionRegistry,
        id: AgentSessionId,
        outcome: SessionOutcome,
        message: Option<&str>,
    ) -> AgentSessionReportAck {
        let host = LocalHost::shared();
        registry
            .report(
                AgentSessionReport::End {
                    id,
                    outcome,
                    message: message.map(str::to_string),
                    reported_by: None,
                },
                &*host,
            )
            .unwrap()
    }

    #[test]
    fn identity_dedup_merge_id_update_and_reattach() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(1_000));
        let registry = make_registry(Arc::clone(&store), 60, Arc::clone(&clock));
        let host = LocalHost::shared();
        let activities = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&activities);
        let _sub = registry.subscribe_activity(move |id, rev| {
            heard.lock().unwrap().push((id, rev));
        });

        let ack = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity(" Claude ", Some("  ext  "), None),
                    title: Some("  first  ".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Trace,
                },
                &*host,
            )
            .unwrap();
        assert!(ack.created && ack.applied && ack.revision == 1);
        let id = ack.id;
        let first = store.agent_session(id).unwrap();
        assert_eq!(first.agent, "claude");
        assert_eq!(first.external_id.as_deref(), Some("ext"));
        assert_eq!(first.title, "first");
        assert_eq!(first.reported_by, ReportedBy::Trace);
        assert_eq!(first.phase, SessionPhase::Starting);
        assert_eq!(first.status, AgentStatus::Idle);

        // Identical repeat merges without bumping revision or notifying.
        let same = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("claude", Some("ext"), None),
                    title: Some("first".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        assert_eq!(same.id, id);
        assert!(!same.created && !same.applied && same.revision == 1);
        assert_eq!(activities.lock().unwrap().len(), 1);
        assert_eq!(
            store.agent_session(id).unwrap().reported_by,
            ReportedBy::Trace
        );

        // Non-empty metadata merges on the active row.
        let merged = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("claude", Some("ext"), None),
                    title: Some("second".into()),
                    cwd: Some("/tmp/project".into()),
                    project_root: Some("/tmp/project".into()),
                    group: Some(SessionGroup::Repo {
                        root: "/tmp/project".into(),
                    }),
                    workspace: Some(ws.id),
                    resumable: true,
                    capabilities: SessionCapabilities {
                        decision_via_hook: false,
                        input_channel: true,
                    },
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        assert!(merged.applied && !merged.created && merged.revision == 2);
        let merged_summary = store.agent_session(id).unwrap();
        assert_eq!(merged_summary.title, "second");
        assert_eq!(merged_summary.cwd.as_deref(), Some("/tmp/project"));
        assert_eq!(merged_summary.project_root.as_deref(), Some("/tmp/project"));
        assert!(merged_summary.resumable);
        assert!(merged_summary.capabilities.input_channel);
        assert_eq!(merged_summary.reported_by, ReportedBy::Trace);

        // Different instance never merges.
        let other = registry
            .report(
                start_report(identity("claude", Some("ext"), Some("i-1")), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert!(other.created);
        assert_ne!(other.id, id);

        // Explicit-id update changes metadata and rekeys the dedup index.
        let updated = registry
            .report(
                AgentSessionReport::Start {
                    id: Some(other.id),
                    identity: identity("claude", Some("ext-new"), Some("i-1")),
                    title: Some("renamed".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: true,
                    capabilities: SessionCapabilities {
                        decision_via_hook: true,
                        input_channel: false,
                    },
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        assert!(!updated.created && updated.applied);
        let second = store.agent_session(other.id).unwrap();
        assert_eq!(second.external_id.as_deref(), Some("ext-new"));
        assert_eq!(second.title, "renamed");
        // Old key is no longer indexed; re-starting it makes a fresh row.
        let fresh = registry
            .report(
                start_report(identity("claude", Some("ext"), Some("i-1")), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert!(fresh.created);
        assert_ne!(fresh.id, other.id);
        // New key resolves back to the updated row.
        let again = registry
            .report(
                start_report(
                    identity("claude", Some("ext-new"), Some("i-1")),
                    Some(ws.id),
                ),
                &*host,
            )
            .unwrap();
        assert_eq!(again.id, other.id);
        assert!(!again.created && !again.applied);

        // Event -> End -> reattach via matching Start.
        event(
            &registry,
            id,
            AgentSessionEventKind::Prompt {
                text: "do work".into(),
            },
        );
        let ended = end(&registry, id, SessionOutcome::Succeeded, Some("boom"));
        assert!(ended.applied && !ended.created);
        let ended_summary = store.agent_session(id).unwrap();
        assert_eq!(ended_summary.phase, SessionPhase::Ended);
        assert_eq!(ended_summary.status, AgentStatus::Done);
        assert_eq!(ended_summary.outcome, Some(SessionOutcome::Succeeded));
        assert_eq!(ended_summary.ended_at, Some(1_000));
        let ended_revision = ended_summary.revision;
        let log_after_end = registry.log(id, None).unwrap();
        assert!(log_after_end.entries.iter().any(|e| matches!(
            e.event,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Succeeded
            }
        )));
        assert!(
            log_after_end
                .entries
                .iter()
                .any(|e| matches!(e.event, AgentSessionEventKind::Error { .. }))
        );

        let reattached = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("claude", Some("ext"), None),
                    title: Some("again".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        assert_eq!(reattached.id, id);
        assert!(!reattached.created && reattached.applied);
        assert_eq!(reattached.revision, ended_revision + 1);
        let resumed = store.agent_session(id).unwrap();
        assert_eq!(resumed.phase, SessionPhase::Starting);
        assert_eq!(resumed.status, AgentStatus::Idle);
        assert_eq!(resumed.outcome, None);
        assert_eq!(resumed.ended_at, None);
        assert_eq!(resumed.lost_at, None);
        assert_eq!(resumed.started_at, None);
        assert_eq!(resumed.title, "again");
        let fresh_log = registry.log(id, None).unwrap();
        assert_eq!(fresh_log.entries.len(), 1);
        assert_eq!(fresh_log.entries[0].seq, 1);
        assert!(matches!(
            fresh_log.entries[0].event,
            AgentSessionEventKind::Start
        ));

        // Unknown ids are not_found for every new operation.
        let unknown = AgentSessionId::new();
        assert_eq!(
            registry
                .report(
                    AgentSessionReport::Event {
                        id: unknown,
                        event: AgentSessionEventKind::Prompt { text: "x".into() },
                        reported_by: None,
                    },
                    &*host,
                )
                .unwrap_err(),
            AgentSessionError::NotFound("no such agent session".into())
        );
        assert_eq!(
            registry
                .report(
                    AgentSessionReport::End {
                        id: unknown,
                        outcome: SessionOutcome::Unknown,
                        message: None,
                        reported_by: None,
                    },
                    &*host,
                )
                .unwrap_err(),
            AgentSessionError::NotFound("no such agent session".into())
        );
        assert!(matches!(
            registry.log(unknown, None).unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        assert!(matches!(
            registry.dismiss(unknown).unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        assert!(matches!(
            registry
                .report(
                    AgentSessionReport::Start {
                        id: Some(unknown),
                        identity: identity("pi", None, None),
                        title: None,
                        cwd: None,
                        project_root: None,
                        group: None,
                        workspace: None,
                        resumable: false,
                        capabilities: SessionCapabilities::default(),
                        reported_by: ReportedBy::Explicit,
                    },
                    &*host,
                )
                .unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        let _ = &host;
    }

    #[test]
    fn concurrent_starts_create_one_row_and_identity_collision_is_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(50));
        let registry = make_registry(Arc::clone(&store), 60, clock);
        let host = LocalHost::shared();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let registry = Arc::clone(&registry);
            let host = Arc::clone(&host);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                registry
                    .report(
                        AgentSessionReport::Start {
                            id: None,
                            identity: identity("Claude-Code", Some(" same "), None),
                            title: Some("shared".into()),
                            cwd: None,
                            project_root: None,
                            group: None,
                            workspace: Some(ws.id),
                            resumable: false,
                            capabilities: SessionCapabilities::default(),
                            reported_by: ReportedBy::Explicit,
                        },
                        &*host,
                    )
                    .unwrap()
            }));
        }
        let acks: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let created = acks.iter().filter(|a| a.created).count();
        assert_eq!(created, 1, "one concurrent start creates the row: {acks:?}");
        let id = acks[0].id;
        assert!(acks.iter().all(|a| a.id == id));
        assert_eq!(store.agent_session_count(), 1);

        // Two distinct instances stay separate.
        let a = registry
            .report(
                start_report(identity("pi", Some("x"), Some("a")), Some(ws.id)),
                &*host,
            )
            .unwrap();
        let b = registry
            .report(
                start_report(identity("pi", Some("x"), Some("b")), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert!(a.created && b.created && a.id != b.id);

        // Re-keying onto another retained row's normalized key is refused and
        // leaves both summaries and the old index entry intact.
        let collision = registry
            .report(
                AgentSessionReport::Start {
                    id: Some(b.id),
                    identity: identity("pi", Some("x"), Some("a")),
                    title: None,
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap_err();
        assert_eq!(
            collision,
            AgentSessionError::InvalidInput("agent session identity collision".into())
        );
        assert_eq!(
            store.agent_session(b.id).unwrap().instance.as_deref(),
            Some("b")
        );
        let b_again = registry
            .report(
                start_report(identity("pi", Some("x"), Some("b")), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert_eq!(b_again.id, b.id);
        assert!(!b_again.created);
    }

    #[test]
    fn placement_inherits_parent_tab_and_session_and_isolates_parent_pane() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        let plain = root.join("plain");
        let pinned_folder = root.join("repo");
        let explicit_project = root.join("explicit");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&pinned_folder).unwrap();
        std::fs::create_dir_all(&explicit_project).unwrap();

        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let pinned = PinnedGroup::folder(&pinned_folder);
        let pinned_id = pinned.id;
        let nested_folder = pinned_folder.join("nested");
        std::fs::create_dir_all(&nested_folder).unwrap();
        let nested_pinned = PinnedGroup::folder(&nested_folder);
        let nested_pinned_id = nested_pinned.id;
        store
            .workspace_set_groups(
                ws.id,
                WorkspaceGroups {
                    pinned: vec![pinned, nested_pinned],
                    ..WorkspaceGroups::default()
                },
                None,
            )
            .unwrap();
        let pane_facts = AgentFacts {
            agent: CLIAgent::Claude,
            session_id: Some("pane-session".into()),
            launch_argv: Some(vec!["claude".into()]),
            status: Some(AgentStatus::Working),
        };
        let mut seed = PaneSeed::bare(42);
        seed.cwd = Some(plain.to_string_lossy().into_owned());
        seed.agent = Some(pane_facts.clone());
        let tab = store.tab_create(ws.id, None, seed, None, None).unwrap();
        store
            .tab_set_group(ws.id, tab.id, Some(pinned_id), None, None)
            .unwrap();
        let before_tabs = store.workspace(ws.id).unwrap().tabs;
        let before_pane = store.pane(42).unwrap();
        let before_panes = store.machine().panes;

        let clock = Arc::new(AtomicU64::new(100));
        let registry = make_registry(Arc::clone(&store), 60, clock);
        let host = LocalHost::shared();

        let child = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: AgentSessionIdentity {
                        parent: Some(ParentRef::Pane { pane: 42 }),
                        ..identity("pi", Some("child"), None)
                    },
                    title: None,
                    cwd: Some(plain.to_string_lossy().into_owned()),
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        let child_summary = store.agent_session(child.id).unwrap();
        assert_eq!(child_summary.workspace, ws.id);
        assert_eq!(child_summary.parent, Some(ParentRef::Pane { pane: 42 }));
        assert_eq!(
            child_summary.project_root.as_deref(),
            Some(pinned_folder.to_string_lossy().as_ref())
        );
        assert_eq!(
            child_summary.group,
            Some(SessionGroup::Pinned { id: pinned_id })
        );

        // A session child inherits workspace/project/group from its parent.
        let grandchild = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: AgentSessionIdentity {
                        parent: Some(ParentRef::Session { id: child.id }),
                        ..identity("pi", Some("grandchild"), None)
                    },
                    title: None,
                    cwd: Some(plain.to_string_lossy().into_owned()),
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        let grand_summary = store.agent_session(grandchild.id).unwrap();
        assert_eq!(grand_summary.workspace, ws.id);
        assert_eq!(grand_summary.project_root, child_summary.project_root);
        assert_eq!(grand_summary.group, child_summary.group);

        // Explicit project wins and does not inherit the parent's pinned group;
        // since the explicit project is outside the pinned folder it becomes a
        // Repo group.
        let explicit = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: AgentSessionIdentity {
                        parent: Some(ParentRef::Pane { pane: 42 }),
                        ..identity("pi", Some("explicit"), None)
                    },
                    title: None,
                    cwd: Some(plain.to_string_lossy().into_owned()),
                    project_root: Some(explicit_project.to_string_lossy().into_owned()),
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        let explicit_summary = store.agent_session(explicit.id).unwrap();
        assert_eq!(
            explicit_summary.project_root.as_deref(),
            Some(explicit_project.to_string_lossy().as_ref())
        );
        assert_eq!(
            explicit_summary.group,
            Some(SessionGroup::Repo {
                root: explicit_project.to_string_lossy().into_owned()
            })
        );

        // An explicit project equal to a pinned folder resolves Pinned via
        // pinned_folder_for, deepest matching folder wins.
        let nested = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("pi", Some("nested"), None),
                    title: None,
                    cwd: None,
                    project_root: Some(nested_folder.to_string_lossy().into_owned()),
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        let nested_summary = store.agent_session(nested.id).unwrap();
        assert_eq!(
            nested_summary.group,
            Some(SessionGroup::Pinned {
                id: nested_pinned_id
            })
        );
        // A neutral cwd is never guessed as a project, so a root session with
        // no explicit project lands in Ungrouped even when the directory sits
        // inside a pinned folder.
        let cwd_inside = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("pi", Some("cwd-inside"), None),
                    title: None,
                    cwd: Some(nested_folder.to_string_lossy().into_owned()),
                    project_root: None,
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        let neutral = store.agent_session(cwd_inside.id).unwrap();
        assert_eq!(neutral.project_root, None);
        assert_eq!(neutral.group, None);

        // A real repository cwd resolves its project root and Repo group.
        let repo_cwd = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        if matches!(
            crate::core::git::probe_repo(&*host, repo_cwd),
            crate::core::git::RepoProbe::Repo(_)
        ) {
            let repo_session = registry
                .report(
                    AgentSessionReport::Start {
                        id: None,
                        identity: identity("pi", Some("repo"), None),
                        title: None,
                        cwd: Some(repo_cwd.to_string_lossy().into_owned()),
                        project_root: None,
                        group: None,
                        workspace: Some(ws.id),
                        resumable: false,
                        capabilities: SessionCapabilities::default(),
                        reported_by: ReportedBy::Explicit,
                    },
                    &*host,
                )
                .unwrap();
            let repo_summary = store.agent_session(repo_session.id).unwrap();
            let project = repo_summary.project_root.clone().expect("cwd repo attrib");
            assert_eq!(
                repo_summary.group,
                Some(SessionGroup::Repo { root: project })
            );
        }

        // Root with no workspace is invalid; explicit unknown workspace is not_found.
        assert_eq!(
            registry
                .report(
                    start_report(identity("pi", Some("root"), None), None),
                    &*host
                )
                .unwrap_err(),
            AgentSessionError::InvalidInput("workspace required".into())
        );
        let missing = WorkspaceId::new();
        assert!(matches!(
            registry
                .report(
                    start_report(identity("pi", Some("missing"), None), Some(missing)),
                    &*host
                )
                .unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        // Unknown session parent is not_found.
        assert!(matches!(
            registry
                .report(
                    AgentSessionReport::Start {
                        id: None,
                        identity: AgentSessionIdentity {
                            parent: Some(ParentRef::Session {
                                id: AgentSessionId::new()
                            }),
                            ..identity("pi", Some("orphan"), None)
                        },
                        title: None,
                        cwd: None,
                        project_root: None,
                        group: None,
                        workspace: Some(ws.id),
                        resumable: false,
                        capabilities: SessionCapabilities::default(),
                        reported_by: ReportedBy::Explicit,
                    },
                    &*host,
                )
                .unwrap_err(),
            AgentSessionError::NotFound(_)
        ));

        // Parent pane isolation: no tabs/panes created and the pane's agent
        // facts are byte-for-byte the same.
        assert_eq!(store.workspace(ws.id).unwrap().tabs, before_tabs);
        assert_eq!(store.machine().panes, before_panes);
        assert_eq!(store.pane(42).unwrap(), before_pane);
        assert_eq!(store.pane(42).unwrap().agent, Some(pane_facts));
    }

    #[test]
    fn ttl_clamp_boundary_and_expiry_only_for_ended_and_lost() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(0));
        let registry = make_registry(Arc::clone(&store), 1, Arc::clone(&clock));
        assert_eq!(registry.ttl_secs(), 60, "config clamps up to 60 seconds");
        let host = LocalHost::shared();

        let ended = registry
            .report(
                start_report(identity("pi", Some("ended"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        end(&registry, ended.id, SessionOutcome::Succeeded, None);
        let active = registry
            .report(
                start_report(identity("pi", Some("active"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(
            &registry,
            active.id,
            AgentSessionEventKind::Prompt {
                text: "work".into(),
            },
        );
        let lost = registry
            .report(
                start_report(identity("pi", Some("lost"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        let mut lost_summary = store.agent_session(lost.id).unwrap();
        lost_summary.phase = SessionPhase::Lost;
        lost_summary.status = AgentStatus::Idle;
        lost_summary.lost_at = Some(0);
        lost_summary.revision += 1;
        store
            .agent_session_upsert(ws.id, lost_summary, None)
            .unwrap();

        clock.store(59_999, Ordering::SeqCst);
        assert!(registry.sweep_expired().is_empty());
        assert!(store.agent_session(ended.id).is_some());
        assert!(store.agent_session(lost.id).is_some());
        assert!(store.agent_session(active.id).is_some());

        clock.store(60_000, Ordering::SeqCst);
        let removed = registry.sweep_expired();
        assert_eq!(removed.len(), 2, "{removed:?}");
        assert!(removed.contains(&ended.id));
        assert!(removed.contains(&lost.id));
        assert!(store.agent_session(ended.id).is_none());
        assert!(store.agent_session(lost.id).is_none());
        assert!(registry.log(ended.id, None).is_err());
        assert!(registry.log(lost.id, None).is_err());
        assert!(store.agent_session(active.id).is_some());

        // Active sessions never expire even long after TTL, and dismiss is
        // rejected with the exact message.
        clock.store(60_000 * 10_000, Ordering::SeqCst);
        assert!(registry.sweep_expired().is_empty());
        assert!(store.agent_session(active.id).is_some());
        assert_eq!(
            registry.dismiss(active.id).unwrap_err(),
            AgentSessionError::InvalidInput(
                "agent session is active; only ended or lost sessions can be dismissed".into()
            )
        );
        assert!(registry.log(active.id, None).is_ok());
    }

    #[test]
    fn capacity_reclaims_expired_then_rejects_workspace_and_daemon_caps_without_evicting_active() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(10_000));
        let registry = make_registry(Arc::clone(&store), 60, Arc::clone(&clock));
        let host = LocalHost::shared();

        for n in 0..crate::core::agent_session::MAX_AGENT_SESSIONS_PER_WORKSPACE {
            let ack = registry
                .report(
                    start_report(identity("pi", Some(&format!("s-{n}")), None), Some(ws.id)),
                    &*host,
                )
                .unwrap();
            end(&registry, ack.id, SessionOutcome::Succeeded, None);
        }
        let rejected = registry
            .report(
                start_report(identity("pi", Some("over"), None), Some(ws.id)),
                &*host,
            )
            .unwrap_err();
        match rejected {
            AgentSessionError::LimitExceeded { message } => {
                assert!(message.contains(&ws.id.to_string()), "{message}");
                assert!(message.contains("64"), "{message}");
                assert_eq!(
                    rejected_wire_kind(&message),
                    crate::daemon::control::WireErrorKind::LimitExceeded
                );
            }
            other => panic!("expected LimitExceeded, got {other:?}"),
        }
        assert_eq!(store.agent_session_counts(ws.id).unwrap().0, 64);

        // Before TTL nothing is reclaimed and the report is still rejected.
        clock.store(10_000 + 59_999, Ordering::SeqCst);
        assert!(matches!(
            registry
                .report(
                    start_report(identity("pi", Some("over"), None), Some(ws.id)),
                    &*host
                )
                .unwrap_err(),
            AgentSessionError::LimitExceeded { .. }
        ));

        // At exactly TTL all expired ended rows are swept during capacity
        // check so the new session fits.
        clock.store(10_000 + 60_000, Ordering::SeqCst);
        let reclaimed = registry
            .report(
                start_report(identity("pi", Some("over"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert!(reclaimed.created);
        assert_eq!(store.agent_session_counts(ws.id).unwrap(), (1, 1));

        // Fill a second workspace to the daemon cap with active sessions.
        let mut active_workspaces = Vec::new();
        for w in 0..4 {
            let ws = workspace(&store, &format!("active-{w}"));
            active_workspaces.push(ws.id);
            let start = if w == 0 { 1 } else { 0 };
            for n in start..crate::core::agent_session::MAX_AGENT_SESSIONS_PER_WORKSPACE {
                registry
                    .report(
                        start_report(
                            identity("pi", Some(&format!("active-{w}-{n}")), None),
                            Some(ws.id),
                        ),
                        &*host,
                    )
                    .unwrap();
            }
        }
        // 1 retained in ws + 64*4 active = 257? Wait active_workspaces[0] starts at 1 -> 63 + 3*64 = 255 + 1 = 256.
        assert_eq!(store.agent_session_count(), 256);
        let fifth = workspace(&store, "fifth");
        let err = registry
            .report(
                start_report(identity("pi", Some("daemon-over"), None), Some(fifth.id)),
                &*host,
            )
            .unwrap_err();
        match err {
            AgentSessionError::LimitExceeded { message } => {
                assert!(message.contains("256"), "{message}");
                assert!(message.contains("daemon"), "{message}");
            }
            other => panic!("expected daemon LimitExceeded, got {other:?}"),
        }
        // No active row was evicted.
        assert_eq!(store.agent_session_count(), 256);
        let _ = active_workspaces;
        let first_active = store
            .machine()
            .workspaces
            .iter()
            .flat_map(|w| w.agent_sessions.iter())
            .find(|s| s.instance.is_none() && s.phase == SessionPhase::Starting)
            .unwrap()
            .id;
        clock.store(u64::MAX / 2, Ordering::SeqCst);
        assert!(registry.sweep_expired().is_empty());
        assert!(store.agent_session(first_active).is_some());
    }

    fn rejected_wire_kind(_message: &str) -> crate::daemon::control::WireErrorKind {
        AgentSessionError::LimitExceeded {
            message: _message.to_string(),
        }
        .wire_kind()
    }

    #[test]
    fn recovery_marks_active_lost_clears_rings_and_reattach_works() {
        let dir = tempfile::TempDir::new().unwrap();
        let store1 = store_at(&dir);
        let ws = workspace(&store1, "one");
        let clock = Arc::new(AtomicU64::new(1_000));
        let reg1 = make_registry(Arc::clone(&store1), 60, Arc::clone(&clock));
        let host = LocalHost::shared();

        let s1 = reg1
            .report(
                start_report(identity("pi", Some("s1"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(
            &reg1,
            s1.id,
            AgentSessionEventKind::Prompt {
                text: "work".into(),
            },
        );

        let s2 = reg1
            .report(
                start_report(identity("pi", Some("s2"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(
            &reg1,
            s2.id,
            AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some("bash".into()),
                summary: "cargo test".into(),
            },
        );
        event(
            &reg1,
            s2.id,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Permission,
                summary: Some("allow?".into()),
                request_id: Some("req-1".into()),
            },
        );

        let s3 = reg1
            .report(
                start_report(identity("pi", Some("s3"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        end(&reg1, s3.id, SessionOutcome::Succeeded, Some("bad"));
        let before1 = store1.agent_session(s1.id).unwrap().revision;
        let before2 = store1.agent_session(s2.id).unwrap().revision;
        let ended_before = store1.agent_session(s3.id).unwrap().clone();
        assert!(reg1.log(s1.id, None).unwrap().entries.len() >= 2);
        store1.flush();

        // A second open simulates daemon restart/handoff adopt.
        let store2 = store_at(&dir);
        let clock2 = Arc::new(AtomicU64::new(5_000));
        let reg2 = make_registry(Arc::clone(&store2), 60, clock2);

        let lost1 = store2.agent_session(s1.id).unwrap();
        assert_eq!(lost1.phase, SessionPhase::Lost);
        assert_eq!(lost1.status, AgentStatus::Idle);
        assert_eq!(lost1.lost_at, Some(5_000));
        assert_eq!(lost1.revision, before1 + 1);
        assert_eq!(lost1.waiting, None);
        assert_eq!(lost1.current, None);
        assert_eq!(lost1.outcome, None);

        let lost2 = store2.agent_session(s2.id).unwrap();
        assert_eq!(lost2.phase, SessionPhase::Lost);
        assert_eq!(lost2.status, AgentStatus::Idle);
        assert_eq!(lost2.lost_at, Some(5_000));
        assert_eq!(lost2.revision, before2 + 1);
        assert_eq!(lost2.waiting, None);
        assert_eq!(lost2.current, None);
        assert_eq!(lost2.outcome, None);

        let ended_after = store2.agent_session(s3.id).unwrap();
        assert_eq!(ended_after, ended_before);

        // Rings are memory-only: empty after recovery for every row.
        assert!(reg2.log(s1.id, None).unwrap().entries.is_empty());
        assert!(reg2.log(s2.id, None).unwrap().entries.is_empty());
        assert!(reg2.log(s3.id, None).unwrap().entries.is_empty());

        // Events on a lost row are ignored; End converts lost -> ended and
        // clears lost_at.
        let ignored = event(
            &reg2,
            s1.id,
            AgentSessionEventKind::Prompt {
                text: "late".into(),
            },
        );
        assert!(!ignored.applied);
        assert_eq!(
            store2.agent_session(s1.id).unwrap().phase,
            SessionPhase::Lost
        );
        let ended_lost = end(&reg2, s2.id, SessionOutcome::Failed, None);
        assert!(ended_lost.applied);
        let s2_ended = store2.agent_session(s2.id).unwrap();
        assert_eq!(s2_ended.phase, SessionPhase::Ended);
        assert_eq!(s2_ended.lost_at, None);
        assert_eq!(s2_ended.ended_at, Some(5_000));
        assert_eq!(s2_ended.outcome, Some(SessionOutcome::Failed));

        // Reattach via matching Start clears lost_at and starts a fresh ring.
        let reattached = reg2
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: identity("pi", Some("s1"), None),
                    title: Some("resumed".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: Some(ws.id),
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*host,
            )
            .unwrap();
        assert_eq!(reattached.id, s1.id);
        assert!(!reattached.created && reattached.applied);
        let resumed = store2.agent_session(s1.id).unwrap();
        assert_eq!(resumed.phase, SessionPhase::Starting);
        assert_eq!(resumed.lost_at, None);
        assert_eq!(resumed.started_at, None);
        let log = reg2.log(s1.id, None).unwrap();
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].seq, 1);
        assert_eq!(log.entries[0].at_ms, 5_000);
        assert!(matches!(log.entries[0].event, AgentSessionEventKind::Start));
    }

    #[test]
    fn log_limits_and_ring_eviction() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(10));
        let registry = make_registry(Arc::clone(&store), 60, clock);
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(identity("pi", Some("s"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        for n in 0..205 {
            event(
                &registry,
                ack.id,
                AgentSessionEventKind::Prompt {
                    text: format!("prompt {n}"),
                },
            );
        }
        let all = registry.log(ack.id, None).unwrap();
        assert_eq!(all.entries.len(), 200);
        assert_eq!(all.entries.first().unwrap().seq, 7);
        assert_eq!(all.entries.last().unwrap().seq, 206);
        assert!(!all.truncated);

        let five = registry.log(ack.id, Some(5)).unwrap();
        assert_eq!(five.entries.len(), 5);
        assert_eq!(five.entries.first().unwrap().seq, 202);
        assert_eq!(five.entries.last().unwrap().seq, 206);
        assert!(five.truncated);
        assert_eq!(registry.log(ack.id, Some(999)).unwrap().entries.len(), 200);
        assert!(!registry.log(ack.id, Some(999)).unwrap().truncated);
        assert!(matches!(
            registry.log(ack.id, Some(0)).unwrap_err(),
            AgentSessionError::InvalidInput(_)
        ));
    }

    #[test]
    fn dismiss_removes_inactive_rows_and_emits_removed_delta_and_workspace_delete_cleans_rings() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(20));
        let registry = make_registry(Arc::clone(&store), 60, clock);
        let host = LocalHost::shared();

        let deltas = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&deltas);
        let _sub = store.subscribe(Arc::new(move |workspace, delta| {
            heard
                .lock()
                .unwrap()
                .push((workspace.to_string(), delta.clone()));
        }));

        let ack = registry
            .report(
                start_report(identity("pi", Some("ended"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        assert_eq!(
            registry.dismiss(ack.id).unwrap_err(),
            AgentSessionError::InvalidInput(
                "agent session is active; only ended or lost sessions can be dismissed".into()
            )
        );
        event(
            &registry,
            ack.id,
            AgentSessionEventKind::Prompt { text: "x".into() },
        );
        assert!(matches!(
            registry.dismiss(ack.id).unwrap_err(),
            AgentSessionError::InvalidInput(_)
        ));
        end(&registry, ack.id, SessionOutcome::Succeeded, None);
        registry.dismiss(ack.id).unwrap();
        assert!(store.agent_session(ack.id).is_none());
        assert!(matches!(
            registry.log(ack.id, None).unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        assert!(deltas.lock().unwrap().iter().any(|(_, d)| matches!(
            d,
            LayoutDelta::AgentSessionRemoved { id } if *id == ack.id
        )));

        // Lost rows may be dismissed too, and their rings go with them.
        let lost = registry
            .report(
                start_report(identity("pi", Some("lost-dismiss"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        let mut lost_summary = store.agent_session(lost.id).unwrap();
        lost_summary.phase = SessionPhase::Lost;
        lost_summary.status = AgentStatus::Idle;
        lost_summary.lost_at = Some(20);
        lost_summary.revision += 1;
        store
            .agent_session_upsert(ws.id, lost_summary, None)
            .unwrap();
        registry.dismiss(lost.id).unwrap();
        assert!(store.agent_session(lost.id).is_none());
        assert!(matches!(
            registry.log(lost.id, None).unwrap_err(),
            AgentSessionError::NotFound(_)
        ));

        // Workspace deletion drops summaries and rings without marking ended.
        let active = registry
            .report(
                start_report(identity("pi", Some("active"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        let remaining = registry
            .report(
                start_report(identity("pi", Some("ended-keep"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        end(&registry, remaining.id, SessionOutcome::Succeeded, None);
        store.workspace_delete(ws.id, None).unwrap();
        registry.forget_workspace(ws.id);
        assert!(store.agent_session(active.id).is_none());
        assert!(store.agent_session(remaining.id).is_none());
        assert!(matches!(
            registry.log(active.id, None).unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        let inner = registry.inner.lock().unwrap();
        assert!(inner.rings.is_empty());
        assert!(inner.workspaces.is_empty());
        assert!(inner.dedup.is_empty());
    }

    fn start_decision_session(
        registry: &AgentSessionRegistry,
        ws: WorkspaceId,
        agent: &str,
        external: &str,
        request_id: &str,
        kind: WaitingKind,
        parent: Option<ParentRef>,
    ) -> AgentSessionId {
        let host = LocalHost::shared();
        let ack = registry
            .report(
                AgentSessionReport::Start {
                    id: None,
                    identity: AgentSessionIdentity {
                        parent,
                        agent: agent.into(),
                        external_id: Some(external.into()),
                        external_sub_id: None,
                        instance: None,
                    },
                    title: None,
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: Some(ws),
                    resumable: false,
                    capabilities: SessionCapabilities {
                        decision_via_hook: true,
                        input_channel: false,
                    },
                    reported_by: ReportedBy::Hook,
                },
                &*host,
            )
            .unwrap();
        event(
            registry,
            ack.id,
            AgentSessionEventKind::Waiting {
                kind,
                summary: Some("run command".into()),
                request_id: Some(request_id.into()),
            },
        );
        ack.id
    }

    fn decision_limits(
        max_per_session: usize,
        max_per_daemon: usize,
        timeout_ms: u64,
    ) -> AgentDecisionLimits {
        AgentDecisionLimits {
            max_per_session,
            max_per_daemon,
            timeout_ms,
            max_wait_ms: timeout_ms,
        }
    }

    #[test]
    fn decision_allow_deny_wake_waiter_and_clear_the_authoritative_waiting() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let registry = AgentSessionRegistry::with_clock_and_settings_and_limits(
            Arc::clone(&store),
            60,
            true,
            || 1_000,
            AgentDecisionLimits::default(),
        );
        for (request_id, decision) in [
            ("req-allow-1", AgentSessionDecision::Allow),
            ("req-deny-2", AgentSessionDecision::Deny),
        ] {
            let id = start_decision_session(
                &registry,
                ws.id,
                "claude",
                request_id,
                request_id,
                WaitingKind::Permission,
                None,
            );
            let wait = registry
                .begin_decision_wait(id, request_id, WaitingKind::Permission, 1, 42, 0)
                .expect("pending decision");
            let waiter_registry = Arc::clone(&registry);
            let handle = std::thread::spawn(move || waiter_registry.await_decision(wait));
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while registry.pending_decision_count() == 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let ack = registry.decide(id, request_id, decision).unwrap();
            assert_eq!(ack.id, id);
            assert_eq!(ack.request_id, request_id);
            assert_eq!(handle.join().unwrap(), Some(decision));
            let summary = store.agent_session(id).unwrap();
            assert!(summary.waiting.is_none());
            assert_eq!(summary.status, AgentStatus::Working);
            assert!(matches!(
                registry.decide(id, request_id, decision),
                Err(AgentSessionError::NotFound(_))
            ));
        }
    }

    #[test]
    fn decision_timeout_expiry_replay_forgery_and_cross_session_are_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let now = Arc::new(AtomicU64::new(1_000));
        let registry = AgentSessionRegistry::with_clock_and_settings_and_limits(
            Arc::clone(&store),
            60,
            true,
            {
                let now = Arc::clone(&now);
                move || now.load(Ordering::SeqCst)
            },
            decision_limits(4, 8, 1_000),
        );
        // Malformed/overlong/duplicate ids fail open.
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "forged",
            "valid-id-1",
            WaitingKind::Permission,
            None,
        );
        for bad in ["", "has space", "line\nbreak", &"x".repeat(129)] {
            assert!(
                registry
                    .begin_decision_wait(id, bad, WaitingKind::Permission, 1, 2, 0)
                    .is_none(),
                "bad id {bad:?} must fail open"
            );
        }
        let first = registry
            .begin_decision_wait(id, "valid-id-1", WaitingKind::Permission, 1, 2, 0)
            .unwrap();
        assert!(
            registry
                .begin_decision_wait(id, "valid-id-1", WaitingKind::Permission, 1, 2, 0)
                .is_none(),
            "duplicate request_id must fail open"
        );

        // Timeout expiry: advancing the registry clock cancels the pending
        // entry and wakes the waiter with no decision; replay is rejected.
        let other_id = start_decision_session(
            &registry,
            ws.id,
            "codex",
            "other",
            "valid-id-2",
            WaitingKind::Question,
            None,
        );
        let second = registry
            .begin_decision_wait(other_id, "valid-id-2", WaitingKind::Question, 1, 2, 0)
            .unwrap();
        assert!(matches!(
            registry.decide(id, "valid-id-2", AgentSessionDecision::Allow),
            Err(AgentSessionError::InvalidInput(_))
        ));
        assert_eq!(registry.pending_decision_count(), 2);
        now.store(2_001, Ordering::SeqCst);
        assert_eq!(registry.expire_pending_decisions_at(2_001), 2);
        assert_eq!(registry.await_decision(first), None);
        assert_eq!(registry.await_decision(second), None);
        assert!(matches!(
            registry.decide(id, "valid-id-1", AgentSessionDecision::Allow),
            Err(AgentSessionError::NotFound(_))
        ));
        assert!(matches!(
            registry.decide(other_id, "valid-id-2", AgentSessionDecision::Allow),
            Err(AgentSessionError::NotFound(_))
        ));

        // Real-time await timeout also fails open and removes the entry.
        let clock = Arc::new(AtomicU64::new(10));
        let short = AgentSessionRegistry::with_clock_and_settings_and_limits(
            Arc::clone(&store),
            60,
            true,
            {
                let clock = Arc::clone(&clock);
                move || clock.load(Ordering::SeqCst)
            },
            decision_limits(4, 8, 30),
        );
        let timed_id = start_decision_session(
            &short,
            ws.id,
            "claude",
            "timeout",
            "timeout-id",
            WaitingKind::Question,
            None,
        );
        let wait = short
            .begin_decision_wait(timed_id, "timeout-id", WaitingKind::Question, 1, 2, 0)
            .unwrap();
        assert_eq!(short.await_decision(wait), None);
        assert_eq!(short.pending_decision_count(), 0);
        assert!(matches!(
            short.decide(timed_id, "timeout-id", AgentSessionDecision::Deny),
            Err(AgentSessionError::NotFound(_))
        ));
    }

    #[test]
    fn decision_concurrent_decides_have_one_winner_and_limits_fail_open() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "limits");
        let clock = Arc::new(AtomicU64::new(500));
        let registry = AgentSessionRegistry::with_clock_and_settings_and_limits(
            Arc::clone(&store),
            60,
            true,
            {
                let clock = Arc::clone(&clock);
                move || clock.load(Ordering::SeqCst)
            },
            decision_limits(1, 2, 5_000),
        );
        let mut ids = Vec::new();
        for (i, request_id) in ["limit-1", "limit-2", "limit-3"].iter().enumerate() {
            let id = start_decision_session(
                &registry,
                ws.id,
                "claude",
                request_id,
                request_id,
                WaitingKind::Permission,
                None,
            );
            ids.push((id, *request_id, i));
        }
        let wait1 = registry
            .begin_decision_wait(ids[0].0, "limit-1", WaitingKind::Permission, 1, 1, 0)
            .unwrap();
        let wait2 = registry
            .begin_decision_wait(ids[1].0, "limit-2", WaitingKind::Permission, 1, 1, 0)
            .unwrap();
        assert!(
            registry
                .begin_decision_wait(ids[2].0, "limit-3", WaitingKind::Permission, 1, 1, 0)
                .is_none(),
            "daemon-wide cap fails open"
        );

        // Per-session cap of zero also fails open even when capacity remains.
        let zero_dir = tempfile::TempDir::new().unwrap();
        let zero_store = store_at(&zero_dir);
        let zero_ws = workspace(&zero_store, "zero");
        let zero_registry = AgentSessionRegistry::with_clock_and_settings_and_limits(
            Arc::clone(&zero_store),
            60,
            true,
            || 100,
            decision_limits(0, 8, 1_000),
        );
        let zero_id = start_decision_session(
            &zero_registry,
            zero_ws.id,
            "claude",
            "zero",
            "zero-1",
            WaitingKind::Permission,
            None,
        );
        assert!(
            zero_registry
                .begin_decision_wait(zero_id, "zero-1", WaitingKind::Permission, 1, 1, 0)
                .is_none()
        );

        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = [
            (1, AgentSessionDecision::Allow),
            (2, AgentSessionDecision::Deny),
        ]
        .into_iter()
        .map(|(thread, decision)| {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            let id = ids[0].0;
            std::thread::spawn(move || {
                barrier.wait();
                let _ = thread;
                (decision, registry.decide(id, "limit-1", decision))
            })
        })
        .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|(_, r)| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|(_, r)| matches!(r, Err(AgentSessionError::NotFound(_))))
                .count(),
            1
        );
        let winner = results
            .iter()
            .find_map(|(decision, result)| result.as_ref().ok().map(|_| *decision))
            .unwrap();
        assert_eq!(registry.await_decision(wait1), Some(winner));
        // Drain the second pending waiter and free capacity; a new request now
        // succeeds once one slot is gone.
        let _ = registry.decide(ids[1].0, "limit-2", AgentSessionDecision::Deny);
        let _ = registry.await_decision(wait2);
        let retry =
            registry.begin_decision_wait(ids[2].0, "limit-3", WaitingKind::Permission, 1, 1, 0);
        assert!(retry.is_some());
    }

    #[test]
    fn decision_lifecycle_end_new_wait_workspace_and_handoff_cancel_waiters() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "lifecycle");
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, || 100);
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "life",
            "life-1",
            WaitingKind::Permission,
            None,
        );
        let wait = registry
            .begin_decision_wait(id, "life-1", WaitingKind::Permission, 1, 1, 0)
            .unwrap();
        // A different waiting episode starts; the old pending is cancelled.
        event(
            &registry,
            id,
            AgentSessionEventKind::Waiting {
                kind: WaitingKind::Question,
                summary: Some("new question".into()),
                request_id: Some("life-2".into()),
            },
        );
        assert_eq!(registry.await_decision(wait), None);
        assert_eq!(registry.pending_decision_count(), 0);
        assert!(matches!(
            registry.decide(id, "life-1", AgentSessionDecision::Allow),
            Err(AgentSessionError::NotFound(_))
        ));
        let wait2 = registry
            .begin_decision_wait(id, "life-2", WaitingKind::Question, 1, 1, 0)
            .unwrap();
        end(&registry, id, SessionOutcome::Succeeded, None);
        assert_eq!(registry.await_decision(wait2), None);
        assert_eq!(registry.pending_decision_count(), 0);
        assert!(matches!(
            registry.decide(id, "life-2", AgentSessionDecision::Deny),
            Err(AgentSessionError::NotFound(_))
        ));

        // Workspace deletion and explicit handoff cancellation also fail open.
        let active = start_decision_session(
            &registry,
            ws.id,
            "codex",
            "workspace",
            "ws-1",
            WaitingKind::Permission,
            None,
        );
        let wait3 = registry
            .begin_decision_wait(active, "ws-1", WaitingKind::Permission, 1, 1, 0)
            .unwrap();
        registry.forget_workspace(ws.id);
        assert_eq!(registry.await_decision(wait3), None);
        assert_eq!(registry.pending_decision_count(), 0);

        let ws2 = workspace(&store, "handoff");
        let active2 = start_decision_session(
            &registry,
            ws2.id,
            "claude",
            "handoff",
            "handoff-1",
            WaitingKind::Permission,
            None,
        );
        let wait4 = registry
            .begin_decision_wait(active2, "handoff-1", WaitingKind::Permission, 1, 1, 0)
            .unwrap();
        registry.cancel_all_pending_decisions();
        assert_eq!(registry.await_decision(wait4), None);
        assert_eq!(registry.pending_decision_count(), 0);
    }

    #[test]
    fn decision_hook_binding_requires_declared_capability_and_supported_agent() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "hooks");
        let clock = Arc::new(AtomicU64::new(100));
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, move || {
            clock.load(Ordering::SeqCst)
        });
        let host = LocalHost::shared();
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "claude-main",
            "hook-req-1",
            WaitingKind::Permission,
            Some(ParentRef::Pane { pane: 7 }),
        );
        let payload = crate::core::agent_hook_route::parse_hook_payload(
            serde_json::json!({
                "event": "permission-request",
                "agent": "claude",
                "session_id": "claude-main",
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_use_id": "toolu_1",
                "request_id": "hook-req-1",
                "decision_via_hook": true,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let wait = registry
            .begin_pending_decision_from_hook(id, &payload, 7, 99)
            .expect("declared Claude hook binds a pending decision");
        assert_eq!(wait.session_id(), id);
        assert_eq!(wait.request_id(), "hook-req-1");
        let summary = store.agent_session(id).unwrap();
        assert!(summary.capabilities.decision_via_hook);
        registry
            .decide(id, "hook-req-1", AgentSessionDecision::Allow)
            .unwrap();
        assert_eq!(
            registry.await_decision(wait),
            Some(AgentSessionDecision::Allow)
        );

        // Undeclared flag or unsupported agent fails open.
        let no_flag = crate::core::agent_hook_route::parse_hook_payload(
            serde_json::json!({
                "event": "permission-request",
                "agent": "claude",
                "session_id": "claude-main",
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "request_id": "hook-req-2",
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert!(
            registry
                .begin_pending_decision_from_hook(id, &no_flag, 7, 99)
                .is_none()
        );

        let pi_id = start_decision_session(
            &registry,
            ws.id,
            "pi",
            "pi-main",
            "hook-pi-1",
            WaitingKind::Permission,
            Some(ParentRef::Pane { pane: 8 }),
        );
        let pi_payload = crate::core::agent_hook_route::parse_hook_payload(
            serde_json::json!({
                "event": "permission-request",
                "agent": "pi",
                "session_id": "pi-main",
                "tool_name": "Bash",
                "tool_input": {"command": "ls"},
                "request_id": "hook-pi-1",
                "decision_via_hook": true,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        assert!(
            registry
                .begin_pending_decision_from_hook(pi_id, &pi_payload, 8, 99)
                .is_none()
        );

        // A pane-routed Claude/Codex hook can bind an existing explicit row,
        // applying the waiting event first without touching a pane.
        let pane_id = start_decision_session(
            &registry,
            ws.id,
            "codex",
            "codex-main",
            "placeholder",
            WaitingKind::Other,
            Some(ParentRef::Pane { pane: 9 }),
        );
        let pending = registry
            .apply_pane_hook_decision(9, &payload, 99, &*host)
            .unwrap();
        assert!(
            pending.is_none(),
            "payload targets claude-main, not codex-main"
        );
        let codex_payload = crate::core::agent_hook_route::parse_hook_payload(
            serde_json::json!({
                "event": "permission-request",
                "agent": "codex",
                "session_id": "codex-main",
                "tool_name": "Bash",
                "tool_input": {"command": "ls"},
                "request_id": "codex-req-1",
                "decision_via_hook": true,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let wait = registry
            .apply_pane_hook_decision(9, &codex_payload, 99, &*host)
            .unwrap()
            .expect("codex pane hook binds explicit row");
        assert_eq!(wait.session_id(), pane_id);
        registry
            .decide(pane_id, "codex-req-1", AgentSessionDecision::Deny)
            .unwrap();
        assert_eq!(
            registry.await_decision(wait),
            Some(AgentSessionDecision::Deny)
        );
    }

    #[test]
    fn optional_history_is_off_by_default_writes_nothing_and_stays_out_of_the_machine_tree() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(1_000));
        let history_dir = dir.path().join("history-disabled");
        let registry = AgentSessionRegistry::with_clock_and_settings_and_history(
            Arc::clone(&store),
            60,
            true,
            None,
            {
                let clock = Arc::clone(&clock);
                move || clock.load(Ordering::SeqCst)
            },
        );
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(identity("claude", Some("ext-1"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(
            &registry,
            ack.id,
            AgentSessionEventKind::Prompt {
                text: "SECRET_PROMPT_SHOULD_NOT_HIT_DISK".into(),
            },
        );
        end(&registry, ack.id, SessionOutcome::Succeeded, None);
        assert!(
            !history_dir.exists(),
            "disabled history must not create files or directories"
        );
        let machine = std::fs::read_to_string(dir.path().join("machine.json")).unwrap();
        assert!(!machine.contains("SECRET_PROMPT_SHOULD_NOT_HIT_DISK"));
        assert!(!machine.contains("\"entries\""));
    }

    #[test]
    fn enabled_history_follows_reports_dismissal_ttl_restart_and_never_copies_summaries() {
        use crate::core::agent_session_history::{
            AgentSessionHistorySettings, AgentSessionHistoryStore,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(5_000));
        let history_dir = dir.path().join("history-enabled");
        let history = AgentSessionHistoryStore::new(
            history_dir.clone(),
            AgentSessionHistorySettings::from_values(true, 50, 64 * 1024, 1024 * 1024, 60),
        );
        let registry = AgentSessionRegistry::with_clock_and_settings_and_history(
            Arc::clone(&store),
            60,
            true,
            Some(history.clone()),
            {
                let clock = Arc::clone(&clock);
                move || clock.load(Ordering::SeqCst)
            },
        );
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(identity("claude", Some("ext-history"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(
            &registry,
            ack.id,
            AgentSessionEventKind::Prompt {
                text: "hello private world".into(),
            },
        );
        event(
            &registry,
            ack.id,
            AgentSessionEventKind::Reply {
                text: "done".into(),
            },
        );
        end(&registry, ack.id, SessionOutcome::Succeeded, None);
        let path = history.path_for(ack.id);
        assert!(path.is_file());
        let entries = history.read_session(ack.id).unwrap();
        assert_eq!(entries.len(), 4, "start, prompt, reply, end");
        assert_eq!(
            entries[1].event,
            AgentSessionEventKind::Prompt {
                text: "hello private world".into()
            }
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&history_dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let machine = std::fs::read_to_string(dir.path().join("machine.json")).unwrap();
        assert!(!machine.contains("hello private world"));
        assert!(!machine.contains("\"entries\""));

        // Disabled after the fact: reads/cleanup still work without adding
        // anything to summaries or the machine tree.
        let another = registry
            .report(
                start_report(identity("pi", Some("ext-dismiss"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(&registry, another.id, AgentSessionEventKind::TurnDone);
        end(&registry, another.id, SessionOutcome::Succeeded, None);
        assert!(history.path_for(another.id).is_file());
        registry.dismiss(another.id).unwrap();
        assert!(
            !history.path_for(another.id).exists(),
            "dismiss removes history"
        );

        // Restart: ended history kept within TTL; active rows become lost and
        // keep their history until the TTL from lost_at.
        let active = registry
            .report(
                start_report(identity("pi", Some("ext-active"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        event(&registry, active.id, AgentSessionEventKind::TurnDone);
        clock.store(10_000, Ordering::SeqCst);
        let restarted = AgentSessionRegistry::with_clock_and_settings_and_history(
            Arc::clone(&store),
            60,
            true,
            Some(history.clone()),
            {
                let clock = Arc::clone(&clock);
                move || clock.load(Ordering::SeqCst)
            },
        );
        assert!(
            history.path_for(ack.id).is_file(),
            "ended history survives restart"
        );
        assert!(
            history.path_for(active.id).is_file(),
            "lost history survives restart"
        );
        assert!(matches!(
            store.agent_session(active.id).unwrap().phase,
            SessionPhase::Lost
        ));

        // Orphan file (no summary) is removed at the next sweep.
        let orphan_id: AgentSessionId = "00000000-0000-4000-8000-000000000099".parse().unwrap();
        let orphan_entries = vec![AgentSessionLogEntry {
            seq: 1,
            at_ms: 10_000,
            event: AgentSessionEventKind::Start,
        }];
        history.write_session(orphan_id, &orphan_entries).unwrap();
        clock.store(66_000, Ordering::SeqCst);
        restarted.sweep_expired_at(66_000);
        assert!(!history.path_for(orphan_id).exists(), "orphan removed");
        assert!(
            !history.path_for(ack.id).exists(),
            "ended history past TTL removed"
        );
        assert!(
            history.path_for(active.id).exists(),
            "lost history measured from lost_at, not ended time"
        );
        clock.store(70_000, Ordering::SeqCst);
        restarted.sweep_expired_at(70_000);
        assert!(
            !history.path_for(active.id).exists(),
            "lost history past TTL removed"
        );
    }
}
