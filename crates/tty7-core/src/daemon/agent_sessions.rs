//! Runtime registry for virtual agent sessions.
//!
//! Summaries live in the machine tree ([`MachineStore`]); this registry owns
//! the per-session in-memory log rings and tasks, the normalized dedup index,
//! lifecycle and TTL cleanup, and the report reducers. Rings and tasks are
//! memory-only and never written to disk. Virtual-session operations never touch panes or tabs and
//! never modify a parent pane's agent state.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::core::agent_hook_route::{
    AskedCall, HookChildRoute, HookEventName, HookLaunch, HookPayload, HookSessionPlan,
    plan_hook_session, waiting_kind,
};
use crate::core::agent_input::{
    AGENT_SESSION_INPUT_PROTOCOL_VERSION, AgentSessionInputAck, AgentSessionInputCapabilityAck,
    AgentSessionInputLimits, AgentSessionInputQueue, AgentSessionInputQueueError,
    AgentSessionInputState, AgentSessionInputStatusReply, apply_ack, cleanup_inactive_files,
    clear_queue_dir, enqueue_item, input_queue_dir, load_ack, load_queue, prepare_queue_dir,
    purge_expired, remove_ack_file, remove_session_files, write_queue,
};
use crate::core::agent_session::{
    AgentSessionDecision, AgentSessionDedupKey, AgentSessionEventKind, AgentSessionId,
    AgentSessionIdentity, AgentSessionLogEntry, AgentSessionSummary, MAX_AGENT_SESSION_LOG_ENTRIES,
    ParentRef, ReportedBy, SessionCapabilities, SessionGroup, SessionOutcome, SessionPhase,
    WaitingKind, WaitingSummary, agent_supports_hook_decisions, append_agent_session_log_entry,
    clamp_virtual_agent_session_ttl_secs, initial_agent_session_title, may_read_session_input,
    normalize_agent_key, normalize_prompt, normalize_reply, normalize_title, title_is_unset,
    validate_agent_session_path, validate_decision_request_id,
};
use crate::core::agent_session_history::{
    AgentSessionHistorySettings, AgentSessionHistoryState, AgentSessionHistoryStore,
    HISTORY_DIR_NAME,
};
use crate::core::cli_agent::{AgentStatus, CLIAgent};
use crate::core::config::Config;
use crate::core::group_key::{AutoKey, pinned_folder_for};
use crate::core::machine::{
    AgentSessionLimitError, AgentSessionLimitScope, Machine, MachineStore, Workspace,
};
use crate::core::session::WorkspaceId;
use crate::core::tool_operation::ToolOperation;
use crate::daemon::control::{
    AgentSessionDecisionAck, AgentSessionLogReply, AgentSessionReport, AgentSessionReportAck,
    RequestedOperation, feature,
};
use crate::host::Host;

mod calls;
pub(in crate::daemon) use calls::OpenCalls;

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

    fn wait(&self, deadline: Instant) -> Option<AgentSessionDecision> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.done {
                return state.decision;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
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
    /// What Allow would approve. `None` when the report did not say.
    operation: Option<ToolOperation>,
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
    /// When the request stops being one that can be answered, however late the
    /// hook's thread comes to wait for it.
    deadline: Instant,
    slot: Arc<DecisionSlot>,
}

impl PendingDecisionWait {
    pub fn session_id(&self) -> AgentSessionId {
        self.session_id
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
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

#[derive(Clone, Debug)]
struct InputReceipt {
    message_id: String,
    state: AgentSessionInputState,
    expires_at_ms: u64,
    acked_at_ms: Option<u64>,
}

const MAX_INPUT_RECEIPTS_PER_SESSION: usize = 16;

/// The task a session was given. In memory only, like the rings, and kept
/// beside them because the oldest log entry is the first to be evicted.
#[derive(PartialEq, Eq)]
struct SessionTask {
    text: String,
    /// It came with the launch, so it stays the task when the session is woken
    /// again. Otherwise it is the first prompt of the run that is on record.
    launched: bool,
}

/// What the hooks of a subagent tell beside what its row shows. In memory only:
/// after a restart they tell it again.
struct HookTrail {
    /// Where the last one ran, and so which agent speaks for the subagent.
    pane: u64,
    /// When it came.
    at_ms: u64,
    /// The launch said that the subagent runs in the background: for as long as
    /// it does, the agent of its session lists it when a turn ends.
    in_background: bool,
}

/// How much older than the hook's own idea of it a list of Claude's may be. The
/// hook has to start before it can look at the time, and what it does not list
/// may have been launched meanwhile.
const BACKGROUND_LIST_LEEWAY_MS: u64 = 500;

struct Inner {
    rings: HashMap<AgentSessionId, Vec<AgentSessionLogEntry>>,
    tasks: HashMap<AgentSessionId, SessionTask>,
    hook_trails: HashMap<AgentSessionId, HookTrail>,
    calls: HashMap<AgentSessionId, OpenCalls>,
    /// Every row under its own key. A subagent that moved under the one that
    /// launched it is also under the key its own reports go on naming.
    dedup: HashMap<AgentSessionDedupKey, AgentSessionId>,
    workspaces: HashMap<AgentSessionId, WorkspaceId>,
    activity: HashMap<u64, ActivitySink>,
    next_subscriber: u64,
    pending_decisions: HashMap<String, PendingDecision>,
    input_history: HashMap<AgentSessionId, VecDeque<InputReceipt>>,
}

fn tell(sinks: &[ActivitySink], updates: &[(AgentSessionId, u64)]) {
    for (id, revision) in updates {
        for sink in sinks {
            sink(*id, *revision);
        }
    }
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

/// The row that a report is being taken for: the key it goes by, and its id
/// where the report chose one.
type ReportedRow = (AgentSessionDedupKey, Option<AgentSessionId>);

/// Keeps other reports about the same row back until this one is through.
struct Turn<'a> {
    registry: &'a AgentSessionRegistry,
    row: ReportedRow,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut turns = self
            .registry
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        turns.retain(|row| *row != self.row);
        drop(turns);
        self.registry.turn_over.notify_all();
    }
}

/// What a report that may make a row works with.
struct RowLock<'a> {
    inner: MutexGuard<'a, Inner>,
    /// The repository its `cwd` is in, if it does make one.
    home: Option<String>,
    turn: Turn<'a>,
}

pub struct AgentSessionRegistry {
    store: Arc<MachineStore>,
    ttl_ms: u64,
    notify_on_waiting: bool,
    history: Option<AgentSessionHistoryStore>,
    clock: AgentSessionClock,
    decision_limits: AgentDecisionLimits,
    queue_dir: PathBuf,
    /// Never taken with `inner` held.
    turns: Mutex<Vec<ReportedRow>>,
    turn_over: Condvar,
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

    /// Same as [`Self::with_clock_and_settings`] with an explicit queue root.
    /// Normal daemon construction puts the queue beside `machine.json` in the
    /// config directory; tests can pin it independently.
    pub fn with_clock_and_settings_and_queue_dir<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        clock: F,
        queue_dir: PathBuf,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        Self::with_clock_and_settings_and_limits_and_history_and_queue_dir(
            store,
            ttl_secs,
            notify_on_waiting,
            None,
            clock,
            AgentDecisionLimits::default(),
            Some(queue_dir),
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
        Self::with_clock_and_settings_and_limits_and_history_and_queue_dir(
            store,
            ttl_secs,
            notify_on_waiting,
            history,
            clock,
            decision_limits,
            None,
        )
    }

    fn with_clock_and_settings_and_limits_and_history_and_queue_dir<F>(
        store: Arc<MachineStore>,
        ttl_secs: u64,
        notify_on_waiting: bool,
        history: Option<AgentSessionHistoryStore>,
        clock: F,
        decision_limits: AgentDecisionLimits,
        queue_dir: Option<PathBuf>,
    ) -> Arc<Self>
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        let queue_dir = queue_dir.unwrap_or_else(|| {
            let config_dir = store
                .path()
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            input_queue_dir(config_dir)
        });
        let clock: AgentSessionClock = Arc::new(clock);
        let ttl_secs = clamp_virtual_agent_session_ttl_secs(ttl_secs);
        let registry = Arc::new(Self {
            store: Arc::clone(&store),
            ttl_ms: ttl_secs.saturating_mul(1000),
            notify_on_waiting,
            history,
            clock,
            decision_limits,
            queue_dir,
            turns: Mutex::default(),
            turn_over: Condvar::new(),
            inner: Mutex::new(Inner {
                rings: HashMap::new(),
                tasks: HashMap::new(),
                hook_trails: HashMap::new(),
                calls: HashMap::new(),
                dedup: HashMap::new(),
                workspaces: HashMap::new(),
                activity: HashMap::new(),
                next_subscriber: 1,
                pending_decisions: HashMap::new(),
                input_history: HashMap::new(),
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
        for summary in machine.workspaces.iter().flat_map(|ws| &ws.agent_sessions) {
            if let Some(key) = reported_dedup_key(&machine, summary) {
                inner.dedup.entry(key).or_insert(summary.id);
            }
        }
        // Every previously active session is lost at boot/handoff, and even
        // ended/lost sessions have no host left to consume queued text. Purge
        // every queue and ack file rather than leaving sensitive text behind.
        if let Err(e) = clear_queue_dir(&self.queue_dir) {
            log::warn!("could not clear stale agent input queues at startup: {e}");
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

    pub fn input_queue_dir(&self) -> &Path {
        &self.queue_dir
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
        tell(&self.activity_sinks(), updates);
    }

    /// The same without waiting for whoever is told: a sink writes to a client,
    /// and one that reads nothing holds it up for seconds. It may arrive after
    /// a later revision, which the clients then leave alone.
    fn notify_activity_aside(&self, updates: Vec<(AgentSessionId, u64)>) {
        if updates.is_empty() {
            return;
        }
        let sinks = self.activity_sinks();
        if let Err(e) = std::thread::Builder::new()
            .name("agent-activity".into())
            .spawn(move || tell(&sinks, &updates))
        {
            log::warn!("could not announce agent session activity: {e}");
        }
    }

    fn activity_sinks(&self) -> Vec<ActivitySink> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.activity.values().cloned().collect()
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
        let mut active_inputs = HashSet::new();
        for ws in &machine.workspaces {
            for summary in &ws.agent_sessions {
                retained.insert(summary.id);
                if matches!(
                    summary.phase,
                    SessionPhase::Starting | SessionPhase::Running
                ) && summary.capabilities.input_channel
                {
                    active_inputs.insert(summary.id);
                }
                if expired_at(summary, self.ttl_ms, now_ms) {
                    expired.push(summary.id);
                }
            }
        }

        // A workspace deleted outside this registry takes its summaries,
        // rings, input queue files and receipt history with it.
        let stale: Vec<AgentSessionId> = inner
            .workspaces
            .iter()
            .filter(|(id, _)| !retained.contains(id))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            self.forget_history(id);
            self.remove_input_session_files(inner, id);
            remove_session_state(inner, id);
        }

        let mut removed = Vec::new();
        for id in expired {
            self.lift_subagents_locked(inner, id);
            match self.store.remove_agent_session(id, None) {
                Ok(_) => {
                    self.forget_history(id);
                    self.remove_input_session_files(inner, id);
                    remove_session_state(inner, id);
                    removed.push(id);
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        self.forget_history(id);
                        self.remove_input_session_files(inner, id);
                        remove_session_state(inner, id);
                    } else {
                        log::warn!("could not expire agent session {id}: {e}");
                    }
                }
            }
        }
        self.sweep_history(now_ms);
        self.sweep_input_queues_locked(inner, &active_inputs, now_ms);
        removed
    }

    /// Before the row of a subagent goes, put the ones it launched where it was.
    /// They may still be at work, and a row whose parent is gone belongs to no
    /// tab: nobody would be told that it waits.
    fn lift_subagents_locked(&self, inner: &mut Inner, id: AgentSessionId) {
        let Some(removed) = self.store.agent_session(id) else {
            return;
        };
        if removed.external_sub_id.is_none() {
            return;
        }
        let machine = self.store.machine();
        let below = machine
            .workspaces
            .iter()
            .flat_map(|ws| &ws.agent_sessions)
            .filter(|summary| summary.parent == Some(ParentRef::Session { id }));
        for summary in below {
            let mut summary = summary.clone();
            summary.parent = removed.parent.clone();
            summary.revision = summary.revision.saturating_add(1);
            let key = summary_dedup_key(&summary);
            if inner
                .dedup
                .get(&key)
                .is_some_and(|other| *other != summary.id)
            {
                continue;
            }
            let child = summary.id;
            match self
                .store
                .agent_session_upsert(summary.workspace, summary, None)
            {
                Ok(_) => {
                    inner.dedup.insert(key, child);
                }
                Err(e) => log::warn!("could not move agent session {child} up: {e}"),
            }
        }
    }

    fn remove_input_session_files(&self, inner: &mut Inner, id: AgentSessionId) {
        inner.input_history.remove(&id);
        if let Err(e) = remove_session_files(&self.queue_dir, id)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("could not remove input queue for agent session {id}: {e}");
        }
    }

    fn prune_history(history: &mut VecDeque<InputReceipt>) {
        while history.len() > MAX_INPUT_RECEIPTS_PER_SESSION {
            history.pop_front();
        }
    }

    fn set_receipt(
        inner: &mut Inner,
        id: AgentSessionId,
        message_id: &str,
        state: AgentSessionInputState,
        expires_at_ms: u64,
        acked_at_ms: Option<u64>,
    ) {
        let history = inner.input_history.entry(id).or_default();
        if let Some(receipt) = history
            .iter_mut()
            .find(|receipt| receipt.message_id == message_id)
        {
            // Acceptance is terminal and must not be overwritten by a later
            // expiry sweep.
            if receipt.state != AgentSessionInputState::Accepted {
                receipt.state = state;
            }
            if acked_at_ms.is_some() {
                receipt.acked_at_ms = acked_at_ms;
            }
            if expires_at_ms != 0 {
                receipt.expires_at_ms = expires_at_ms;
            }
        } else {
            history.push_back(InputReceipt {
                message_id: message_id.to_string(),
                state,
                expires_at_ms,
                acked_at_ms,
            });
        }
        Self::prune_history(history);
    }

    fn reconcile_input_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        now_ms: u64,
    ) -> std::io::Result<Option<AgentSessionInputQueue>> {
        let mut queue = match load_queue(&self.queue_dir, id) {
            Ok(Some(queue)) => queue,
            Ok(None) => {
                let _ = remove_ack_file(&self.queue_dir, id);
                return Ok(None);
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::InvalidData
                    || e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                // Never log file contents: only the failure class.
                log::warn!("ignoring unreadable input queue for agent session {id}: {e}");
                let _ = remove_session_files(&self.queue_dir, id);
                inner.input_history.remove(&id);
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let before = queue.clone();
        // Expiry wins over ack: an item past its deadline is Expired even if
        // a forged or racing ack names it, and its id never becomes Accepted.
        let expired = purge_expired(&mut queue, now_ms);
        for message_id in expired {
            Self::set_receipt(
                inner,
                id,
                &message_id,
                AgentSessionInputState::Expired,
                0,
                None,
            );
        }
        match load_ack(&self.queue_dir, id) {
            Ok(Some(ack)) => {
                if ack.session_id != queue.session_id || ack.channel_id != queue.channel_id {
                    let _ = remove_ack_file(&self.queue_dir, id);
                } else {
                    let queued_expiry: HashMap<String, u64> = queue
                        .items
                        .iter()
                        .map(|item| (item.message_id.clone(), item.expires_at_ms))
                        .collect();
                    let (removed, acked) = apply_ack(&mut queue, &ack);
                    let ack_times: HashMap<String, u64> = acked.into_iter().collect();
                    // Only an id still present in this channel's queue can
                    // become Accepted. Replayed, forged, unknown or already
                    // expired ids in an ack file are ignored, so a stale ack
                    // can never manufacture acceptance or overwrite Expired.
                    for message_id in removed {
                        let acked_at = ack_times.get(&message_id).copied();
                        let expires = queued_expiry.get(&message_id).copied().unwrap_or(0);
                        Self::set_receipt(
                            inner,
                            id,
                            &message_id,
                            AgentSessionInputState::Accepted,
                            expires,
                            acked_at,
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::InvalidData
                    || e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                log::warn!("ignoring unreadable input ack for agent session {id}: {e}");
                let _ = remove_ack_file(&self.queue_dir, id);
            }
            Err(e) => {
                log::warn!("could not read input ack for agent session {id}: {e}");
            }
        }
        if queue != before {
            if queue.items.is_empty() {
                remove_session_files(&self.queue_dir, id)?;
            } else {
                write_queue(&self.queue_dir, &queue)?;
            }
        }
        Ok(Some(queue))
    }

    fn sweep_input_queues_locked(
        &self,
        inner: &mut Inner,
        active: &HashSet<AgentSessionId>,
        now_ms: u64,
    ) {
        let active_seen = match cleanup_inactive_files(&self.queue_dir, active) {
            Ok(seen) => seen,
            Err(e) => {
                log::warn!("could not sweep agent input queue directory: {e}");
                return;
            }
        };
        for id in active_seen {
            if !active.contains(&id) {
                continue;
            }
            if let Err(e) = self.reconcile_input_locked(inner, id, now_ms) {
                log::warn!("could not reconcile input queue for agent session {id}: {e}");
            }
        }
        // Drop receipt history for sessions that no longer advertise a
        // channel or are gone.
        inner.input_history.retain(|id, _| active.contains(id));
    }

    /// The lock for a report that may make a row, and with it the repository
    /// that `cwd` is in, for the place of a new row. `cwd` is `None` when the
    /// report makes none, or says itself where that goes.
    ///
    /// The repository is read off a disk that may be slow, or gone, while every
    /// other report, every answer, the sweep and a handoff want this lock. So it
    /// is read without the lock, and only for a row that is not there; whether
    /// it still is not is looked at again afterwards. Meanwhile the turn keeps
    /// the other reports about the row back. An end among them would find
    /// nothing to end, and then the start would make a row that never does.
    fn lock_for_row(
        &self,
        host: &dyn Host,
        key: AgentSessionDedupKey,
        id: Option<AgentSessionId>,
        cwd: Option<&str>,
        now: u64,
    ) -> RowLock<'_> {
        let turn = self.take_turn((key, id));
        let mut home = None;
        let mut unread = cwd.filter(|cwd| !cwd.trim().is_empty());
        loop {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.sweep_locked(&mut inner, now);
            let found = inner.dedup.get(&turn.row.0).copied();
            let there = |id| self.store.agent_session(id).is_some();
            if found.is_some_and(there) || id.is_some_and(there) {
                return RowLock { inner, home, turn };
            }
            let Some(cwd) = unread.take() else {
                return RowLock { inner, home, turn };
            };
            drop(inner);
            home = crate::core::git::probe_home(host, Path::new(cwd))
                .map(|home| home.to_string_lossy().into_owned());
        }
    }

    /// The lock for a report that names its row by id. A trace chooses the id of
    /// its row before there is one, so what it and its agent report can be here
    /// while the start that makes the row still is not through.
    fn lock_after_start(&self, id: AgentSessionId) -> MutexGuard<'_, Inner> {
        drop(self.wait_for_turns(|row| row.1 == Some(id)));
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take_turn(&self, row: ReportedRow) -> Turn<'_> {
        let same = |other: &ReportedRow| other.0 == row.0 || row.1.is_some() && other.1 == row.1;
        let mut turns = self.wait_for_turns(same);
        turns.push(row.clone());
        drop(turns);
        Turn {
            registry: self,
            row,
        }
    }

    fn wait_for_turns(
        &self,
        same: impl Fn(&ReportedRow) -> bool,
    ) -> MutexGuard<'_, Vec<ReportedRow>> {
        let turns = self.turns.lock().unwrap_or_else(|e| e.into_inner());
        self.turn_over
            .wait_while(turns, |turns| turns.iter().any(&same))
            .unwrap_or_else(|e| e.into_inner())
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
                let key = identity
                    .normalize()
                    .map_err(|e| AgentSessionError::invalid(e.to_string()))?
                    .dedup_key();
                let makes_row = id.is_none() || reported_by == ReportedBy::Trace;
                let placed = project_root
                    .as_ref()
                    .is_some_and(|root| !root.trim().is_empty());
                let row_cwd = cwd.as_deref().filter(|_| makes_row && !placed);
                let RowLock {
                    turn,
                    mut inner,
                    home,
                } = self.lock_for_row(host, key, id, row_cwd, now);
                let ack = match id {
                    Some(id) => {
                        match self.start_with_id_locked(
                            &mut inner,
                            id,
                            identity.clone(),
                            title.clone(),
                            cwd.clone(),
                            project_root.clone(),
                            group.clone(),
                            resumable,
                            capabilities.clone(),
                            now,
                            &mut notifications,
                        ) {
                            Ok(ack) => ack,
                            // A trace may reserve its session id before
                            // spawning the child so the child's input channel
                            // env names the row Start will create. Only trace
                            // may create with a chosen id; every other client
                            // keeps the existing update-only id semantics.
                            Err(AgentSessionError::NotFound(_))
                                if reported_by == ReportedBy::Trace
                                    && self.store.agent_session(id).is_none() =>
                            {
                                self.start_resolve_locked(
                                    &mut inner,
                                    home,
                                    identity,
                                    title,
                                    cwd,
                                    project_root,
                                    group,
                                    workspace,
                                    resumable,
                                    capabilities,
                                    reported_by,
                                    Some(id),
                                    now,
                                    &mut notifications,
                                )?
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    None => self.start_resolve_locked(
                        &mut inner,
                        home,
                        identity,
                        title,
                        cwd,
                        project_root,
                        group,
                        workspace,
                        resumable,
                        capabilities,
                        reported_by,
                        None,
                        now,
                        &mut notifications,
                    )?,
                };
                if ack.applied || ack.created {
                    self.persist_history_locked(&inner, ack.id);
                }
                drop(inner);
                drop(turn);
                ack
            }
            AgentSessionReport::Event {
                id,
                event,
                reported_by,
            } => {
                let mut inner = self.lock_after_start(id);
                self.sweep_locked(&mut inner, now);
                let ack = self.event_locked(
                    &mut inner,
                    id,
                    event,
                    None,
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
            AgentSessionReport::End {
                id,
                outcome,
                message,
                reported_by,
            } => {
                let mut inner = self.lock_after_start(id);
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
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.dedup.get(&normalized.dedup_key()).copied()
    }

    /// Find the main virtual session a subagent belongs under: a row
    /// whose external_id is the subagent's session_id and which is not itself a
    /// subagent row. Active rows win over ended/lost ones, then the newest.
    pub fn find_parent_session(&self, external_id: &str) -> Option<AgentSessionId> {
        let needle = external_id.trim();
        if needle.is_empty() {
            return None;
        }
        self.newest_row(|summary| {
            summary.external_sub_id.is_none()
                && summary
                    .external_id
                    .as_deref()
                    .is_some_and(|id| id.trim() == needle)
        })
        .map(|summary| summary.id)
    }

    /// The row of the subagent a report is about, in whatever pane that is: for
    /// an agent whose reports do not say which pane they come from.
    pub fn find_subagent(&self, payload: &HookPayload) -> Option<AgentSessionSummary> {
        let session_id = payload.session_id.as_deref()?;
        let sub_id = payload.agent_id.as_deref()?;
        let agent = normalize_agent_key(&payload.agent_key);
        self.newest_row(|summary| {
            summary.external_sub_id.as_deref() == Some(sub_id)
                && summary.external_id.as_deref() == Some(session_id)
                && summary.agent == agent
        })
    }

    /// Whether a row waits for an answer to what this notification repeats
    /// ([`HookPayload::repeats_a_request`]). One that names no subagent can be
    /// about any of its session.
    pub fn asks_already(&self, notification: &HookPayload) -> bool {
        let Some(session_id) = notification.session_id.as_deref() else {
            return false;
        };
        let agent = normalize_agent_key(&notification.agent_key);
        let sub_id = notification.agent_id.as_deref();
        self.newest_row(|summary| {
            asks(summary)
                && summary.external_id.as_deref() == Some(session_id)
                && summary.agent == agent
                && (sub_id.is_none() || summary.external_sub_id.as_deref() == sub_id)
        })
        .is_some()
    }

    /// Whether a subagent of this session of Claude's waits for an answer in
    /// this pane. Another pane can have the same session open.
    pub fn a_subagent_asks(&self, pane: u64, session_id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let trails = &inner.hook_trails;
        self.newest_row(|summary| {
            asks(summary)
                && summary.agent == "claude"
                && summary.external_id.as_deref() == Some(session_id)
                && summary.external_sub_id.is_some()
                && trails
                    .get(&summary.id)
                    .is_some_and(|trail| trail.pane == pane)
        })
        .is_some()
    }

    /// A report about the subagent of a row, when no pane is there to take it.
    pub fn report_to_row(&self, row: AgentSessionSummary, payload: &HookPayload, host: &dyn Host) {
        let Some(parent) = row.parent else {
            return;
        };
        let child = HookChildRoute {
            pane: None,
            parent,
            agent: row.agent,
            external_id: row.external_id,
            external_sub_id: row.external_sub_id,
            title: payload.agent_type.clone(),
            cwd: payload.cwd.clone(),
        };
        if let Err(error) = self.apply_hook_child(&child, &plan_hook_session(payload), host) {
            log::debug!("dropped a report about a subagent without a pane: {error}");
        }
    }

    /// Of the rows that match, an active one before an ended or lost one, then
    /// the newest.
    fn newest_row(
        &self,
        matches: impl Fn(&AgentSessionSummary) -> bool,
    ) -> Option<AgentSessionSummary> {
        self.store
            .machine()
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.agent_sessions)
            .filter(|summary| matches(summary))
            .min_by_key(|summary| {
                (
                    matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost),
                    std::cmp::Reverse(summary.last_activity_at),
                    summary.id,
                )
            })
            .cloned()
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
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let key = identity.dedup_key();
        let cwd = child.cwd.as_deref().filter(|_| makes_row(child, plan));
        // One report is one step: a second one about the same subagent, sent
        // by another hook process, comes before or after all of it.
        let RowLock {
            turn,
            mut inner,
            home,
        } = self.lock_for_row(host, key.clone(), None, cwd, now);
        let result = self.hook_plan_locked(
            &mut inner,
            child,
            identity,
            plan,
            capabilities,
            home,
            now,
            &mut notifications,
        );
        if let Some(id) = inner.dedup.get(&key).copied() {
            hook_trail(&mut inner, id, child, now);
        }
        // Also after an error: what came before it in the report is in the log.
        if let Some((id, _)) = notifications.last() {
            self.persist_history_locked(&inner, *id);
        }
        drop(inner);
        drop(turn);
        self.notify_activity(&notifications);
        result
    }

    /// Only ever changes the one row the report is about.
    #[allow(clippy::too_many_arguments)]
    fn hook_plan_locked(
        &self,
        inner: &mut Inner,
        child: &HookChildRoute,
        identity: AgentSessionIdentity,
        plan: &HookSessionPlan,
        capabilities: SessionCapabilities,
        home: Option<String>,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<(), AgentSessionError> {
        let by = Some(ReportedBy::Hook);
        let existing = inner.dedup.get(&identity.dedup_key()).copied();
        if existing.is_none() && !makes_row(child, plan) {
            return Ok(());
        }
        let phase_of = |id| self.store.agent_session(id).map(|summary| summary.phase);
        match plan {
            HookSessionPlan::Ignore => Ok(()),
            HookSessionPlan::Start { kind_title } => self
                .start_hook_child_locked(
                    inner,
                    identity,
                    kind_title.as_deref(),
                    child.cwd.clone(),
                    capabilities,
                    home,
                    now,
                    notifications,
                )
                .map(|_| ()),
            HookSessionPlan::Events {
                events,
                create_if_missing,
                asks,
            } => {
                // What would create a row also wakes one that has ended or was
                // lost. An agent waits for the hooks that report these, so one
                // after the end is new work, unless this daemon hung meanwhile.
                // Codex says nothing else when a subagent that was done gets
                // more to do, and after a restart of this daemon nothing else
                // says that a subagent is still at work.
                let start = *create_if_missing
                    && existing.and_then(phase_of).is_none_or(|phase| {
                        matches!(phase, SessionPhase::Ended | SessionPhase::Lost)
                    });
                let id = if start {
                    self.start_hook_child_locked(
                        inner,
                        identity,
                        child.title.as_deref(),
                        child.cwd.clone(),
                        capabilities,
                        home,
                        now,
                        notifications,
                    )?
                } else if let Some(id) = existing {
                    id
                } else {
                    return Ok(());
                };
                for event in events {
                    let asks = asks.as_ref();
                    self.event_locked(inner, id, event.clone(), asks, by, now, notifications)?;
                }
                Ok(())
            }
            HookSessionPlan::CallsOver => {
                let Some(id) = existing else {
                    return Ok(());
                };
                if let Some(calls) = inner.calls.get_mut(&id) {
                    calls.batch_over();
                }
                self.settle_wait_locked(inner, id, now, notifications)
            }
            HookSessionPlan::End { outcome, reply } => {
                let Some(id) = existing else {
                    return Ok(());
                };
                // A lost row takes no reply, and this one is not lost after all.
                if reply.is_some() && phase_of(id) == Some(SessionPhase::Lost) {
                    self.start_hook_child_locked(
                        inner,
                        identity,
                        None,
                        child.cwd.clone(),
                        capabilities,
                        home,
                        now,
                        notifications,
                    )?;
                }
                // The result may already be there, handed back by a tool.
                if let Some(text) = reply
                    && !last_reply_is(inner, id, text)
                {
                    let event = AgentSessionEventKind::Reply { text: text.clone() };
                    self.event_locked(inner, id, event, None, by, now, notifications)?;
                }
                self.end_locked(inner, id, *outcome, None, by, now, notifications)?;
                Ok(())
            }
        }
    }

    /// `Start` for a row a hook reports about. `kind_title` only says what kind
    /// of agent it is, so it names a row without a name and leaves a name alone,
    /// which `Start`'s own title does not.
    #[allow(clippy::too_many_arguments)]
    fn start_hook_child_locked(
        &self,
        inner: &mut Inner,
        identity: AgentSessionIdentity,
        kind_title: Option<&str>,
        cwd: Option<String>,
        capabilities: SessionCapabilities,
        home: Option<String>,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionId, AgentSessionError> {
        let title = kind_title
            .filter(|_| {
                inner
                    .dedup
                    .get(&identity.dedup_key())
                    .and_then(|id| self.store.agent_session(*id))
                    .is_none_or(|summary| title_is_unset(&summary))
            })
            .map(|kind| numbered_title(&self.store.machine(), identity.parent.as_ref(), kind));
        self.start_resolve_locked(
            inner,
            home,
            identity,
            title,
            cwd,
            None,
            None,
            None,
            false,
            capabilities,
            ReportedBy::Hook,
            None,
            now,
            notifications,
        )
        .map(|ack| ack.id)
    }

    /// Give a subagent's row what its launch says and its own reports do not:
    /// a name, the task, and the subagent that launched it when one did
    /// (`caller_sub_id`). The launch and the subagent's own start come from two
    /// hook processes, so either may be here first; a launch that is first
    /// creates the row. A row that has ended is described but not woken, and one
    /// that has not is ended by a launch that says the subagent is over: not
    /// every subagent of Claude's reports that itself.
    pub fn apply_hook_launch(
        &self,
        child: &HookChildRoute,
        caller_sub_id: Option<&str>,
        launch: &HookLaunch,
        host: &dyn Host,
    ) -> Result<(), AgentSessionError> {
        let identity = child
            .normalized_identity()
            .map_err(|e| AgentSessionError::invalid(e.to_string()))?;
        let now = (self.clock)();
        let mut notifications = Vec::new();
        // What the subagent's own reports are looked up by.
        let reported_key = identity.dedup_key();
        let cwd = child.cwd.as_deref().filter(|_| launch.running);
        let RowLock {
            turn,
            mut inner,
            home,
        } = self.lock_for_row(host, reported_key.clone(), None, cwd, now);
        let caller = caller_sub_id
            .and_then(|sub_id| {
                let caller = AgentSessionIdentity {
                    external_sub_id: Some(sub_id.to_string()),
                    ..identity.clone()
                };
                let key = caller.normalize().ok()?.dedup_key();
                inner.dedup.get(&key).copied()
            })
            .map(|id| ParentRef::Session { id });
        let task = launch.task.as_ref().map(|text| SessionTask {
            text: text.clone(),
            launched: true,
        });

        let Some(id) = inner.dedup.get(&reported_key).copied() else {
            if !launch.running {
                return Ok(());
            }
            let ack = self.start_resolve_locked(
                &mut inner,
                home,
                AgentSessionIdentity {
                    parent: caller.or_else(|| identity.parent.clone()),
                    ..identity
                },
                launch.name.clone(),
                child.cwd.clone(),
                None,
                None,
                None,
                false,
                SessionCapabilities::default(),
                ReportedBy::Hook,
                None,
                now,
                &mut notifications,
            )?;
            inner.dedup.insert(reported_key, ack.id);
            if let Some(trail) = hook_trail(&mut inner, ack.id, child, now) {
                trail.in_background = true;
            }
            if let Some(task) = task {
                inner.tasks.insert(ack.id, task);
            }
            self.persist_history_locked(&inner, ack.id);
            drop(inner);
            drop(turn);
            self.notify_activity(&notifications);
            return Ok(());
        };

        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let before = summary.clone();
        if let Some(name) = &launch.name {
            summary.title = name.clone();
        }
        if caller.is_some()
            && caller != summary.parent
            && validate_parent_cycle(&self.store.machine(), Some(id), caller.as_ref()).is_ok()
        {
            summary.parent = caller;
        }
        let new_key = summary_dedup_key(&summary);
        if inner.dedup.get(&new_key).is_some_and(|other| *other != id) {
            return Err(AgentSessionError::invalid(
                "agent session identity collision",
            ));
        }
        if let Some(trail) = hook_trail(&mut inner, id, child, now) {
            trail.in_background = launch.running;
        }
        let new_task = task.filter(|task| inner.tasks.get(&id).is_none_or(|known| known != task));
        if summary != before || new_task.is_some() {
            // Not activity: the subagent did nothing, there is more to say
            // about it.
            summary.revision = summary.revision.saturating_add(1);
            self.store
                .agent_session_upsert(summary.workspace, summary.clone(), None)
                .map_err(|e| AgentSessionError::internal(e.to_string()))?;
            inner.dedup.insert(new_key, id);
            if let Some(task) = new_task {
                inner.tasks.insert(id, task);
            }
            notifications.push((id, summary.revision));
        }
        let ended = if launch.finished && is_active(summary.phase) {
            self.end_silent_locked(&mut inner, id, now, &mut notifications)
        } else {
            Ok(())
        };
        drop(inner);
        drop(turn);
        self.notify_activity(&notifications);
        ended
    }

    /// End the subagents that are over by what the agent of their session says
    /// in this pane ([`HookPayload::session_background`]), for those that do not
    /// say so themselves: Claude's `web-fetch` reports its calls and nothing
    /// else, and one that was interrupted may not report either.
    ///
    /// The same session can be open in another pane, and has subagents of its
    /// own there: only one whose reports come from this pane is meant. One that
    /// was heard of after the list was made is not over either: it may have
    /// been launched since.
    ///
    /// A subagent that another one waits for is at work and not on the list. So
    /// while anything is, only a subagent that would be there is over: one whose
    /// launch said that it runs in the background. The rest waits for the end
    /// of a turn that leaves nothing running. One ended too early is woken by
    /// its next call.
    pub fn end_finished_subagents(&self, pane: u64, payload: &HookPayload) {
        let (Some((background, at_ms)), Some(session_id)) =
            (payload.session_background(), payload.session_id.as_deref())
        else {
            return;
        };
        let agent = normalize_agent_key(&payload.agent_key);
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now);
        let over: Vec<_> = self
            .store
            .machine()
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.agent_sessions)
            .filter(|row| {
                is_active(row.phase)
                    && row.agent == agent
                    && row.external_id.as_deref() == Some(session_id)
                    && row
                        .external_sub_id
                        .as_ref()
                        .zip(inner.hook_trails.get(&row.id))
                        .is_some_and(|(sub_id, trail)| {
                            trail.pane == pane
                                && trail.at_ms.saturating_add(BACKGROUND_LIST_LEEWAY_MS) < at_ms
                                && (background.is_empty()
                                    || trail.in_background && !background.contains(sub_id))
                        })
            })
            .map(|row| row.id)
            .collect();
        for id in over {
            if let Err(error) = self.end_silent_locked(&mut inner, id, now, &mut notifications) {
                log::warn!("could not end agent session {id}, which is over: {error}");
            }
        }
        drop(inner);
        self.notify_activity(&notifications);
    }

    /// The end of a subagent that did not report it, with nothing to say about
    /// how it went. Nothing for a row that has ended.
    fn end_silent_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<(), AgentSessionError> {
        let by = Some(ReportedBy::Hook);
        let ack = self.end_locked(
            inner,
            id,
            SessionOutcome::Unknown,
            None,
            by,
            now,
            notifications,
        )?;
        if ack.applied {
            self.persist_history_locked(inner, id);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_resolve_locked(
        &self,
        inner: &mut Inner,
        home: Option<String>,
        identity: AgentSessionIdentity,
        title: Option<String>,
        cwd: Option<String>,
        project_root: Option<String>,
        group: Option<SessionGroup>,
        workspace: Option<WorkspaceId>,
        resumable: bool,
        capabilities: SessionCapabilities,
        reported_by: ReportedBy,
        preferred_id: Option<AgentSessionId>,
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
                if inner
                    .tasks
                    .get(&existing_id)
                    .is_some_and(|task| !task.launched)
                {
                    inner.tasks.remove(&existing_id);
                }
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
            home,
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

        let id = preferred_id.unwrap_or_else(AgentSessionId::new);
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
            // All of them: a row that moved is found by two.
            inner.dedup.retain(|_, row| *row != id);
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

    /// `asks` is the call that a `Waiting` is about, where a hook told.
    #[allow(clippy::too_many_arguments)]
    fn event_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        event: AgentSessionEventKind,
        asks: Option<&AskedCall>,
        reported_by: Option<ReportedBy>,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<AgentSessionReportAck, AgentSessionError> {
        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        let mut ring = inner.rings.remove(&id).unwrap_or_default();
        let waited_for = summary
            .waiting
            .as_ref()
            .and_then(|waiting| waiting.request_id.clone());
        let result = summary.apply_event(&mut ring, &event, now, reported_by);
        if result.applied {
            let calls = inner.calls.entry(id).or_default();
            calls.follow(&event, asks, summary.waiting.as_ref(), now);
            if matches!(event, AgentSessionEventKind::Activity { .. })
                && let Some(request) = open_request(inner, id, waited_for.as_deref())
            {
                summary.status = AgentStatus::Waiting;
                summary.waiting = Some(request);
            }
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                inner.rings.insert(id, ring);
                return Err(AgentSessionError::internal(e.to_string()));
            }
            reconcile_pending_for_summary_locked(inner, &summary);
            if let AgentSessionEventKind::Prompt { text } = &event {
                let text = normalize_prompt(text);
                if !text.trim().is_empty() {
                    inner.tasks.entry(id).or_insert(SessionTask {
                        text,
                        launched: false,
                    });
                }
            }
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

    /// Have the row stop to show a request that a hook reported and that no call
    /// waits for any more, after its calls were told of something that is not in
    /// its log. Nothing for a row that does not wait.
    fn settle_wait_locked(
        &self,
        inner: &mut Inner,
        id: AgentSessionId,
        now: u64,
        notifications: &mut Vec<(AgentSessionId, u64)>,
    ) -> Result<(), AgentSessionError> {
        let Some(mut summary) = self.store.agent_session(id) else {
            return Ok(());
        };
        if !is_active(summary.phase)
            || summary.status != AgentStatus::Waiting
            || summary.reported_by != ReportedBy::Hook
        {
            return Ok(());
        }
        let shown = summary.waiting.as_ref();
        let shown = shown.and_then(|waiting| waiting.request_id.as_deref());
        let open = open_request(inner, id, shown);
        if open.is_none() || open != summary.waiting {
            summary.status = match open {
                Some(_) => AgentStatus::Waiting,
                None => AgentStatus::Working,
            };
            summary.waiting = open;
            summary.current = None;
            summary.last_activity_at = now;
            summary.revision = summary.revision.saturating_add(1);
            self.store
                .agent_session_upsert(summary.workspace, summary.clone(), None)
                .map_err(|e| AgentSessionError::internal(e.to_string()))?;
            notifications.push((id, summary.revision));
        }
        // Also one that the row does not show can be over.
        reconcile_pending_for_summary_locked(inner, &summary);
        Ok(())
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
            inner.calls.remove(&id);
            notifications.push((id, result.revision));
        }
        inner.rings.insert(id, ring);
        if result.applied || matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost) {
            self.remove_input_session_files(inner, id);
        }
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
        let operation = summary
            .waiting
            .as_ref()
            .and_then(|waiting| waiting.request_id.as_ref())
            .and_then(|request_id| inner.pending_decisions.get(request_id))
            .filter(|pending| pending.session_id == id)
            .and_then(|pending| {
                Some(RequestedOperation {
                    request_id: pending.request_id.clone(),
                    operation: pending.operation.clone()?,
                })
            });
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
            task: inner.tasks.get(&id).map(|task| task.text.clone()),
            operation,
        })
    }

    /// A host reports that it is ready to consume session input. The summary's
    /// `capabilities.input_channel` is the single source of truth the daemon
    /// and UI consult before accepting or showing input.
    ///
    /// Not for a row of an agent that has none ([`may_read_session_input`]),
    /// which a `tty7 trace` from before that rule still tells of one.
    pub fn register_input_capability(
        &self,
        id: AgentSessionId,
        version: u32,
    ) -> Result<AgentSessionInputCapabilityAck, AgentSessionError> {
        if version != AGENT_SESSION_INPUT_PROTOCOL_VERSION {
            return Err(AgentSessionError::invalid(format!(
                "unsupported input channel version {version}; expected {AGENT_SESSION_INPUT_PROTOCOL_VERSION}"
            )));
        }
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let mut inner = self.lock_after_start(id);
        self.sweep_locked(&mut inner, now);
        let Some(mut summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        if !matches!(
            summary.phase,
            SessionPhase::Starting | SessionPhase::Running
        ) {
            return Err(AgentSessionError::invalid(
                "agent session is not active; input channel cannot be enabled",
            ));
        }
        if !may_read_session_input(&summary.agent) {
            return Err(AgentSessionError::invalid(format!(
                "{} reads no session input; input channel cannot be enabled",
                summary.agent
            )));
        }
        prepare_queue_dir(&self.queue_dir).map_err(|e| {
            AgentSessionError::internal(format!("could not prepare input queue directory: {e}"))
        })?;
        if !summary.capabilities.input_channel {
            summary.capabilities.input_channel = true;
            summary.last_activity_at = now;
            summary.revision = summary.revision.saturating_add(1);
            if let Err(e) =
                self.store
                    .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                return Err(AgentSessionError::internal(e.to_string()));
            }
            notifications.push((id, summary.revision));
        }
        let revision = summary.revision;
        let queue_dir = self.queue_dir.to_string_lossy().into_owned();
        drop(inner);
        self.notify_activity(&notifications);
        Ok(AgentSessionInputCapabilityAck {
            id,
            revision,
            enabled: true,
            protocol_version: AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            queue_dir,
            limits: AgentSessionInputLimits::default(),
        })
    }

    /// Queue raw user text for a host that reported `input_channel`.
    pub fn send_input(
        &self,
        id: AgentSessionId,
        text: &str,
    ) -> Result<AgentSessionInputAck, AgentSessionError> {
        let now = (self.clock)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now);
        let Some(summary) = self.store.agent_session(id) else {
            return Err(AgentSessionError::not_found());
        };
        if !matches!(
            summary.phase,
            SessionPhase::Starting | SessionPhase::Running
        ) {
            return Err(AgentSessionError::invalid(
                "agent session is not active; input cannot be queued",
            ));
        }
        if !summary.capabilities.input_channel {
            return Err(AgentSessionError::invalid(
                "agent session does not report an input channel",
            ));
        }
        let mut queue = match self.reconcile_input_locked(&mut inner, id, now) {
            Ok(Some(queue)) => queue,
            Ok(None) => AgentSessionInputQueue::new(id),
            Err(e) => {
                log::warn!("could not read input queue for agent session {id}: {e}");
                return Err(AgentSessionError::internal(format!(
                    "could not read input queue: {e}"
                )));
            }
        };
        let item = enqueue_item(&mut queue, text, now).map_err(|e| match e {
            AgentSessionInputQueueError::EmptyText
            | AgentSessionInputQueueError::TextTooLong { .. } => {
                AgentSessionError::invalid(e.to_string())
            }
            AgentSessionInputQueueError::QueueFull { .. }
            | AgentSessionInputQueueError::QueueTooLarge { .. } => {
                AgentSessionError::LimitExceeded {
                    message: e.to_string(),
                }
            }
        })?;
        if let Err(e) = write_queue(&self.queue_dir, &queue) {
            log::warn!("could not write input queue for agent session {id}: {e}");
            return Err(AgentSessionError::internal(format!(
                "could not write input queue: {e}"
            )));
        }
        Self::set_receipt(
            &mut inner,
            id,
            &item.message_id,
            AgentSessionInputState::Queued,
            item.expires_at_ms,
            None,
        );
        Ok(AgentSessionInputAck {
            id,
            message_id: item.message_id,
            created_at_ms: item.created_at_ms,
            expires_at_ms: item.expires_at_ms,
            queue_len: queue.items.len(),
        })
    }

    /// Read one submitted message's state. Receipts are in memory for the
    /// active process; a daemon restart clears both queues and receipts.
    pub fn input_status(
        &self,
        id: AgentSessionId,
        message_id: &str,
    ) -> Result<AgentSessionInputStatusReply, AgentSessionError> {
        if !crate::core::agent_input::is_valid_message_id(message_id) {
            return Err(AgentSessionError::invalid(
                "message_id must be a canonical UUID",
            ));
        }
        let now = (self.clock)();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, now);
        if self.store.agent_session(id).is_none() {
            return Err(AgentSessionError::not_found());
        }
        let queued = self
            .reconcile_input_locked(&mut inner, id, now)
            .ok()
            .flatten();
        let receipt = inner
            .input_history
            .get(&id)
            .and_then(|history| history.iter().find(|r| r.message_id == message_id))
            .cloned();
        let item = queued.as_ref().and_then(|queue| {
            queue
                .items
                .iter()
                .find(|item| item.message_id == message_id)
        });
        if let Some(item) = item {
            // A queued item is authoritative even if a stale receipt says
            // otherwise.
            let expires = Some(item.expires_at_ms);
            Self::set_receipt(
                &mut inner,
                id,
                message_id,
                AgentSessionInputState::Queued,
                item.expires_at_ms,
                None,
            );
            return Ok(AgentSessionInputStatusReply {
                id,
                message_id: message_id.to_string(),
                state: AgentSessionInputState::Queued,
                acked_at_ms: None,
                expires_at_ms: expires,
            });
        }
        match receipt {
            Some(receipt) => Ok(AgentSessionInputStatusReply {
                id,
                message_id: message_id.to_string(),
                state: receipt.state,
                acked_at_ms: receipt.acked_at_ms,
                expires_at_ms: (receipt.expires_at_ms != 0).then_some(receipt.expires_at_ms),
            }),
            None => Ok(AgentSessionInputStatusReply {
                id,
                message_id: message_id.to_string(),
                state: AgentSessionInputState::Unknown,
                acked_at_ms: None,
                expires_at_ms: None,
            }),
        }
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
        self.lift_subagents_locked(&mut inner, id);
        self.store.remove_agent_session(id, None).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AgentSessionError::not_found()
            } else {
                AgentSessionError::internal(e.to_string())
            }
        })?;
        self.forget_history(id);
        self.remove_input_session_files(&mut inner, id);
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
            self.remove_input_session_files(&mut inner, id);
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
                pending.expires_at_ms <= now_ms
                    || !self.pending_matches_store(&inner.calls, pending)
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

    fn pending_matches_store(
        &self,
        calls: &HashMap<AgentSessionId, OpenCalls>,
        pending: &PendingDecision,
    ) -> bool {
        let Some(summary) = self.store.agent_session(pending.session_id) else {
            return false;
        };
        request_is_open(calls, &summary, &pending.request_id, pending.kind)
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
        operation: Option<ToolOperation>,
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
        let deadline = Instant::now() + Duration::from_millis(effective_timeout);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.expire_pending_locked(&mut inner, now);
        if inner.pending_decisions.contains_key(request_id) {
            log::debug!("duplicate agent decision request_id rejected");
            return None;
        }
        let mut summary = self.store.agent_session(session_id)?;
        if !matches!(
            summary.phase,
            SessionPhase::Starting | SessionPhase::Running
        ) || !summary.capabilities.decision_via_hook
            || !agent_supports_hook_decisions(&summary.agent)
            || !request_is_open(&inner.calls, &summary, request_id, kind)
        {
            return None;
        }
        let own = || {
            let all = inner.pending_decisions.values();
            all.filter(|pending| pending.session_id == session_id)
        };
        if own().count() >= self.decision_limits.max_per_session
            || inner.pending_decisions.len() >= self.decision_limits.max_per_daemon
        {
            // The page shows this one, and none that was asked before it could
            // be answered there in the meantime. So the first of those is left
            // to the agent, which asks in its own window.
            let first = own().min_by_key(|pending| pending.created_at_ms);
            let Some(first) = first.map(|pending| pending.request_id.clone()) else {
                log::debug!(
                    "agent decision {} refused: pending limit reached",
                    request_id
                );
                return None;
            };
            if let Some(first) = inner.pending_decisions.remove(&first) {
                first.slot.resolve(None);
            }
        }
        // Whoever read the page since the session began to wait has not been
        // told what it waits for: a new revision has them read it again.
        let mut notifications = Vec::new();
        if operation.is_some() {
            summary.revision = summary.revision.saturating_add(1);
            match self
                .store
                .agent_session_upsert(summary.workspace, summary.clone(), None)
            {
                Ok(_) => notifications.push((session_id, summary.revision)),
                Err(e) => log::debug!("could not announce a decision for {session_id}: {e}"),
            }
        }
        let slot = Arc::new(DecisionSlot::default());
        let pending = PendingDecision {
            session_id,
            request_id: request_id.to_string(),
            kind,
            operation,
            source_pane,
            source_pid,
            created_at_ms: now,
            expires_at_ms: now.saturating_add(effective_timeout),
            slot: Arc::clone(&slot),
        };
        inner
            .pending_decisions
            .insert(request_id.to_string(), pending);
        drop(inner);
        // The caller is the thread the hook waits on, and from here on there
        // can be an answer for it.
        self.notify_activity_aside(notifications);
        Some(PendingDecisionWait {
            session_id,
            request_id: request_id.to_string(),
            deadline,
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
            HookEventName::PermissionRequest => waiting_kind(payload, WaitingKind::Permission),
            HookEventName::QuestionAsked => waiting_kind(payload, WaitingKind::Question),
            _ => return None,
        };
        let request_id = payload.request_id.as_deref()?;
        if validate_decision_request_id(request_id).is_err() {
            return None;
        }
        if !self.ensure_decision_capability(session_id) {
            return None;
        }
        // Claude asks for permission to ask a question once it has put the
        // question up. To allow that is to answer it, and there is no answer
        // here to pass on, so only a refusal is taken.
        let answers_it =
            payload.event == HookEventName::PermissionRequest && kind == WaitingKind::Question;
        let operation = payload.operation.clone().filter(|_| !answers_it);
        self.begin_decision_wait(session_id, request_id, kind, operation, pane_id, pid, 0)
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
        if let HookSessionPlan::Events { events, asks, .. } = plan_hook_session(payload) {
            let (by, asks) = (Some(ReportedBy::Hook), asks.as_ref());
            self.change_row(session_id, |inner, now, notifications| {
                for event in events {
                    self.event_locked(inner, session_id, event, asks, by, now, notifications)?;
                }
                Ok(())
            })?;
        }
        Ok(self.begin_pending_decision_from_hook(session_id, payload, pane_id, pid))
    }

    /// What Claude reports in the pane of such a row beside its requests. The
    /// row is somebody else's to report about, who may not know of a request
    /// that a hook put there: that one goes when the hooks say that it is over.
    pub fn follow_pane_hook(
        &self,
        pane_id: u64,
        payload: &HookPayload,
    ) -> Result<(), AgentSessionError> {
        if payload.agent != Some(CLIAgent::Claude)
            || matches!(
                payload.event,
                HookEventName::PermissionRequest
                    | HookEventName::QuestionAsked
                    | HookEventName::Notification
            )
        {
            return Ok(());
        }
        let Some(id) = self.find_pane_virtual_session(pane_id, payload) else {
            return Ok(());
        };
        self.change_row(id, |inner, now, notifications| {
            let calls = inner.calls.entry(id).or_default();
            match plan_hook_session(payload) {
                HookSessionPlan::Events { events, .. } => {
                    for event in &events {
                        calls.follow(event, None, None, now);
                    }
                }
                HookSessionPlan::CallsOver => calls.batch_over(),
                HookSessionPlan::Start { .. } | HookSessionPlan::End { .. } => {
                    *calls = OpenCalls::default();
                }
                HookSessionPlan::Ignore => return Ok(()),
            }
            // The request can be about a call whose start was not reported.
            if payload.event == HookEventName::ToolStart {
                return Ok(());
            }
            self.settle_wait_locked(inner, id, now, notifications)
        })
    }

    /// One step on a row that is there, with what has to follow a change.
    fn change_row(
        &self,
        id: AgentSessionId,
        change: impl FnOnce(
            &mut Inner,
            u64,
            &mut Vec<(AgentSessionId, u64)>,
        ) -> Result<(), AgentSessionError>,
    ) -> Result<(), AgentSessionError> {
        let now = (self.clock)();
        let mut notifications = Vec::new();
        let mut inner = self.lock_after_start(id);
        self.sweep_locked(&mut inner, now);
        let result = change(&mut inner, now, &mut notifications);
        if !notifications.is_empty() {
            self.persist_history_locked(&inner, id);
        }
        drop(inner);
        self.notify_activity(&notifications);
        result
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
                // A subagent's row names the same session, and is not who asks.
                summary.external_sub_id.is_none()
                    && summary.parent == Some(ParentRef::Pane { pane: pane_id })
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
    /// the summary. So is an Allow when not all of what it would approve could
    /// be shown; the request stays open, for a Deny or for the agent's own
    /// prompt. This is where that holds for every client, those from before
    /// there was anything to show included. An answer that comes right after
    /// one to another request of the session is refused in the same way.
    ///
    /// The waiting state is cleared only after the reply was persisted, and goes
    /// over to an earlier request that is still open. The activity notification
    /// lets every UI refresh from the authoritative summary rather than an
    /// optimistic local update.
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
            // Not since its hook waits for the answer: it is on the page before.
            let since = find_request(&inner.calls, &summary, request_id, kind)
                .map(|request| request.since_ms);
            let Some(since) = since else {
                if let Some(pending) = inner.pending_decisions.remove(request_id) {
                    pending.slot.resolve(None);
                }
                return Err(AgentSessionError::NotFound(
                    "decision request is no longer pending".to_string(),
                ));
            };
            let calls = inner.calls.get(&id);
            if calls.is_some_and(|calls| calls.just_answered_another(since, now)) {
                return Err(AgentSessionError::invalid(
                    "another request was answered a moment ago; read this one, then answer it",
                ));
            }
            if decision == AgentSessionDecision::Allow
                && !inner
                    .pending_decisions
                    .get(request_id)
                    .and_then(|pending| pending.operation.as_ref())
                    .is_some_and(|operation| operation.complete)
            {
                return Err(AgentSessionError::invalid(
                    "what the agent asks to do cannot be shown in full; answer it in the agent",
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
            // The row can show another request than the one that is answered,
            // and goes on to show one that is still open.
            if summary_waiting_matches(&summary, request_id, kind) {
                summary.waiting = open_request(&inner, id, None);
                summary.status = match summary.waiting {
                    Some(_) => AgentStatus::Waiting,
                    None => AgentStatus::Working,
                };
                summary.current = None;
            }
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
            if let Some(calls) = inner.calls.get_mut(&id) {
                calls.answered(request_id, now);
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
        let decision = wait.slot.wait(wait.deadline);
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
    inner.tasks.remove(&id);
    inner.hook_trails.remove(&id);
    inner.calls.remove(&id);
    inner.workspaces.remove(&id);
    inner.dedup.retain(|_, value| *value != id);
}

/// The key under which a subagent's own reports look for its row, when that is
/// not the row's own key: they name the parent of the outermost subagent of
/// their session, and know nothing of a row that moved under the subagent that
/// launched it. `None` as well when a row in between is gone, for then nothing
/// says where they come from.
fn reported_dedup_key(
    machine: &Machine,
    summary: &AgentSessionSummary,
) -> Option<AgentSessionDedupKey> {
    summary.external_sub_id.as_ref()?;
    let mut top = summary;
    let mut seen = HashSet::from([summary.id]);
    while let Some(ParentRef::Session { id }) = &top.parent {
        let above = machine.agent_session(*id)?;
        if above.external_sub_id.is_none()
            || above.agent != summary.agent
            || above.external_id != summary.external_id
        {
            break;
        }
        if !seen.insert(above.id) {
            return None;
        }
        top = above;
    }
    (top.id != summary.id).then(|| {
        let mut key = summary_dedup_key(summary);
        key.0 = top.parent.clone();
        key
    })
}

/// Whether the newest reply on record is this text already.
fn last_reply_is(inner: &Inner, id: AgentSessionId, text: &str) -> bool {
    let text = normalize_reply(text);
    inner.rings.get(&id).is_some_and(|ring| {
        ring.iter()
            .rev()
            .find_map(|entry| match &entry.event {
                AgentSessionEventKind::Reply { text } => Some(text),
                _ => None,
            })
            .is_some_and(|last| *last == text)
    })
}

/// `kind` as a title no other row under `parent` has: several subagents of one
/// kind are told apart by a number until their names are known. It comes first
/// because the sidebar cuts a title off at its end.
fn numbered_title(machine: &Machine, parent: Option<&ParentRef>, kind: &str) -> String {
    let taken: HashSet<&str> = machine
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.agent_sessions.iter())
        .filter(|summary| summary.parent.as_ref() == parent)
        .map(|summary| summary.title.as_str())
        .collect();
    let kind = normalize_title(kind);
    if !taken.contains(kind.as_str()) {
        return kind;
    }
    // One more number than there are titles, so one of them is free.
    (2..=taken.len() + 2)
        .map(|n| normalize_title(&format!("#{n} {kind}")))
        .find(|title| !taken.contains(title.as_str()))
        .unwrap_or(kind)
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

/// Whether the row shows a request, and not only that its agent waits.
fn asks(summary: &AgentSessionSummary) -> bool {
    is_active(summary.phase)
        && summary.status == AgentStatus::Waiting
        && summary
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.request_id.is_some())
}

/// A request that the user can still answer: the one the row shows, or one that
/// was asked before it and that a call still waits for.
fn find_request<'a>(
    calls: &'a HashMap<AgentSessionId, OpenCalls>,
    summary: &'a AgentSessionSummary,
    request_id: &str,
    kind: WaitingKind,
) -> Option<&'a WaitingSummary> {
    if summary_waiting_matches(summary, request_id, kind) {
        return summary.waiting.as_ref();
    }
    if !is_active(summary.phase) || summary.waiting.is_none() {
        return None;
    }
    let request = calls.get(&summary.id)?.request(request_id)?;
    (request.kind == kind).then_some(request)
}

fn request_is_open(
    calls: &HashMap<AgentSessionId, OpenCalls>,
    summary: &AgentSessionSummary,
    request_id: &str,
    kind: WaitingKind,
) -> bool {
    find_request(calls, summary, request_id, kind).is_some()
}

/// What a row waits for once a call has ended or a request is answered: still
/// what it shows, or else the last request before it that can be answered from
/// here. One that cannot may have been answered in the agent long ago.
fn open_request(inner: &Inner, id: AgentSessionId, shown: Option<&str>) -> Option<WaitingSummary> {
    let calls = inner.calls.get(&id)?;
    shown
        .and_then(|request_id| calls.request(request_id))
        .or_else(|| {
            calls.requests().find(|request| {
                request
                    .request_id
                    .as_ref()
                    .and_then(|request_id| inner.pending_decisions.get(request_id))
                    .is_some_and(|pending| pending.session_id == id)
            })
        })
        .cloned()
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
                && !request_is_open(&inner.calls, summary, &pending.request_id, pending.kind)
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

/// Note that a hook reported about this row, and give what is known from them.
/// `None` when the report came through no pane.
fn hook_trail<'a>(
    inner: &'a mut Inner,
    id: AgentSessionId,
    child: &HookChildRoute,
    now: u64,
) -> Option<&'a mut HookTrail> {
    let pane = child.pane?;
    let trail = inner.hook_trails.entry(id).or_insert(HookTrail {
        pane,
        at_ms: now,
        in_background: false,
    });
    trail.pane = pane;
    trail.at_ms = now;
    Some(trail)
}

/// Whether this report makes a row when it finds none.
fn makes_row(child: &HookChildRoute, plan: &HookSessionPlan) -> bool {
    match plan {
        HookSessionPlan::Start { .. } => true,
        // Only the start of a Codex subagent makes a row (`route_hook`). One
        // that reports something else without a row had it, and it expired.
        HookSessionPlan::Events {
            create_if_missing, ..
        } => {
            *create_if_missing
                && !(child.external_sub_id.is_some() && child.agent == CLIAgent::Codex.slug())
        }
        HookSessionPlan::CallsOver | HookSessionPlan::End { .. } | HookSessionPlan::Ignore => false,
    }
}

fn is_active(phase: SessionPhase) -> bool {
    matches!(phase, SessionPhase::Starting | SessionPhase::Running)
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
    cwd_repo_root: Option<String>,
    parent: Option<&ParentRef>,
    cwd: Option<&str>,
    explicit_project: Option<String>,
    explicit_group: Option<SessionGroup>,
) -> Result<(Option<String>, Option<SessionGroup>), AgentSessionError> {
    let cwd_repo_root = validate_optional_path(cwd_repo_root)?;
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
            | crate::daemon::control::ControlRequest::AgentSessionInputCapability { .. }
            | crate::daemon::control::ControlRequest::AgentSessionInput { .. }
            | crate::daemon::control::ControlRequest::AgentSessionInputStatus { .. }
    )
}

pub fn is_agent_session_decision_request(request: &crate::daemon::control::ControlRequest) -> bool {
    matches!(
        request,
        crate::daemon::control::ControlRequest::AgentSessionDecision { .. }
    )
}

/// Whether this is one of the text-input-channel requests, which additionally
/// require [`feature::AGENT_SESSION_INPUT`] on the connection.
pub fn is_agent_session_input_request(request: &crate::daemon::control::ControlRequest) -> bool {
    matches!(
        request,
        crate::daemon::control::ControlRequest::AgentSessionInputCapability { .. }
            | crate::daemon::control::ControlRequest::AgentSessionInput { .. }
            | crate::daemon::control::ControlRequest::AgentSessionInputStatus { .. }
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
mod parallel_call_tests;
#[cfg(test)]
mod slow_repo_tests;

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

    /// Claude in pane 42 of a fresh registry, reporting about its subagents the
    /// way its hooks do.
    struct Subagents {
        registry: Arc<AgentSessionRegistry>,
        store: Arc<MachineStore>,
        now: Arc<AtomicU64>,
        _dir: tempfile::TempDir,
    }

    impl Subagents {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let store = store_at(&dir);
            let ws = workspace(&store, "one");
            for pane in [42, 43, 44] {
                store
                    .tab_create(ws.id, None, PaneSeed::bare(pane), None, None)
                    .unwrap();
            }
            let now = Arc::new(AtomicU64::new(100));
            Self {
                registry: make_registry(Arc::clone(&store), 60, Arc::clone(&now)),
                store,
                now,
                _dir: dir,
            }
        }

        fn child(pane: u64, sub_id: &str) -> HookChildRoute {
            HookChildRoute {
                pane: Some(pane),
                parent: ParentRef::Pane { pane },
                agent: "claude".into(),
                external_id: Some("main".into()),
                external_sub_id: Some(sub_id.into()),
                title: Some("general-purpose".into()),
                cwd: None,
            }
        }

        fn apply(&self, pane: u64, sub_id: &str, plan: HookSessionPlan) {
            self.registry
                .apply_hook_child(&Self::child(pane, sub_id), &plan, &*LocalHost::shared())
                .unwrap();
        }

        fn start(&self, sub_id: &str) {
            self.apply(
                42,
                sub_id,
                HookSessionPlan::Start {
                    kind_title: Some("general-purpose".into()),
                },
            );
        }

        fn tool(&self, sub_id: &str, summary: &str) {
            self.apply(
                42,
                sub_id,
                HookSessionPlan::Events {
                    events: vec![AgentSessionEventKind::Activity {
                        phase: ActivityPhase::Start,
                        tool: Some("Bash".into()),
                        summary: summary.into(),
                        call: None,
                    }],
                    create_if_missing: true,
                    asks: None,
                },
            );
        }

        /// Claude itself in this pane, whose session is `session`. The list it
        /// may have was made at `at_ms`.
        fn main_says(
            &self,
            pane: u64,
            event: &str,
            session: &str,
            background: Option<(&[&str], u64)>,
        ) {
            let mut body = serde_json::json!({
                "event": event, "agent": "claude", "session_id": session,
            });
            if let Some((ids, at_ms)) = background {
                body["background"] = serde_json::json!({ "ids": ids, "at_ms": at_ms });
            }
            let payload =
                crate::core::agent_hook_route::parse_hook_payload(body.to_string().as_bytes())
                    .unwrap();
            self.registry.end_finished_subagents(pane, &payload);
        }

        fn stop(&self, sub_id: &str, reply: Option<&str>) {
            self.apply(
                42,
                sub_id,
                HookSessionPlan::End {
                    outcome: SessionOutcome::Unknown,
                    reply: reply.map(str::to_string),
                },
            );
        }

        fn launch(&self, sub_id: &str, by: Option<&str>, name: &str, running: bool) {
            let launch = HookLaunch {
                agent_id: sub_id.into(),
                name: Some(name.into()),
                task: Some(format!("the task of {name}")),
                running,
                finished: !running,
            };
            self.registry
                .apply_hook_launch(&Self::child(42, sub_id), by, &launch, &*LocalHost::shared())
                .unwrap();
        }

        fn rows(&self, sub_id: &str) -> Vec<AgentSessionSummary> {
            self.store
                .machine()
                .workspaces
                .iter()
                .flat_map(|ws| ws.agent_sessions.iter())
                .filter(|row| row.external_sub_id.as_deref() == Some(sub_id))
                .cloned()
                .collect()
        }

        fn row(&self, sub_id: &str) -> AgentSessionSummary {
            let mut rows = self.rows(sub_id);
            assert_eq!(rows.len(), 1, "one row for {sub_id}: {rows:#?}");
            rows.remove(0)
        }

        fn log(&self, sub_id: &str) -> AgentSessionLogReply {
            self.registry.log(self.row(sub_id).id, None).unwrap()
        }
    }

    #[test]
    fn a_launch_names_a_subagent_whichever_report_is_first() {
        let first = Subagents::new();
        first.start("a1");
        assert_eq!(first.row("a1").title, "general-purpose");
        assert_eq!(first.log("a1").task, None);
        let before = first.row("a1").revision;
        first.launch("a1", None, "Check the parser", true);
        assert!(first.row("a1").revision > before, "a reader asks again");

        let last = Subagents::new();
        last.launch("a1", None, "Check the parser", true);
        last.start("a1");

        for agents in [first, last] {
            agents.tool("a1", "make");
            let row = agents.row("a1");
            assert_eq!(row.title, "Check the parser");
            assert_eq!(row.parent, Some(ParentRef::Pane { pane: 42 }));
            assert_eq!(row.phase, SessionPhase::Running);
            let log = agents.log("a1");
            assert_eq!(log.task.as_deref(), Some("the task of Check the parser"));
            assert!(
                log.entries
                    .iter()
                    .all(|entry| !matches!(entry.event, AgentSessionEventKind::Prompt { .. })),
                "the task is beside the log, not in it"
            );
            // Told the same again, nothing changed.
            agents.launch("a1", None, "Check the parser", true);
            assert_eq!(agents.row("a1").revision, row.revision);
        }
    }

    #[test]
    fn a_subagent_that_is_over_is_named_but_not_woken() {
        let agents = Subagents::new();
        // In the foreground the launching tool returns after the subagent.
        agents.start("a1");
        agents.stop("a1", Some("done"));
        let ended = agents.row("a1");
        agents.now.store(500, Ordering::SeqCst);
        agents.launch("a1", None, "Check the parser", false);
        let row = agents.row("a1");
        assert_eq!(row.title, "Check the parser");
        assert_eq!(row.phase, SessionPhase::Ended);
        assert_eq!(row.ended_at, ended.ended_at);
        assert_eq!(row.last_activity_at, ended.last_activity_at);
        assert!(agents.log("a1").task.is_some());

        // Nothing is made up for one that was never seen, and is over.
        agents.launch("a2", None, "Gone", false);
        assert!(agents.rows("a2").is_empty());
    }

    /// Claude's `web-fetch` reports its calls and neither its start nor its end.
    #[test]
    fn a_launch_that_is_over_ends_a_subagent_that_did_not_say_so() {
        let agents = Subagents::new();
        agents.tool("a1", "https://example.com");
        assert_eq!(agents.row("a1").phase, SessionPhase::Running);
        agents.now.store(500, Ordering::SeqCst);
        agents.launch("a1", None, "Read the page", false);
        let row = agents.row("a1");
        assert_eq!(row.phase, SessionPhase::Ended);
        assert_eq!(row.outcome, Some(SessionOutcome::Unknown));
        assert_eq!((row.ended_at, row.current), (Some(500), None));
        assert_eq!(row.title, "Read the page");
        agents.registry.dismiss(row.id).unwrap();

        // A result that says neither changes nothing about that.
        agents.tool("a2", "https://example.com");
        let launch = HookLaunch {
            agent_id: "a2".into(),
            name: Some("Elsewhere".into()),
            task: None,
            running: false,
            finished: false,
        };
        agents
            .registry
            .apply_hook_launch(
                &Subagents::child(42, "a2"),
                None,
                &launch,
                &*LocalHost::shared(),
            )
            .unwrap();
        assert_eq!(agents.row("a2").title, "Elsewhere");
        assert_eq!(agents.row("a2").phase, SessionPhase::Running);
    }

    #[test]
    fn the_end_of_a_turn_ends_the_subagents_that_nothing_runs_for_any_more() {
        let agents = Subagents::new();
        let says = |event: &str, session: &str, background: Option<&[&str]>| {
            agents.main_says(42, event, session, background.map(|ids| (ids, 1_000)));
        };
        let phases = || ["a1", "a2", "a3"].map(|sub_id| agents.row(sub_id).phase);
        use SessionPhase::{Ended, Running};

        for sub_id in ["a1", "a2"] {
            agents.launch(sub_id, None, sub_id, true);
            agents.tool(sub_id, "make");
        }
        // One that `a2` launched and waits for: Claude does not list it, and
        // the launch is reported when it is over.
        agents.tool("a3", "make");
        assert_eq!(phases(), [Running, Running, Running]);

        // Nobody says anything about these.
        says("stop", "main", None);
        says("stop", "another", Some(&[]));
        says("session-end", "another", None);
        assert_eq!(phases(), [Running, Running, Running]);

        says("stop", "main", Some(&["a2"]));
        assert_eq!(phases(), [Ended, Running, Running]);
        let ended = agents.row("a1");
        assert_eq!(ended.outcome, Some(SessionOutcome::Unknown));
        says("stop", "main", Some(&["a2"]));
        assert_eq!(agents.row("a1").revision, ended.revision);

        // More to do for one that was over. It still is one that would be
        // listed.
        agents.tool("a1", "make install");
        assert_eq!(phases(), [Running, Running, Running]);
        says("stop", "main", Some(&["a2"]));
        assert_eq!(phases(), [Ended, Running, Running]);
        agents.tool("a1", "make install");
        says("stop", "main", Some(&[]));
        assert_eq!(phases(), [Ended, Ended, Ended]);

        // Another agent can have a session of the same name.
        let codex = HookChildRoute {
            agent: "codex".into(),
            ..Subagents::child(42, "c1")
        };
        let start = HookSessionPlan::Start { kind_title: None };
        agents
            .registry
            .apply_hook_child(&codex, &start, &*LocalHost::shared())
            .unwrap();
        agents.tool("a3", "make install");
        says("session-end", "main", None);
        assert_eq!(phases(), [Ended, Ended, Ended]);
        assert_eq!(agents.row("c1").phase, SessionPhase::Starting);
    }

    /// The report of a turn's end can arrive after that of a launch that
    /// happened later.
    #[test]
    fn a_list_says_nothing_about_a_subagent_that_was_heard_of_since() {
        let agents = Subagents::new();
        let phases = || ["a1", "a2"].map(|sub_id| agents.row(sub_id).phase);
        let lists = |ids: &[&str], at_ms: u64| {
            agents.main_says(42, "stop", "main", Some((ids, at_ms)));
        };
        const LEEWAY: u64 = BACKGROUND_LIST_LEEWAY_MS;
        use SessionPhase::{Ended, Running};

        // `a1` waits for `a2`, and then no longer: `a2` goes on in the
        // background.
        agents.launch("a1", None, "a1", true);
        agents.tool("a1", "make");
        agents.tool("a2", "make");
        agents.now.store(200, Ordering::SeqCst);
        agents.launch("a2", Some("a1"), "a2", true);
        assert_eq!(phases(), [Running, Running]);
        lists(&["a1"], 150);
        lists(&["a1"], 200 + LEEWAY);
        lists(&[], 100 + LEEWAY);
        assert_eq!(phases(), [Running, Running]);
        lists(&["a1"], 201 + LEEWAY);
        assert_eq!(phases(), [Running, Ended]);

        // Woken again, by a call that is later than the list.
        agents.now.store(2_000, Ordering::SeqCst);
        agents.tool("a2", "make install");
        lists(&["a1"], 2_000);
        assert_eq!(phases(), [Running, Running]);

        // Nothing goes on under the id of a session that has ended.
        agents.main_says(42, "session-end", "main", None);
        assert_eq!(phases(), [Ended, Ended]);
    }

    /// One session can be open in two panes, and is at work in both.
    #[test]
    fn what_ends_in_one_pane_leaves_the_subagents_in_another_alone() {
        let agents = Subagents::new();
        let phases = || ["a1", "a2", "a3"].map(|sub_id| agents.row(sub_id).phase);
        use SessionPhase::{Ended, Running, Starting};

        agents.launch("a1", None, "a1", true);
        agents.tool("a1", "make");
        // What a row hangs under does not say where its reports come from.
        let host = LocalHost::shared();
        let nested = HookChildRoute {
            parent: ParentRef::Session {
                id: agents.row("a1").id,
            },
            ..Subagents::child(43, "a2")
        };
        let start = HookSessionPlan::Start { kind_title: None };
        agents
            .registry
            .apply_hook_child(&nested, &start, &*host)
            .unwrap();
        // And nobody speaks for one that is reported through no pane.
        let without = HookChildRoute {
            pane: None,
            ..Subagents::child(42, "a3")
        };
        agents
            .registry
            .apply_hook_child(&without, &start, &*host)
            .unwrap();
        assert_eq!(phases(), [Running, Starting, Starting]);

        for (event, background) in [
            ("stop", Some((&["other"][..], 1_000))),
            ("stop", Some((&[][..], 1_000))),
            ("session-end", None),
        ] {
            agents.main_says(44, event, "main", background);
            assert_eq!(phases(), [Running, Starting, Starting], "{event}");
        }
        agents.main_says(43, "stop", "main", Some((&[], 1_000)));
        assert_eq!(phases(), [Running, Ended, Starting]);
        agents.main_says(42, "session-end", "main", None);
        assert_eq!(phases(), [Ended, Ended, Starting]);
    }

    /// What tells that a subagent would be listed is the launch, with or
    /// without a task in it, before or after its first call.
    #[test]
    fn a_launch_without_a_task_still_says_that_a_subagent_is_in_the_background() {
        for launch_is_first in [true, false] {
            let agents = Subagents::new();
            let launch = |running: bool| {
                let launch = HookLaunch {
                    agent_id: "a1".into(),
                    name: None,
                    task: None,
                    running,
                    finished: false,
                };
                agents
                    .registry
                    .apply_hook_launch(
                        &Subagents::child(42, "a1"),
                        None,
                        &launch,
                        &*LocalHost::shared(),
                    )
                    .unwrap();
            };
            let phase_after_a_list = || {
                agents.main_says(42, "stop", "main", Some((&["other"], 1_000)));
                agents.row("a1").phase
            };
            if launch_is_first {
                launch(true);
            }
            agents.tool("a1", "make");
            if !launch_is_first {
                launch(true);
            }
            assert_eq!(phase_after_a_list(), SessionPhase::Ended);

            // The latest launch counts.
            agents.tool("a1", "make install");
            launch(false);
            assert_eq!(phase_after_a_list(), SessionPhase::Running);
        }
    }

    /// After a restart the log of a row is on disk only, and an end would be
    /// written over it.
    #[test]
    fn a_launch_that_is_over_leaves_the_history_of_a_lost_subagent_alone() {
        let agents = Subagents::new();
        let history = AgentSessionHistoryStore::new(
            agents._dir.path().join("history"),
            AgentSessionHistorySettings::from_values(true, 50, 64 * 1024, 1024 * 1024, 60),
        );
        let start = || {
            AgentSessionRegistry::with_clock_and_settings_and_history(
                Arc::clone(&agents.store),
                60,
                true,
                Some(history.clone()),
                || 100,
            )
        };
        let child = Subagents::child(42, "a1");
        let host = LocalHost::shared();
        let call = HookSessionPlan::Events {
            events: vec![AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool: Some("WebFetch".into()),
                summary: "https://example.com".into(),
                call: None,
            }],
            create_if_missing: true,
            asks: None,
        };
        start().apply_hook_child(&child, &call, &*host).unwrap();
        let row = agents.row("a1");
        let before = std::fs::read_to_string(history.path_for(row.id)).unwrap();
        assert!(before.contains("https://example.com"));

        let restarted = start();
        assert_eq!(agents.row("a1").phase, SessionPhase::Lost);
        let launch = HookLaunch {
            agent_id: "a1".into(),
            name: Some("Read the page".into()),
            task: Some("Fetch it.".into()),
            running: false,
            finished: true,
        };
        restarted
            .apply_hook_launch(&child, None, &launch, &*host)
            .unwrap();
        let row = agents.row("a1");
        assert_eq!(
            (row.phase, row.title.as_str()),
            (SessionPhase::Lost, "Read the page")
        );
        assert_eq!(
            std::fs::read_to_string(history.path_for(row.id)).unwrap(),
            before
        );
    }

    /// Codex starts a subagent once: one that is done and gets more to do goes
    /// straight on with its next call.
    #[test]
    fn a_new_call_wakes_a_subagent_that_was_over_and_the_end_of_one_does_not() {
        let agents = Subagents::new();
        agents.launch("a1", None, "Check the parser", true);
        agents.tool("a1", "make");
        agents.stop("a1", Some("done"));
        assert_eq!(agents.row("a1").phase, SessionPhase::Ended);

        // The end of a call can come late.
        agents.apply(
            42,
            "a1",
            HookSessionPlan::Events {
                events: vec![AgentSessionEventKind::Activity {
                    phase: ActivityPhase::End,
                    tool: Some("Bash".into()),
                    summary: "make".into(),
                    call: None,
                }],
                create_if_missing: false,
                asks: None,
            },
        );
        assert_eq!(agents.row("a1").phase, SessionPhase::Ended);

        agents.now.store(500, Ordering::SeqCst);
        agents.tool("a1", "make install");
        let row = agents.row("a1");
        assert_eq!(row.phase, SessionPhase::Running);
        assert_eq!(row.outcome, None);
        assert_eq!(row.ended_at, None);
        assert_eq!(row.title, "Check the parser", "it keeps its name");
        assert!(agents.log("a1").task.is_some(), "and its task");
        agents.stop("a1", Some("installed"));
        let row = agents.row("a1");
        assert_eq!(row.phase, SessionPhase::Ended);
        assert_eq!(row.ended_at, Some(500));
    }

    /// The report finds the row, and the sweep before it is applied takes it.
    #[test]
    fn a_codex_subagent_whose_row_expired_gets_none_for_a_new_call() {
        let agents = Subagents::new();
        let report = |event: &str| {
            let json = format!(
                r#"{{"event":"{event}","agent":"codex","session_id":"main","agent_id":"a1"}}"#
            );
            crate::core::agent_hook_route::parse_hook_payload(json.as_bytes()).unwrap()
        };
        let child = HookChildRoute {
            agent: "codex".into(),
            ..Subagents::child(42, "a1")
        };
        let host = LocalHost::shared();
        for event in ["subagent-start", "subagent-stop"] {
            let plan = plan_hook_session(&report(event));
            agents
                .registry
                .apply_hook_child(&child, &plan, &*host)
                .unwrap();
        }
        agents.now.store(1_000_000, Ordering::SeqCst);
        let call = report("tool-start");
        let row = agents.registry.find_subagent(&call).expect("not swept yet");
        agents.registry.report_to_row(row, &call, &*host);
        assert!(agents.rows("a1").is_empty());
    }

    #[test]
    fn a_question_of_the_panes_own_agent_does_not_go_to_a_subagent() {
        let agents = Subagents::new();
        agents.start("a1");
        let asks = crate::core::agent_hook_route::parse_hook_payload(
            br#"{"event":"permission-request","agent":"claude","session_id":"main",
                "tool_name":"Bash","request_id":"r-1","decision_via_hook":true}"#,
        )
        .unwrap();
        let wait = agents
            .registry
            .apply_pane_hook_decision(42, &asks, 99)
            .unwrap();
        assert!(wait.is_none(), "the hook is not held");
        assert_eq!(agents.row("a1").waiting, None);
    }

    #[test]
    fn a_subagent_lost_in_a_restart_is_found_again_at_its_next_call() {
        let mut agents = Subagents::new();
        agents.launch("a1", None, "Check the parser", true);
        agents.tool("a1", "make");
        let id = agents.row("a1").id;
        agents.store.flush();
        agents.store = store_at(&agents._dir);
        agents.registry = make_registry(Arc::clone(&agents.store), 60, Arc::clone(&agents.now));
        assert_eq!(agents.row("a1").phase, SessionPhase::Lost);

        agents.tool("a1", "make install");
        let row = agents.row("a1");
        assert_eq!(row.phase, SessionPhase::Running);
        assert_eq!((row.id, row.lost_at), (id, None));
        assert_eq!(row.title, "Check the parser");
    }

    #[test]
    fn a_subagent_of_a_subagent_moves_under_it_and_stays_one_row() {
        let agents = Subagents::new();
        agents.start("a1");
        agents.start("a2");
        agents.launch("a2", Some("a1"), "Nested", true);
        agents.launch("a3", Some("a2"), "Nested deeper", true);
        let parent_of = |sub_id: &str| agents.row(sub_id).parent.unwrap();
        let session = |sub_id: &str| ParentRef::Session {
            id: agents.row(sub_id).id,
        };
        assert_eq!(parent_of("a1"), ParentRef::Pane { pane: 42 });
        assert_eq!(parent_of("a2"), session("a1"));
        assert_eq!(parent_of("a3"), session("a2"));

        // Their own reports still name the pane.
        for sub_id in ["a2", "a3"] {
            agents.start(sub_id);
            agents.tool(sub_id, "make");
            assert_eq!(agents.row(sub_id).phase, SessionPhase::Running);
        }
        // The same session resumed in another pane is not this one.
        agents.apply(43, "a2", HookSessionPlan::Start { kind_title: None });
        assert_eq!(agents.rows("a2").len(), 2);

        // A row above it goes: the subagent takes its place, and is still found
        // by reports from its own pane only.
        agents.stop("a2", None);
        let removed = agents
            .rows("a2")
            .into_iter()
            .find(|row| row.phase == SessionPhase::Ended)
            .unwrap();
        agents.registry.dismiss(removed.id).unwrap();
        assert_eq!(parent_of("a3"), session("a1"));
        agents.stop("a1", None);
        agents.now.store(1_000_000, Ordering::SeqCst);
        agents.registry.sweep_expired();
        assert!(agents.rows("a1").is_empty());
        assert_eq!(parent_of("a3"), ParentRef::Pane { pane: 42 });
        agents.apply(44, "a3", HookSessionPlan::Start { kind_title: None });
        assert_eq!(agents.rows("a3").len(), 2);
        agents.stop("a3", Some("found it"));
        let ended: Vec<_> = agents
            .rows("a3")
            .into_iter()
            .filter(|row| row.phase == SessionPhase::Ended)
            .collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].title, "Nested deeper");
    }

    #[test]
    fn a_subagent_that_moved_is_found_by_its_reports_after_a_restart() {
        let mut agents = Subagents::new();
        agents.start("a1");
        agents.launch("a2", Some("a1"), "Nested", true);
        agents.launch("a3", Some("a2"), "Nested deeper", true);
        agents.registry = make_registry(Arc::clone(&agents.store), 60, Arc::clone(&agents.now));
        for sub_id in ["a2", "a3"] {
            assert_eq!(agents.row(sub_id).phase, SessionPhase::Lost);
            agents.start(sub_id);
            assert_eq!(agents.row(sub_id).phase, SessionPhase::Starting);
        }
        assert_eq!(agents.row("a3").title, "Nested deeper");

        // One that only had its answer left to give still gives it.
        assert_eq!(agents.row("a1").phase, SessionPhase::Lost);
        agents.stop("a1", Some("the answer"));
        assert_eq!(agents.row("a1").phase, SessionPhase::Ended);
        assert!(
            agents
                .log("a1")
                .entries
                .iter()
                .any(|entry| matches!(&entry.event, AgentSessionEventKind::Reply { text } if text == "the answer"))
        );
    }

    #[test]
    fn a_moved_subagent_that_got_another_id_is_not_found_by_the_old_one() {
        let agents = Subagents::new();
        agents.start("a1");
        agents.launch("a2", Some("a1"), "Nested", true);
        let renamed = agents.row("a2");
        agents
            .registry
            .report(
                AgentSessionReport::Start {
                    id: Some(renamed.id),
                    identity: AgentSessionIdentity {
                        parent: renamed.parent.clone(),
                        agent: "claude".into(),
                        external_id: Some("main".into()),
                        external_sub_id: Some("a2-new".into()),
                        instance: None,
                    },
                    workspace: None,
                    title: None,
                    cwd: None,
                    project_root: None,
                    group: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Explicit,
                },
                &*LocalHost::shared(),
            )
            .unwrap();
        agents.start("a2");
        assert_ne!(agents.row("a2").id, renamed.id);
        assert_eq!(agents.row("a2-new").id, renamed.id);
    }

    #[test]
    fn a_launch_that_would_close_a_circle_leaves_the_parents_alone() {
        let agents = Subagents::new();
        agents.start("a1");
        agents.launch("a2", Some("a1"), "Below", true);
        agents.launch("a1", Some("a2"), "Above", true);
        agents.launch("a1", Some("a1"), "Itself", true);
        assert_eq!(agents.row("a1").parent, Some(ParentRef::Pane { pane: 42 }));
        assert_eq!(agents.row("a1").title, "Itself");
    }

    #[test]
    fn a_kind_is_a_title_only_until_there_is_a_name() {
        let agents = Subagents::new();
        for sub_id in ["a1", "a2", "a3"] {
            agents.start(sub_id);
        }
        let titles = || ["a1", "a2", "a3"].map(|sub_id| agents.row(sub_id).title);
        assert_eq!(
            titles(),
            [
                "general-purpose",
                "#2 general-purpose",
                "#3 general-purpose"
            ]
        );
        agents.launch("a2", None, "Check the parser", true);
        agents.stop("a2", None);
        agents.stop("a3", None);
        // Woken again, each keeps what it was called.
        agents.start("a2");
        agents.start("a3");
        assert_eq!(
            titles(),
            ["general-purpose", "Check the parser", "#3 general-purpose"]
        );
        assert_eq!(agents.row("a2").phase, SessionPhase::Starting);
        assert!(
            agents.log("a2").task.is_some(),
            "what it was launched for stays its task"
        );
    }

    #[test]
    fn kinds_as_long_as_a_title_are_told_apart_as_well() {
        let agents = Subagents::new();
        let titles = ["a1", "a2", "a3"].map(|sub_id| {
            let kind_title = Some("k".repeat(200));
            agents.apply(42, sub_id, HookSessionPlan::Start { kind_title });
            agents.row(sub_id).title
        });
        assert!(titles[1].starts_with("#2 k") && titles[2].starts_with("#3 k"));
    }

    /// The tool that hands the result back and the end of the subagent are two
    /// hook processes, and the daemon has a thread for each report.
    #[test]
    fn two_reports_of_one_answer_at_once_leave_one_reply() {
        let mut agents = Subagents::new();
        // Whatever steps a report is taken in, each looks at the clock: time
        // enough there for the other one to get in between.
        agents.registry = AgentSessionRegistry::with_clock(Arc::clone(&agents.store), 60, || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            100
        });
        for n in 0..10 {
            let sub_id = format!("a{n}");
            agents.start(&sub_id);
            let both = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    scope.spawn(|| {
                        both.wait();
                        agents.stop(&sub_id, Some("the answer"));
                    });
                }
            });
            let replies = agents
                .log(&sub_id)
                .entries
                .iter()
                .filter(|entry| matches!(entry.event, AgentSessionEventKind::Reply { .. }))
                .count();
            assert_eq!(replies, 1, "{sub_id}");
            agents.registry.dismiss(agents.row(&sub_id).id).unwrap();
        }
    }

    #[test]
    fn what_a_subagent_hands_back_is_its_last_reply_once() {
        let agents = Subagents::new();
        agents.start("a1");
        agents.apply(
            42,
            "a1",
            HookSessionPlan::Events {
                events: vec![AgentSessionEventKind::Reply {
                    text: "the report".into(),
                }],
                create_if_missing: false,
                asks: None,
            },
        );
        agents.stop("a1", Some("the report"));
        agents.start("a2");
        agents.stop("a2", Some("the report"));
        for sub_id in ["a1", "a2"] {
            let kinds: Vec<_> = agents
                .log(sub_id)
                .entries
                .into_iter()
                .map(|entry| entry.event)
                .collect();
            assert_eq!(
                kinds,
                vec![
                    AgentSessionEventKind::Start,
                    AgentSessionEventKind::Reply {
                        text: "the report".into()
                    },
                    AgentSessionEventKind::End {
                        outcome: SessionOutcome::Unknown
                    },
                ],
                "{sub_id}"
            );
        }
        // A stop reported twice adds nothing to a session that is over.
        agents.stop("a2", Some("something else"));
        assert_eq!(agents.log("a2").entries.len(), 3);
    }

    #[test]
    fn the_first_prompt_is_the_task_of_a_session_nobody_announced() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let registry = make_registry(Arc::clone(&store), 60, Arc::new(AtomicU64::new(1)));
        let host = LocalHost::shared();
        let start = || {
            registry
                .report(
                    start_report(identity("pi", Some("s"), None), Some(ws.id)),
                    &*host,
                )
                .unwrap()
                .id
        };
        let prompt = |id, text: &str| {
            event(
                &registry,
                id,
                AgentSessionEventKind::Prompt { text: text.into() },
            )
        };
        let id = start();
        prompt(id, "first\nline two");
        prompt(id, "second");
        for n in 0..MAX_AGENT_SESSION_LOG_ENTRIES {
            event(
                &registry,
                id,
                AgentSessionEventKind::Reply {
                    text: format!("{n}"),
                },
            );
        }
        let log = registry.log(id, Some(1)).unwrap();
        assert_eq!(
            log.task.as_deref(),
            Some("first\nline two"),
            "however much of the log is gone"
        );
        // Another run is another task.
        end(&registry, id, SessionOutcome::Succeeded, None);
        assert_eq!(start(), id);
        assert_eq!(registry.log(id, None).unwrap().task, None);
        prompt(id, &"third ".repeat(1_000));
        let task = registry.log(id, None).unwrap().task.unwrap();
        assert!(
            task.starts_with("third third") && task.ends_with("\n…"),
            "one that was cut says so"
        );
        assert!(
            !std::fs::read_to_string(dir.path().join("machine.json"))
                .unwrap_or_default()
                .contains("line two"),
            "in memory only"
        );
        end(&registry, id, SessionOutcome::Succeeded, None);
        registry.dismiss(id).unwrap();
        assert!(registry.inner.lock().unwrap().tasks.is_empty());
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
    fn trace_can_reserve_a_session_id_for_its_child_input_env() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "one");
        let clock = Arc::new(AtomicU64::new(50));
        let registry = make_registry(Arc::clone(&store), 60, clock);
        let host = LocalHost::shared();
        let reserved = AgentSessionId::new();
        let ack = registry
            .report(
                AgentSessionReport::Start {
                    id: Some(reserved),
                    identity: identity("pi", Some("reserved-ext"), None),
                    title: Some("reserved".into()),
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
        assert_eq!(ack.id, reserved);
        assert!(ack.created && ack.applied);
        let stored = store.agent_session(reserved).expect("created with id");
        assert_eq!(stored.title, "reserved");
        assert_eq!(stored.workspace, ws.id);

        // A later metadata update on the reserved row uses the normal
        // explicit-id update path, not another create.
        let updated = registry
            .report(
                AgentSessionReport::Start {
                    id: Some(reserved),
                    identity: identity("pi", Some("reserved-ext"), None),
                    title: Some("renamed".into()),
                    cwd: None,
                    project_root: None,
                    group: None,
                    workspace: None,
                    resumable: false,
                    capabilities: SessionCapabilities::default(),
                    reported_by: ReportedBy::Trace,
                },
                &*host,
            )
            .unwrap();
        assert!(!updated.created && updated.applied);
        assert_eq!(store.agent_session(reserved).unwrap().title, "renamed");

        // If the identity already exists, resolution still merges into that
        // row and does not create a second one under the reserved id.
        let other_reserved = AgentSessionId::new();
        let merged = registry
            .report(
                AgentSessionReport::Start {
                    id: Some(other_reserved),
                    identity: identity("pi", Some("reserved-ext"), None),
                    title: Some("merged".into()),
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
        assert_eq!(merged.id, reserved);
        assert!(!merged.created);
        assert!(store.agent_session(other_reserved).is_none());
        assert_eq!(store.agent_session_count(), 1);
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
                call: None,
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

    fn ls() -> ToolOperation {
        ToolOperation {
            tool: "Bash".into(),
            text: "ls".into(),
            complete: true,
        }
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
                .begin_decision_wait(
                    id,
                    request_id,
                    WaitingKind::Permission,
                    Some(ls()),
                    1,
                    42,
                    0,
                )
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

    /// Nobody may allow what they were not shown: a report from a hook that
    /// does not say what it asks, or could not say all of it, can be denied and
    /// can still be answered where the agent runs.
    #[test]
    fn allow_needs_the_whole_operation_and_deny_does_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, || 100);
        let part = ToolOperation {
            complete: false,
            ..ls()
        };
        for (request_id, operation) in [("unsaid", None), ("cut", Some(part))] {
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
                .begin_decision_wait(
                    id,
                    request_id,
                    WaitingKind::Permission,
                    operation.clone(),
                    1,
                    1,
                    0,
                )
                .unwrap();
            let shown = registry.log(id, None).unwrap().operation;
            assert_eq!(shown.map(|shown| shown.operation), operation);
            assert!(matches!(
                registry.decide(id, request_id, AgentSessionDecision::Allow),
                Err(AgentSessionError::InvalidInput(_))
            ));
            assert!(store.agent_session(id).unwrap().waiting.is_some());
            registry
                .decide(id, request_id, AgentSessionDecision::Deny)
                .unwrap();
            assert_eq!(
                registry.await_decision(wait),
                Some(AgentSessionDecision::Deny)
            );
        }
    }

    /// The hook is gone after its minute, so no other client may take up the
    /// time in which it could be told the answer.
    #[test]
    fn a_client_that_reads_nothing_does_not_hold_up_the_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, || 100);
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "main",
            "ask-1",
            WaitingKind::Permission,
            None,
        );
        let asked = store.agent_session(id).unwrap().revision + 1;
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let (told, heard) = std::sync::mpsc::channel();
        let stuck = Mutex::new(stuck);
        let _watch = registry.subscribe_activity(move |id, revision| {
            // The request, and not the answer to it, which is announced too.
            if revision == asked {
                let stuck = stuck.lock().unwrap();
                let _ = stuck.recv_timeout(Duration::from_secs(10));
                told.send((id, revision)).unwrap();
            }
        });

        let wait = registry
            .begin_decision_wait(id, "ask-1", WaitingKind::Permission, Some(ls()), 1, 1, 0)
            .unwrap();
        registry
            .decide(id, "ask-1", AgentSessionDecision::Allow)
            .unwrap();
        assert_eq!(
            registry.await_decision(wait),
            Some(AgentSessionDecision::Allow)
        );
        assert!(heard.try_recv().is_err(), "the hook waited for the client");
        release.send(()).unwrap();
        assert_eq!(
            heard.recv_timeout(Duration::from_secs(10)).unwrap(),
            (id, asked)
        );
    }

    #[test]
    fn the_time_to_answer_runs_from_the_request() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, || 100);
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "main",
            "ask-1",
            WaitingKind::Permission,
            None,
        );
        let limit = Duration::from_millis(registry.decision_limits().timeout_ms);
        let before = Instant::now();
        let mut wait = registry
            .begin_decision_wait(id, "ask-1", WaitingKind::Permission, Some(ls()), 1, 1, 0)
            .unwrap();
        assert!((before + limit..=Instant::now() + limit).contains(&wait.deadline));
        // As if the hook's thread had come to wait only after that.
        wait.deadline = before;
        assert_eq!(registry.await_decision(wait), None);
        assert!(before.elapsed() < limit, "the time was counted anew");
    }

    /// The operation holds what a file or a command would, so it is there for
    /// as long as the request is, for whoever reads the page, and goes into
    /// nothing that is kept or sent around.
    #[test]
    fn an_operation_is_on_the_page_while_it_is_asked_and_nowhere_else() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "decisions");
        let registry = AgentSessionRegistry::with_clock(Arc::clone(&store), 60, || 100);
        let id = start_decision_session(
            &registry,
            ws.id,
            "claude",
            "main",
            "toolu_1",
            WaitingKind::Permission,
            Some(ParentRef::Pane { pane: 7 }),
        );
        let payload = |request_id: &str| {
            crate::core::agent_hook_route::parse_hook_payload(
                serde_json::json!({
                    "event": "permission-request",
                    "agent": "claude",
                    "session_id": "main",
                    "tool_name": "Write",
                    "tool_summary": "notes.txt",
                    "request_id": request_id,
                    "decision_via_hook": true,
                    "operation": {
                        "tool": "Write", "text": "notes.txt\n\nthe secret", "complete": true,
                    },
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap()
        };
        let revisions = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&revisions);
        let _watch = registry.subscribe_activity(move |id, revision| {
            seen.lock().unwrap().push((id, revision));
        });

        let wait = registry
            .apply_pane_hook_decision(7, &payload("ask-1"), 1)
            .unwrap()
            .expect("a pending decision");
        let reply = registry.log(id, None).unwrap();
        let operation = reply.operation.expect("what is asked");
        assert_eq!(operation.request_id, "ask-1");
        assert_eq!(operation.operation.text, "notes.txt\n\nthe secret");
        // The report, and then the decision that can be taken: whoever read the
        // page in between has a reason to read it again.
        let told = || revisions.lock().unwrap().clone();
        let patience = Instant::now() + Duration::from_secs(10);
        while told().last() != Some(&(id, reply.revision)) && Instant::now() < patience {
            std::thread::sleep(Duration::from_millis(5));
        }
        let told = told();
        assert_eq!(told.last(), Some(&(id, reply.revision)));
        assert!(told.len() >= 2, "{told:?}");
        assert!(told.windows(2).all(|two| two[0].1 < two[1].1), "{told:?}");

        let kept = serde_json::to_string(&reply.entries).unwrap()
            + &serde_json::to_string(&store.machine()).unwrap();
        assert!(kept.contains("notes.txt"));
        assert!(!kept.contains("the secret"), "{kept}");

        // The next request takes the place of the first, and an answer ends it.
        let next = registry
            .apply_pane_hook_decision(7, &payload("ask-2"), 1)
            .unwrap()
            .expect("a pending decision");
        assert_eq!(registry.await_decision(wait), None);
        let operation = registry.log(id, None).unwrap().operation.unwrap();
        assert_eq!(operation.request_id, "ask-2");
        registry
            .decide(id, "ask-2", AgentSessionDecision::Allow)
            .unwrap();
        assert_eq!(registry.log(id, None).unwrap().operation, None);
        assert_eq!(
            registry.await_decision(next),
            Some(AgentSessionDecision::Allow)
        );

        // Nobody answered in time: the agent asks in its own window now.
        let late = registry
            .apply_pane_hook_decision(7, &payload("ask-3"), 1)
            .unwrap()
            .expect("a pending decision");
        registry.expire_pending_decisions_at(u64::MAX);
        assert_eq!(registry.await_decision(late), None);
        assert_eq!(registry.log(id, None).unwrap().operation, None);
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
                    .begin_decision_wait(id, bad, WaitingKind::Permission, None, 1, 2, 0)
                    .is_none(),
                "bad id {bad:?} must fail open"
            );
        }
        let first = registry
            .begin_decision_wait(
                id,
                "valid-id-1",
                WaitingKind::Permission,
                Some(ls()),
                1,
                2,
                0,
            )
            .unwrap();
        assert!(
            registry
                .begin_decision_wait(
                    id,
                    "valid-id-1",
                    WaitingKind::Permission,
                    Some(ls()),
                    1,
                    2,
                    0
                )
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
            .begin_decision_wait(
                other_id,
                "valid-id-2",
                WaitingKind::Question,
                Some(ls()),
                1,
                2,
                0,
            )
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
            .begin_decision_wait(
                timed_id,
                "timeout-id",
                WaitingKind::Question,
                Some(ls()),
                1,
                2,
                0,
            )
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
            .begin_decision_wait(
                ids[0].0,
                "limit-1",
                WaitingKind::Permission,
                Some(ls()),
                1,
                1,
                0,
            )
            .unwrap();
        let wait2 = registry
            .begin_decision_wait(
                ids[1].0,
                "limit-2",
                WaitingKind::Permission,
                Some(ls()),
                1,
                1,
                0,
            )
            .unwrap();
        assert!(
            registry
                .begin_decision_wait(
                    ids[2].0,
                    "limit-3",
                    WaitingKind::Permission,
                    Some(ls()),
                    1,
                    1,
                    0
                )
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
                .begin_decision_wait(
                    zero_id,
                    "zero-1",
                    WaitingKind::Permission,
                    Some(ls()),
                    1,
                    1,
                    0
                )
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
        let retry = registry.begin_decision_wait(
            ids[2].0,
            "limit-3",
            WaitingKind::Permission,
            Some(ls()),
            1,
            1,
            0,
        );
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
            .begin_decision_wait(id, "life-1", WaitingKind::Permission, Some(ls()), 1, 1, 0)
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
            .begin_decision_wait(id, "life-2", WaitingKind::Question, Some(ls()), 1, 1, 0)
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
            .begin_decision_wait(active, "ws-1", WaitingKind::Permission, Some(ls()), 1, 1, 0)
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
            .begin_decision_wait(
                active2,
                "handoff-1",
                WaitingKind::Permission,
                Some(ls()),
                1,
                1,
                0,
            )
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
                "operation": { "tool": "Bash", "text": "cargo test", "complete": true },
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
        let pending = registry.apply_pane_hook_decision(9, &payload, 99).unwrap();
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
            .apply_pane_hook_decision(9, &codex_payload, 99)
            .unwrap()
            .expect("codex pane hook binds explicit row");
        assert_eq!(wait.session_id(), pane_id);
        // Codex names no calls, so what else it reports says nothing of this.
        for event in [
            HookEventName::ToolStart,
            HookEventName::ToolComplete,
            HookEventName::Stop,
        ] {
            let mut report = codex_payload.clone();
            report.event = event;
            report.request_id = None;
            registry.follow_pane_hook(9, &report).unwrap();
        }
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

    #[test]
    fn input_capability_is_required_and_raw_text_never_enters_summary_or_logs() {
        use crate::core::agent_input::{
            AGENT_SESSION_INPUT_PROTOCOL_VERSION, AgentSessionInputQueueError, ack_path,
            load_queue, queue_path, record_ack, write_queue,
        };
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "input");
        let clock = Arc::new(AtomicU64::new(1_000));
        let registry = make_registry(Arc::clone(&store), 60, Arc::clone(&clock));
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(identity("pi", Some("input-session"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();

        // No capability -> rejected, not queued, and no queue directory made.
        let err = registry
            .send_input(ack.id, "secret /command é")
            .unwrap_err();
        assert!(err.message().contains("does not report an input channel"));
        assert!(!queue_path(registry.input_queue_dir(), ack.id).exists());
        assert!(!registry.input_queue_dir().exists());

        // Wrong protocol version is refused without flipping capability.
        let err = registry
            .register_input_capability(ack.id, AGENT_SESSION_INPUT_PROTOCOL_VERSION + 1)
            .unwrap_err();
        assert!(matches!(err, AgentSessionError::InvalidInput(_)));
        assert!(
            !store
                .agent_session(ack.id)
                .unwrap()
                .capabilities
                .input_channel
        );

        let cap = registry
            .register_input_capability(ack.id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .unwrap();
        assert!(cap.enabled);
        assert_eq!(cap.protocol_version, AGENT_SESSION_INPUT_PROTOCOL_VERSION);
        assert_eq!(cap.limits, AgentSessionInputLimits::default());
        assert!(
            store
                .agent_session(ack.id)
                .unwrap()
                .capabilities
                .input_channel
        );
        let summary_rev = store.agent_session(ack.id).unwrap().revision;
        // Reporting again is idempotent.
        let again = registry
            .register_input_capability(ack.id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .unwrap();
        assert_eq!(again.revision, summary_rev);
        assert_eq!(store.agent_session(ack.id).unwrap().revision, summary_rev);

        let secret = "/model raw \n  multi é 秘密";
        let queued = registry.send_input(ack.id, secret).unwrap();
        assert_eq!(queued.queue_len, 1);
        assert_eq!(queued.id, ack.id);
        let qpath = queue_path(registry.input_queue_dir(), ack.id);
        assert!(qpath.exists());
        let queue = load_queue(registry.input_queue_dir(), ack.id)
            .unwrap()
            .unwrap();
        assert_eq!(queue.items[0].text, secret, "raw text is preserved exactly");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(registry.input_queue_dir())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&qpath).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // The summary, machine snapshot and log ring never contain the text.
        let summary = store.agent_session(ack.id).unwrap();
        assert!(!serde_json::to_string(&summary).unwrap().contains(secret));
        assert!(
            !serde_json::to_string(&store.machine())
                .unwrap()
                .contains(secret)
        );
        let log = registry.log(ack.id, None).unwrap();
        assert!(!serde_json::to_string(&log).unwrap().contains(secret));
        // Errors never echo the text either.
        let err = registry
            .send_input(
                ack.id,
                &"x".repeat(crate::core::agent_input::MAX_AGENT_SESSION_INPUT_ITEM_BYTES + 1),
            )
            .unwrap_err();
        assert!(matches!(err, AgentSessionError::InvalidInput(_)));
        assert!(!err.message().contains("xxxx"));
        assert!(matches!(
            registry.send_input(ack.id, "").unwrap_err(),
            AgentSessionError::InvalidInput(_)
        ));

        // Fake extension accepts the item. Ack is acceptance only: session
        // state does not become Done/Succeeded or leave Running.
        let before = store.agent_session(ack.id).unwrap();
        record_ack(
            registry.input_queue_dir(),
            ack.id,
            &queue.channel_id,
            &[queued.message_id.clone()],
            2_000,
        )
        .unwrap();
        let status = registry.input_status(ack.id, &queued.message_id).unwrap();
        assert_eq!(status.state, AgentSessionInputState::Accepted);
        assert_eq!(status.acked_at_ms, Some(2_000));
        assert!(!qpath.exists());
        assert!(!ack_path(registry.input_queue_dir(), ack.id).exists());
        let after = store.agent_session(ack.id).unwrap();
        assert_eq!(after.phase, SessionPhase::Starting);
        assert_eq!(after.status, before.status);
        assert_eq!(after.outcome, None);
        // The accepted receipt survives even after the files are gone.
        let status_again = registry.input_status(ack.id, &queued.message_id).unwrap();
        assert_eq!(status_again.state, AgentSessionInputState::Accepted);

        // Forged/wrong-channel/unknown acks cannot accept a queued item.
        let second = registry.send_input(ack.id, "/second").unwrap();
        let q2 = load_queue(registry.input_queue_dir(), ack.id)
            .unwrap()
            .unwrap();
        let mut forged = crate::core::agent_input::AgentSessionInputAckFile {
            version: crate::core::agent_input::AGENT_SESSION_INPUT_FILE_VERSION,
            session_id: ack.id,
            channel_id: uuid::Uuid::new_v4().to_string(),
            acked: vec![crate::core::agent_input::AgentSessionInputAckEntry {
                message_id: second.message_id.clone(),
                acked_at_ms: 3_000,
            }],
        };
        crate::core::agent_input::write_ack(registry.input_queue_dir(), &forged).unwrap();
        assert_eq!(
            registry
                .input_status(ack.id, &second.message_id)
                .unwrap()
                .state,
            AgentSessionInputState::Queued
        );
        forged.channel_id = q2.channel_id.clone();
        forged.acked[0].message_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into();
        crate::core::agent_input::write_ack(registry.input_queue_dir(), &forged).unwrap();
        assert_eq!(
            registry
                .input_status(ack.id, &second.message_id)
                .unwrap()
                .state,
            AgentSessionInputState::Queued
        );
        assert_eq!(
            registry
                .input_status(ack.id, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
                .unwrap()
                .state,
            AgentSessionInputState::Unknown,
            "an unknown ack id cannot manufacture Accepted"
        );

        // Queue full is a bounded LimitExceeded and adding never truncates.
        let mut latest = second.clone();
        while latest.queue_len < crate::core::agent_input::MAX_AGENT_SESSION_INPUT_ITEMS {
            latest = registry.send_input(ack.id, "filler").unwrap();
        }
        assert_eq!(
            registry.send_input(ack.id, "overflow").unwrap_err(),
            AgentSessionError::LimitExceeded {
                message: format!(
                    "the input queue is full ({} messages)",
                    crate::core::agent_input::MAX_AGENT_SESSION_INPUT_ITEMS
                )
            }
        );

        // Expiry drops queued text and reports Expired, not Accepted. Even a
        // forged ack naming an expired id and the right channel cannot turn
        // it into Accepted.
        record_ack(
            registry.input_queue_dir(),
            ack.id,
            &q2.channel_id,
            &[latest.message_id.clone()],
            1_000 + crate::core::agent_input::AGENT_SESSION_INPUT_TTL_MS,
        )
        .unwrap();
        clock.store(
            1_000 + crate::core::agent_input::AGENT_SESSION_INPUT_TTL_MS + 1,
            Ordering::SeqCst,
        );
        let status = registry.input_status(ack.id, &latest.message_id).unwrap();
        assert_eq!(status.state, AgentSessionInputState::Expired);
        assert!(!qpath.exists());
        let _ = AgentSessionInputQueueError::EmptyText;

        // End cleans files and receipt history; status becomes Unknown while
        // the ended summary remains, then NotFound after dismiss.
        let third = registry.send_input(ack.id, "third").unwrap();
        registry
            .report(
                AgentSessionReport::End {
                    id: ack.id,
                    outcome: SessionOutcome::Succeeded,
                    message: None,
                    reported_by: None,
                },
                &*host,
            )
            .unwrap();
        assert!(!qpath.exists());
        assert_eq!(
            registry
                .input_status(ack.id, &third.message_id)
                .unwrap()
                .state,
            AgentSessionInputState::Unknown
        );
        registry.dismiss(ack.id).unwrap();
        assert!(matches!(
            registry
                .input_status(ack.id, &third.message_id)
                .unwrap_err(),
            AgentSessionError::NotFound(_)
        ));
        let _ = write_queue;
    }

    /// A Pi inherits the environment of the agent that started it, and with an
    /// older `tty7 trace` around that agent the id of its row.
    #[test]
    fn only_a_row_that_may_be_a_pi_gets_an_input_channel() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "input");
        let registry = make_registry(Arc::clone(&store), 60, Arc::new(AtomicU64::new(1_000)));
        let row = |agent: &str| {
            let start = start_report(identity(agent, Some("s-1"), None), Some(ws.id));
            registry.report(start, &*LocalHost::shared()).unwrap().id
        };
        for agent in ["claude", "Codex", "opencode"] {
            let id = row(agent);
            let before = store.agent_session(id).unwrap();
            assert!(matches!(
                registry.register_input_capability(id, AGENT_SESSION_INPUT_PROTOCOL_VERSION),
                Err(AgentSessionError::InvalidInput(_))
            ));
            assert_eq!(store.agent_session(id).unwrap(), before, "{agent}");
            assert!(registry.send_input(id, "for the outer one").is_err());
        }
        assert!(!registry.input_queue_dir().exists());
        for agent in ["pi", "omp", "prime-agent", "generic", "reviewer"] {
            let id = row(agent);
            registry
                .register_input_capability(id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
                .unwrap();
            registry.send_input(id, "for this one").unwrap();
        }
    }

    #[test]
    fn input_cleanup_covers_ttl_workspace_delete_restart_and_handoff() {
        use crate::core::agent_input::{load_queue, queue_path};
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "cleanup");
        let clock = Arc::new(AtomicU64::new(5_000));
        let registry = make_registry(Arc::clone(&store), 60, Arc::clone(&clock));
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(identity("pi", Some("cleanup-session"), None), Some(ws.id)),
                &*host,
            )
            .unwrap();
        registry
            .register_input_capability(
                ack.id,
                crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            )
            .unwrap();
        let _queued = registry.send_input(ack.id, "to be cleaned").unwrap();
        let qpath = queue_path(registry.input_queue_dir(), ack.id);
        assert!(qpath.exists());

        // A workspace deleted outside the registry drops queue files on sweep.
        store.workspace_delete(ws.id, None).unwrap();
        registry.forget_workspace(ws.id);
        assert!(!qpath.exists());
        assert!(registry.inner.lock().unwrap().workspaces.is_empty());

        // TTL expiry removes files even when a summary was ended externally.
        let ws2 = workspace(&store, "ttl");
        let ack2 = registry
            .report(
                start_report(identity("pi", Some("ttl-session"), None), Some(ws2.id)),
                &*host,
            )
            .unwrap();
        registry
            .register_input_capability(
                ack2.id,
                crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            )
            .unwrap();
        registry.send_input(ack2.id, "ttl text").unwrap();
        let qpath2 = queue_path(registry.input_queue_dir(), ack2.id);
        assert!(qpath2.exists());
        let mut ended = store.agent_session(ack2.id).unwrap();
        ended.phase = SessionPhase::Ended;
        ended.ended_at = Some(5_000);
        ended.revision += 1;
        store.agent_session_upsert(ws2.id, ended, None).unwrap();
        clock.store(5_000 + 60_000, Ordering::SeqCst);
        assert!(registry.sweep_expired().contains(&ack2.id));
        assert!(!qpath2.exists());

        // Daemon restart/handoff recovery clears every stale queue file.
        let ws3 = workspace(&store, "restart");
        let ack3 = registry
            .report(
                start_report(identity("pi", Some("restart-session"), None), Some(ws3.id)),
                &*host,
            )
            .unwrap();
        registry
            .register_input_capability(
                ack3.id,
                crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            )
            .unwrap();
        let queued3 = registry.send_input(ack3.id, "restart secret").unwrap();
        let qpath3 = queue_path(registry.input_queue_dir(), ack3.id);
        assert!(qpath3.exists());
        let queue_before = load_queue(registry.input_queue_dir(), ack3.id)
            .unwrap()
            .unwrap();
        assert_eq!(queue_before.items.len(), 1);
        let registry2 = make_registry(Arc::clone(&store), 60, Arc::new(AtomicU64::new(6_000)));
        assert!(!qpath3.exists(), "recovery clears queued input");
        let summary = store.agent_session(ack3.id).unwrap();
        assert_eq!(summary.phase, SessionPhase::Lost);
        assert_eq!(
            registry2
                .input_status(ack3.id, &queued3.message_id)
                .unwrap()
                .state,
            AgentSessionInputState::Unknown
        );
    }

    #[test]
    fn concurrent_input_sends_are_serialized_and_bounded() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = store_at(&dir);
        let ws = workspace(&store, "concurrent");
        let clock = Arc::new(AtomicU64::new(10_000));
        let registry = make_registry(Arc::clone(&store), 60, Arc::clone(&clock));
        let host = LocalHost::shared();
        let ack = registry
            .report(
                start_report(
                    identity("pi", Some("concurrent-session"), None),
                    Some(ws.id),
                ),
                &*host,
            )
            .unwrap();
        registry
            .register_input_capability(
                ack.id,
                crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            )
            .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(12));
        let mut threads = Vec::new();
        for n in 0..12 {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                registry.send_input(ack.id, &format!("message {n}"))
            }));
        }
        let mut ok = 0;
        let mut full = 0;
        for thread in threads {
            match thread.join().unwrap() {
                Ok(ack) => {
                    assert!(
                        ack.queue_len <= crate::core::agent_input::MAX_AGENT_SESSION_INPUT_ITEMS
                    );
                    ok += 1;
                }
                Err(AgentSessionError::LimitExceeded { .. }) => full += 1,
                Err(other) => panic!("unexpected concurrent error: {other:?}"),
            }
        }
        assert_eq!(ok, crate::core::agent_input::MAX_AGENT_SESSION_INPUT_ITEMS);
        assert_eq!(full, 12 - ok);
        let queue = load_queue(registry.input_queue_dir(), ack.id)
            .unwrap()
            .unwrap();
        assert_eq!(queue.items.len(), ok);
        let mut ids = HashSet::new();
        for item in &queue.items {
            assert!(ids.insert(item.message_id.clone()), "unique message ids");
        }
        assert!(
            registry.inner.lock().unwrap().input_history[&ack.id].len()
                <= MAX_INPUT_RECEIPTS_PER_SESSION
        );
    }

    #[cfg(unix)]
    #[test]
    fn input_queue_corruption_and_symlinks_are_replaced_safely_and_errors_are_clear() {
        use crate::core::agent_input::{
            AGENT_SESSION_INPUT_PROTOCOL_VERSION, load_queue, queue_path,
        };
        use std::os::unix::fs::symlink;
        let host = LocalHost::shared();

        // Queue path replaced by a regular file: capability registration
        // fails clearly and leaves the session active and capability false.
        let dir1 = tempfile::TempDir::new().unwrap();
        let store1 = store_at(&dir1);
        let ws1 = workspace(&store1, "broken-queue");
        let clock1 = Arc::new(AtomicU64::new(20_000));
        let bad_dir = dir1.path().join("not-a-dir");
        std::fs::write(&bad_dir, b"x").unwrap();
        let bad_clock = Arc::clone(&clock1);
        let broken = AgentSessionRegistry::with_clock_and_settings_and_queue_dir(
            Arc::clone(&store1),
            60,
            true,
            move || bad_clock.load(Ordering::SeqCst),
            bad_dir,
        );
        let broken_ack = broken
            .report(
                start_report(identity("pi", Some("broken-queue"), None), Some(ws1.id)),
                &*host,
            )
            .unwrap();
        let err = broken
            .register_input_capability(broken_ack.id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .unwrap_err();
        assert!(matches!(err, AgentSessionError::Internal(_)), "{err:?}");
        assert!(err.message().contains("queue directory"), "{err}");
        let summary = store1.agent_session(broken_ack.id).unwrap();
        assert!(!summary.capabilities.input_channel);
        assert_eq!(summary.phase, SessionPhase::Starting);

        // A corrupt queue or symlinked queue file is removed, never followed,
        // and the next send creates a fresh valid file.
        let dir2 = tempfile::TempDir::new().unwrap();
        let store2 = store_at(&dir2);
        let ws2 = workspace(&store2, "queue-files");
        let clock2 = Arc::new(AtomicU64::new(20_000));
        let registry = make_registry(Arc::clone(&store2), 60, Arc::clone(&clock2));
        let ack = registry
            .report(
                start_report(identity("pi", Some("queue-files"), None), Some(ws2.id)),
                &*host,
            )
            .unwrap();
        registry
            .register_input_capability(ack.id, AGENT_SESSION_INPUT_PROTOCOL_VERSION)
            .unwrap();
        let qpath = queue_path(registry.input_queue_dir(), ack.id);
        let outside = dir2.path().join("outside.json");
        std::fs::write(&outside, b"keep").unwrap();
        symlink(&outside, &qpath).unwrap();
        let sent = registry.send_input(ack.id, "after symlink").unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        let queue = load_queue(registry.input_queue_dir(), ack.id)
            .unwrap()
            .expect("fresh queue after removing symlink");
        assert_eq!(queue.items[0].message_id, sent.message_id);
        assert_eq!(queue.items[0].text, "after symlink");

        // Corrupt JSON is also discarded without leaking or crashing.
        std::fs::write(&qpath, b"{not json").unwrap();
        let again = registry.send_input(ack.id, "after corrupt").unwrap();
        let queue = load_queue(registry.input_queue_dir(), ack.id)
            .unwrap()
            .unwrap();
        assert_eq!(queue.items.len(), 1);
        assert_eq!(queue.items[0].message_id, again.message_id);
    }
}
