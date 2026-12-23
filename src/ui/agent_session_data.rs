//! GUI-side virtual agent-session log state.
//!
//! The daemon pushes only revision events; log bodies are fetched on demand.
//! This module owns the debounce, revision fencing, bounded in-memory cache,
//! and degradation states, with no gpui or clock dependency so the rules can
//! be tested against an injected clock and controlled replies.

use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};

use tty7_core::core::agent_session::{
    AgentSessionDecision, AgentSessionId, AgentSessionLogEntry, AgentSessionSummary,
    MAX_AGENT_SESSION_LOG_BYTES, MAX_AGENT_SESSION_LOG_ENTRIES, agent_session_log_bytes,
    normalize_task,
};
use tty7_core::daemon::control::RequestedOperation;

use crate::ui::i18n::{L10nKey, t, t_fmt};

/// The coalesce window from the Phase 0 tradeoff section.
pub(crate) const AGENT_SESSION_LOG_DEBOUNCE: Duration = Duration::from_millis(100);
/// The per-session ring cap requested from the owning daemon.
pub(crate) const AGENT_SESSION_LOG_LIMIT: u32 = MAX_AGENT_SESSION_LOG_ENTRIES as u32;
/// Retained session logs in GUI memory. Each entry is itself bounded by the
/// daemon's 200-entry / 256 KiB ring limits.
pub(crate) const MAX_AGENT_SESSION_LOG_CACHE: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionLogAvailability {
    Supported,
    Unsupported,
    Offline,
}

impl Default for AgentSessionLogAvailability {
    fn default() -> Self {
        Self::Unsupported
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionLogStatus {
    Idle,
    Unsupported,
    Offline,
    Loading { revision: u64 },
    Ready { revision: u64, truncated: bool },
    Failed { revision: u64, message: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedAgentSessionLog {
    pub id: AgentSessionId,
    pub revision: u64,
    pub entries: Vec<AgentSessionLogEntry>,
    pub truncated: bool,
    /// The task the session was given, when the daemon knows it.
    pub task: Option<String>,
    /// What the session waits for a decision on, as of `revision`.
    pub operation: Option<RequestedOperation>,
    last_used: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl CachedAgentSessionLog {
    #[cfg(test)]
    pub(crate) fn from_parts(
        id: AgentSessionId,
        revision: u64,
        entries: Vec<AgentSessionLogEntry>,
        truncated: bool,
    ) -> Self {
        Self {
            id,
            revision,
            entries,
            truncated,
            task: None,
            operation: None,
            last_used: 0,
        }
    }

    /// Whether the retained tail starts past the first event of the ring (or
    /// the reply itself was clipped). The detail view shows the older-events
    /// notice in that case.
    pub(crate) fn older_entries_dropped(&self) -> bool {
        self.truncated || self.entries.first().is_some_and(|entry| entry.seq > 1)
    }
}

/// A debounced fetch the caller should issue for the selected session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionLogRequest {
    pub token: u64,
    pub id: AgentSessionId,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingFetch {
    id: AgentSessionId,
    revision: u64,
    due_at: Instant,
    generation: u64,
}

#[derive(Clone, Copy, Debug)]
struct InFlightFetch {
    id: AgentSessionId,
    revision: u64,
}

#[derive(Debug, Default)]
pub(crate) struct AgentSessionLogController {
    availability: AgentSessionLogAvailability,
    selected: Option<AgentSessionId>,
    /// The summary revision currently shown for the selected session. Replies
    /// older than this are stale.
    displayed_revision: u64,
    /// The highest revision learned from a summary delta or activity event.
    targeted_revision: u64,
    debounce_generation: u64,
    /// The last revision that failed to load. Duplicate summary/activity
    /// notifications for it do not retry until the revision changes.
    failed: Option<(AgentSessionId, u64)>,
    failure_message: String,
    pending: Option<PendingFetch>,
    inflight: HashMap<u64, InFlightFetch>,
    next_token: u64,
    cache: HashMap<AgentSessionId, CachedAgentSessionLog>,
    lru_clock: u64,
    status: AgentSessionLogStatus,
}

impl Default for AgentSessionLogStatus {
    fn default() -> Self {
        Self::Idle
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl AgentSessionLogController {
    pub(crate) fn status(&self) -> &AgentSessionLogStatus {
        &self.status
    }

    pub(crate) fn selected(&self) -> Option<AgentSessionId> {
        self.selected
    }

    pub(crate) fn cached_log(&self, id: AgentSessionId) -> Option<&CachedAgentSessionLog> {
        self.cache.get(&id)
    }

    pub(crate) fn cache_len(&self) -> usize {
        self.cache.len()
    }

    pub(crate) fn pending_generation(&self) -> Option<u64> {
        self.pending.map(|pending| pending.generation)
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn inflight_len(&self) -> usize {
        self.inflight.len()
    }

    fn set_status(&mut self, status: AgentSessionLogStatus) -> bool {
        if self.status == status {
            return false;
        }
        self.status = status;
        true
    }

    fn bump_generation(&mut self) {
        self.debounce_generation = self.debounce_generation.wrapping_add(1);
    }

    fn invalidate_pending(&mut self) {
        if self.pending.take().is_some() {
            self.bump_generation();
        }
    }

    fn apply_availability(&mut self, availability: AgentSessionLogAvailability) -> bool {
        if self.availability == availability {
            return false;
        }
        self.availability = availability;
        match availability {
            AgentSessionLogAvailability::Supported => {}
            AgentSessionLogAvailability::Offline => {
                self.invalidate_pending();
                self.inflight.clear();
            }
            AgentSessionLogAvailability::Unsupported => {
                self.invalidate_pending();
                self.inflight.clear();
                self.cache.clear();
            }
        }
        true
    }

    /// Bring the selected session's fetch state in line with the availability,
    /// cached log and current revision. Returns true only when a new debounce
    /// timer must be armed.
    fn schedule_if_needed(&mut self, now: Instant) -> bool {
        let Some(id) = self.selected else {
            self.invalidate_pending();
            self.set_status(AgentSessionLogStatus::Idle);
            return false;
        };
        match self.availability {
            AgentSessionLogAvailability::Unsupported => {
                self.invalidate_pending();
                self.inflight.clear();
                self.set_status(AgentSessionLogStatus::Unsupported);
                return false;
            }
            AgentSessionLogAvailability::Offline => {
                self.invalidate_pending();
                self.inflight.clear();
                self.set_status(AgentSessionLogStatus::Offline);
                return false;
            }
            AgentSessionLogAvailability::Supported => {}
        }
        let want_revision = self.targeted_revision.max(self.displayed_revision);

        let cached = self
            .cache
            .get(&id)
            .filter(|entry| entry.revision >= want_revision)
            .map(|entry| (entry.revision, entry.truncated));
        if let Some((revision, truncated)) = cached {
            self.invalidate_pending();
            if let Some(entry) = self.cache.get_mut(&id) {
                self.lru_clock = self.lru_clock.wrapping_add(1);
                entry.last_used = self.lru_clock;
            }
            self.failed = None;
            self.set_status(AgentSessionLogStatus::Ready {
                revision,
                truncated,
            });
            return false;
        }

        if let Some((failed_id, failed_revision)) = self.failed {
            if failed_id == id && failed_revision >= want_revision {
                self.set_status(AgentSessionLogStatus::Failed {
                    revision: failed_revision,
                    message: self.failure_message.clone(),
                });
                return false;
            }
            self.failed = None;
        }

        let inflight = self
            .inflight
            .values()
            .find(|flight| flight.id == id && flight.revision >= want_revision)
            .map(|flight| flight.revision);
        if let Some(revision) = inflight {
            self.invalidate_pending();
            self.set_status(AgentSessionLogStatus::Loading { revision });
            return false;
        }

        if let Some(pending) = self
            .pending
            .filter(|pending| pending.id == id && pending.revision >= want_revision)
        {
            self.set_status(AgentSessionLogStatus::Loading {
                revision: pending.revision,
            });
            return false;
        }

        // A newer revision (or a missing log) replaces any stale debounce. The
        // generation lets a timer armed for the old revision notice it lost.
        self.bump_generation();
        let generation = self.debounce_generation;
        self.pending = Some(PendingFetch {
            id,
            revision: want_revision,
            due_at: now + AGENT_SESSION_LOG_DEBOUNCE,
            generation,
        });
        self.status = AgentSessionLogStatus::Loading {
            revision: want_revision,
        };
        true
    }

    /// Select a virtual session and begin (or reuse) its log fetch.
    pub(crate) fn select(
        &mut self,
        id: AgentSessionId,
        revision: u64,
        now: Instant,
        availability: AgentSessionLogAvailability,
    ) -> bool {
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.displayed_revision = revision;
            self.targeted_revision = revision;
            self.failed = None;
            self.invalidate_pending();
            self.inflight.clear();
            self.status = AgentSessionLogStatus::Idle;
        } else {
            self.displayed_revision = self.displayed_revision.max(revision);
            self.targeted_revision = self.targeted_revision.max(revision);
        }
        self.apply_availability(availability);
        self.schedule_if_needed(now)
    }

    /// Switch back to a tab. The selected session's cached log stays within
    /// the workspace cache; only its pending save and in-flight replies stop.
    pub(crate) fn deselect(&mut self, _now: Instant) -> bool {
        let had_selection = self.selected.take().is_some();
        self.displayed_revision = 0;
        self.targeted_revision = 0;
        self.failed = None;
        self.invalidate_pending();
        self.inflight.clear();
        self.status = AgentSessionLogStatus::Idle;
        had_selection
    }

    /// Forget every session selection and cached log, for a workspace switch or
    /// resync. No log body is ever persisted.
    pub(crate) fn reset(&mut self) {
        self.selected = None;
        self.displayed_revision = 0;
        self.targeted_revision = 0;
        self.failed = None;
        self.invalidate_pending();
        self.inflight.clear();
        self.cache.clear();
        self.lru_clock = 0;
        self.failure_message.clear();
        self.status = AgentSessionLogStatus::Idle;
        self.availability = AgentSessionLogAvailability::Unsupported;
    }

    /// React to a remote link or feature availability change. Returns true
    /// when a new debounce timer must be armed.
    pub(crate) fn set_availability(
        &mut self,
        availability: AgentSessionLogAvailability,
        now: Instant,
    ) -> bool {
        self.apply_availability(availability);
        self.schedule_if_needed(now)
    }

    /// A layout delta changed the summary of `id`. Only the selected session
    /// schedules a fetch; an unselected summary update leaves its old cache
    /// entry to be replaced when selected again.
    pub(crate) fn summary_changed(
        &mut self,
        id: AgentSessionId,
        revision: u64,
        now: Instant,
        availability: AgentSessionLogAvailability,
    ) -> bool {
        let availability_changed = self.apply_availability(availability);
        if self.selected != Some(id) {
            return availability_changed && self.schedule_if_needed(now);
        }
        self.displayed_revision = self.displayed_revision.max(revision);
        self.targeted_revision = self.targeted_revision.max(revision);
        self.schedule_if_needed(now)
    }

    /// `ControlEvent::AgentSessionActivity` carries only `(id, revision)`. The
    /// revision is a fence for stale replies even if the matching summary
    /// delta has not landed yet; duplicate or older events are ignored.
    pub(crate) fn activity(
        &mut self,
        id: AgentSessionId,
        revision: u64,
        now: Instant,
        availability: AgentSessionLogAvailability,
    ) -> bool {
        if self.selected != Some(id) {
            return false;
        }
        let availability_changed = self.apply_availability(availability);
        if revision <= self.targeted_revision {
            return availability_changed && self.schedule_if_needed(now);
        }
        self.targeted_revision = revision;
        self.schedule_if_needed(now)
    }

    /// Remove one session's cache and pending work. If it was selected the
    /// selection is cleared without choosing a tab or moving focus.
    pub(crate) fn session_removed(&mut self, id: AgentSessionId) -> bool {
        let changed = self.cache.remove(&id).is_some();
        let pending_removed = self.pending.is_some_and(|pending| pending.id == id);
        if pending_removed {
            self.invalidate_pending();
        }
        let inflight_before = self.inflight.len();
        self.inflight.retain(|_, flight| flight.id != id);
        if self.failed.is_some_and(|(failed_id, _)| failed_id == id) {
            self.failed = None;
        }
        if self.selected == Some(id) {
            self.selected = None;
            self.displayed_revision = 0;
            self.targeted_revision = 0;
            self.status = AgentSessionLogStatus::Idle;
            return true;
        }
        changed || pending_removed || self.inflight.len() != inflight_before
    }

    /// The debounce window for the current generation elapsed. Returns the one
    /// request to issue, or `None` if superseded, deselected, or unsupported.
    pub(crate) fn poll_timer(&mut self, generation: u64) -> Option<AgentSessionLogRequest> {
        if self.availability != AgentSessionLogAvailability::Supported {
            return None;
        }
        if self
            .pending
            .is_none_or(|pending| pending.generation != generation)
        {
            return None;
        }
        self.take_pending()
    }

    /// Pure-clock form used by tests: returns the request once `now` reaches
    /// the debounce deadline.
    pub(crate) fn poll_due(&mut self, now: Instant) -> Option<AgentSessionLogRequest> {
        if self.availability != AgentSessionLogAvailability::Supported {
            return None;
        }
        if self.pending.is_none_or(|pending| pending.due_at > now) {
            return None;
        }
        self.take_pending()
    }

    fn take_pending(&mut self) -> Option<AgentSessionLogRequest> {
        let pending = self.pending.take()?;
        log::trace!(
            "agent session log fetch due for {} rev {} at {:?}",
            pending.id,
            pending.revision,
            pending.due_at
        );
        if self.selected != Some(pending.id) {
            return None;
        }
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.inflight.insert(
            token,
            InFlightFetch {
                id: pending.id,
                revision: pending.revision,
            },
        );
        self.status = AgentSessionLogStatus::Loading {
            revision: pending.revision,
        };
        Some(AgentSessionLogRequest {
            token,
            id: pending.id,
            revision: pending.revision,
        })
    }

    /// Apply a fetched log reply. Returns whether the visible state changed.
    /// Replies for another selection, a superseded revision, or an older
    /// revision than the displayed summary are dropped.
    pub(crate) fn complete(
        &mut self,
        token: u64,
        result: io::Result<tty7_core::daemon::control::AgentSessionLogReply>,
        _now: Instant,
    ) -> bool {
        let Some(flight) = self.inflight.remove(&token) else {
            return false;
        };
        if self.selected != Some(flight.id) {
            return false;
        }
        match result {
            Ok(reply) => {
                if reply.id != flight.id {
                    log::debug!(
                        "discarding agent session log reply for {} while {} was requested",
                        reply.id,
                        flight.id
                    );
                    return false;
                }
                let fence = self.displayed_revision.max(self.targeted_revision);
                if reply.revision < fence {
                    log::debug!(
                        "discarding stale agent session log revision {} below {fence}",
                        reply.revision
                    );
                    return false;
                }
                if self
                    .cache
                    .get(&flight.id)
                    .is_some_and(|entry| entry.revision > reply.revision)
                {
                    return false;
                }
                let (entries, clipped) = sanitize_entries(reply.entries);
                let truncated = reply.truncated || clipped;
                if reply.revision > self.targeted_revision {
                    self.targeted_revision = reply.revision;
                }
                self.failed = None;
                let revision = reply.revision;
                self.store_cache(CachedAgentSessionLog {
                    id: flight.id,
                    revision,
                    entries,
                    truncated,
                    task: reply
                        .task
                        .as_deref()
                        .map(normalize_task)
                        .filter(|task| !task.trim().is_empty()),
                    operation: reply.operation.and_then(|asked| {
                        Some(RequestedOperation {
                            operation: asked.operation.normalized()?,
                            ..asked
                        })
                    }),
                    last_used: 0,
                });
                self.status = AgentSessionLogStatus::Ready {
                    revision,
                    truncated,
                };
                true
            }
            Err(error) => {
                let fence = self.displayed_revision.max(self.targeted_revision);
                if flight.revision < fence {
                    log::debug!(
                        "discarding stale agent session log error for revision {} below {fence}",
                        flight.revision
                    );
                    return false;
                }
                if error.kind() == io::ErrorKind::Unsupported {
                    self.availability = AgentSessionLogAvailability::Unsupported;
                    self.invalidate_pending();
                    self.inflight.clear();
                    self.cache.clear();
                    self.status = AgentSessionLogStatus::Unsupported;
                    return true;
                }
                if error_is_link_down(&error) {
                    // A dropped control link is an availability problem, not a
                    // bad log: show the offline state instead of a generic
                    // load failure. Availability recovery reschedules.
                    self.availability = AgentSessionLogAvailability::Offline;
                    self.failed = None;
                    self.failure_message.clear();
                    self.invalidate_pending();
                    self.inflight.clear();
                    self.status = AgentSessionLogStatus::Offline;
                    return true;
                }
                self.failed = Some((flight.id, flight.revision));
                self.failure_message = error.to_string();
                self.status = AgentSessionLogStatus::Failed {
                    revision: flight.revision,
                    message: self.failure_message.clone(),
                };
                true
            }
        }
    }

    fn store_cache(&mut self, mut entry: CachedAgentSessionLog) {
        self.lru_clock = self.lru_clock.wrapping_add(1);
        entry.last_used = self.lru_clock;
        let id = entry.id;
        self.cache.insert(id, entry);
        while self.cache.len() > MAX_AGENT_SESSION_LOG_CACHE {
            let victim = self
                .cache
                .iter()
                .filter(|(cached_id, _)| **cached_id != id)
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(cached_id, _)| *cached_id)
                .or_else(|| self.cache.keys().next().copied());
            let Some(victim) = victim else {
                break;
            };
            self.cache.remove(&victim);
        }
    }

    /// The notice or state sentence the detail view shows, if any. Kept here
    /// so every degradation path has one translated key.
    pub(crate) fn status_message(&self) -> Option<String> {
        match &self.status {
            AgentSessionLogStatus::Idle => None,
            AgentSessionLogStatus::Unsupported => {
                Some(t(L10nKey::AgentSessionLogUnsupported).to_string())
            }
            AgentSessionLogStatus::Offline => Some(t(L10nKey::AgentSessionLogOffline).to_string()),
            AgentSessionLogStatus::Loading { .. } => {
                Some(t(L10nKey::AgentSessionLogLoading).to_string())
            }
            AgentSessionLogStatus::Failed { message, .. } => {
                Some(t_fmt(L10nKey::AgentSessionLogError, &[("error", message)]))
            }
            AgentSessionLogStatus::Ready { .. } => {
                let id = self.selected?;
                let cached = self.cache.get(&id)?;
                if cached.entries.is_empty() {
                    Some(t(L10nKey::AgentSessionLogEmpty).to_string())
                } else if cached.older_entries_dropped() {
                    Some(t(L10nKey::AgentSessionLogOlderDropped).to_string())
                } else {
                    None
                }
            }
        }
    }
}

fn error_is_link_down(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

fn sanitize_entries(mut entries: Vec<AgentSessionLogEntry>) -> (Vec<AgentSessionLogEntry>, bool) {
    entries.sort_by_key(|entry| entry.seq);
    let mut dropped = false;
    if entries.len() > MAX_AGENT_SESSION_LOG_ENTRIES {
        let excess = entries.len() - MAX_AGENT_SESSION_LOG_ENTRIES;
        entries.drain(..excess);
        dropped = true;
    }
    while entries.len() > 1 && agent_session_log_bytes(&entries) > MAX_AGENT_SESSION_LOG_BYTES {
        entries.remove(0);
        dropped = true;
    }
    if entries.len() == 1 && agent_session_log_bytes(&entries) > MAX_AGENT_SESSION_LOG_BYTES {
        entries.clear();
        dropped = true;
    }
    (entries, dropped)
}

/// A decision the detail view sent and is waiting to see reflected in the
/// daemon's summary. No optimistic summary mutation happens here: `Sent` only
/// means the daemon accepted the reply; `Resolved` only arrives from a summary
/// delta whose waiting request moved on or cleared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionDecisionStatus {
    Sending {
        decision: AgentSessionDecision,
    },
    Sent {
        decision: AgentSessionDecision,
    },
    Failed {
        decision: AgentSessionDecision,
        timed_out: bool,
        message: String,
    },
    Gone {
        decision: AgentSessionDecision,
    },
    Resolved {
        decision: AgentSessionDecision,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DecisionAttempt {
    token: u64,
    id: AgentSessionId,
    request_id: String,
    decision: AgentSessionDecision,
    status: AgentSessionDecisionStatus,
}

#[derive(Debug, Default)]
pub(crate) struct AgentSessionDecisionController {
    attempt: Option<DecisionAttempt>,
    next_token: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl AgentSessionDecisionController {
    /// Start one decision send. A second click while the same request is
    /// sending or sent is refused; a failed request may be retried.
    pub(crate) fn begin(
        &mut self,
        id: AgentSessionId,
        request_id: &str,
        decision: AgentSessionDecision,
    ) -> Option<u64> {
        if let Some(attempt) = &self.attempt
            && attempt.id == id
            && attempt.request_id == request_id
            && matches!(
                attempt.status,
                AgentSessionDecisionStatus::Sending { .. }
                    | AgentSessionDecisionStatus::Sent { .. }
                    | AgentSessionDecisionStatus::Gone { .. }
                    | AgentSessionDecisionStatus::Resolved { .. }
            )
        {
            return None;
        }
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.attempt = Some(DecisionAttempt {
            token,
            id,
            request_id: request_id.to_string(),
            decision,
            status: AgentSessionDecisionStatus::Sending { decision },
        });
        Some(token)
    }

    /// The daemon accepted the reply; completion is still pending a summary
    /// delta that clears or replaces the waiting request.
    pub(crate) fn acknowledge(&mut self, token: u64) -> bool {
        let Some(attempt) = &mut self.attempt else {
            return false;
        };
        if attempt.token != token
            || !matches!(attempt.status, AgentSessionDecisionStatus::Sending { .. })
        {
            return false;
        }
        attempt.status = AgentSessionDecisionStatus::Sent {
            decision: attempt.decision,
        };
        true
    }

    /// A failed host call. `NotFound` is the daemon saying the request expired
    /// or another client resolved it first; `TimedOut` keeps its own wording.
    pub(crate) fn fail(&mut self, token: u64, error: &io::Error) -> bool {
        let Some(attempt) = &mut self.attempt else {
            return false;
        };
        if attempt.token != token
            || !matches!(attempt.status, AgentSessionDecisionStatus::Sending { .. })
        {
            return false;
        }
        attempt.status = if error.kind() == io::ErrorKind::NotFound {
            AgentSessionDecisionStatus::Gone {
                decision: attempt.decision,
            }
        } else {
            AgentSessionDecisionStatus::Failed {
                decision: attempt.decision,
                timed_out: error.kind() == io::ErrorKind::TimedOut,
                message: error.to_string(),
            }
        };
        true
    }

    /// Reconcile with an authoritative summary delta. When the waiting request
    /// is gone or replaced, a sending/sent attempt becomes `Resolved`; any
    /// query for a new request id starts from a clean state.
    pub(crate) fn summary_changed(&mut self, summary: &AgentSessionSummary) -> bool {
        let Some(attempt) = &mut self.attempt else {
            return false;
        };
        if attempt.id != summary.id {
            return false;
        }
        let still_waiting = matches!(
            summary.phase,
            tty7_core::core::agent_session::SessionPhase::Starting
                | tty7_core::core::agent_session::SessionPhase::Running
        ) && summary.status == tty7_core::core::cli_agent::AgentStatus::Waiting
            && summary
                .waiting
                .as_ref()
                .and_then(|waiting| waiting.request_id.as_deref())
                == Some(attempt.request_id.as_str());
        if still_waiting {
            return false;
        }
        if matches!(
            attempt.status,
            AgentSessionDecisionStatus::Sending { .. } | AgentSessionDecisionStatus::Sent { .. }
        ) {
            attempt.status = AgentSessionDecisionStatus::Resolved {
                decision: attempt.decision,
            };
            return true;
        }
        false
    }

    /// The status to render for `(id, request_id)`, if an attempt applies.
    pub(crate) fn status_for(
        &self,
        id: AgentSessionId,
        request_id: &str,
    ) -> Option<&AgentSessionDecisionStatus> {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.id == id && attempt.request_id == request_id)
            .map(|attempt| &attempt.status)
    }

    pub(crate) fn session_removed(&mut self, id: AgentSessionId) -> bool {
        if self
            .attempt
            .as_ref()
            .is_some_and(|attempt| attempt.id == id)
        {
            self.attempt = None;
            return true;
        }
        false
    }

    pub(crate) fn deselect(&mut self) -> bool {
        self.attempt.take().is_some()
    }

    pub(crate) fn reset(&mut self) {
        self.attempt = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::core::agent_session::AgentSessionEventKind;
    use tty7_core::daemon::control::AgentSessionLogReply as ControlLogReply;

    fn id(n: u128) -> AgentSessionId {
        format!("00000000-0000-0000-0000-{:012x}", n)
            .parse()
            .unwrap()
    }

    fn entry(seq: u64) -> AgentSessionLogEntry {
        AgentSessionLogEntry {
            seq,
            at_ms: seq * 10,
            event: AgentSessionEventKind::TurnDone,
        }
    }

    fn reply(id: AgentSessionId, revision: u64, seqs: &[u64]) -> io::Result<ControlLogReply> {
        Ok(ControlLogReply {
            task: None,
            operation: None,
            id,
            revision,
            entries: seqs.iter().copied().map(entry).collect(),
            truncated: false,
        })
    }

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn selection_debounces_for_one_hundred_ms_and_coalesces_revisions() {
        let mut logs = AgentSessionLogController::default();
        let session = id(1);
        let now = t0();
        assert!(logs.select(session, 1, now, AgentSessionLogAvailability::Supported));
        assert_eq!(
            logs.poll_due(now + Duration::from_millis(99)),
            None,
            "the fetch must wait out the coalesce window"
        );

        // Two activity events inside the window replace the pending revision
        // rather than sending three requests.
        assert!(logs.activity(
            session,
            2,
            now + Duration::from_millis(20),
            AgentSessionLogAvailability::Supported
        ));
        assert!(logs.activity(
            session,
            3,
            now + Duration::from_millis(40),
            AgentSessionLogAvailability::Supported
        ));
        assert_eq!(logs.inflight_len(), 0);
        let request = logs
            .poll_due(now + Duration::from_millis(140))
            .expect("the latest revision is due after the debounce");
        assert_eq!((request.id, request.revision), (session, 3));
        assert_eq!(
            logs.poll_due(now + Duration::from_millis(500)),
            None,
            "the same pending fetch is taken once"
        );
    }

    #[test]
    fn same_revision_and_cached_revision_are_deduplicated() {
        let mut logs = AgentSessionLogController::default();
        let session = id(2);
        let now = t0();
        logs.select(session, 4, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        // A duplicate activity/summary for the same revision does not queue a
        // second fetch while the first is in flight.
        assert!(!logs.activity(
            session,
            4,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported
        ));
        assert!(!logs.summary_changed(
            session,
            4,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported
        ));
        assert_eq!(logs.inflight_len(), 1);
        assert!(logs.complete(
            request.token,
            reply(session, 4, &[1, 2]),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert_eq!(logs.cache_len(), 1);

        // Selecting the same session and revision again reuses the cache and
        // issues no request.
        assert!(!logs.select(
            session,
            4,
            now + Duration::from_secs(1),
            AgentSessionLogAvailability::Supported
        ));
        assert!(!logs.has_pending());
        assert!(matches!(
            logs.status(),
            AgentSessionLogStatus::Ready { revision: 4, .. }
        ));
        let cached = logs.cached_log(session).unwrap();
        assert_eq!(cached.entries, vec![entry(1), entry(2)]);
    }

    #[test]
    fn concurrent_replies_out_of_order_keep_only_the_newest_revision() {
        let mut logs = AgentSessionLogController::default();
        let session = id(3);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let first = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("rev 1 request");
        logs.activity(
            session,
            2,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported,
        );
        let second = logs
            .poll_due(now + 2 * AGENT_SESSION_LOG_DEBOUNCE)
            .expect("rev 2 request");
        assert_eq!(logs.inflight_len(), 2);

        assert!(logs.complete(
            second.token,
            reply(session, 2, &[1, 2]),
            now + 2 * AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert!(
            !logs.complete(
                first.token,
                reply(session, 1, &[1]),
                now + 2 * AGENT_SESSION_LOG_DEBOUNCE
            ),
            "the older reply must not overwrite the newer log"
        );
        let cached = logs.cached_log(session).unwrap();
        assert_eq!(cached.revision, 2);
        assert_eq!(cached.entries, vec![entry(1), entry(2)]);
        assert_eq!(
            logs.status(),
            &AgentSessionLogStatus::Ready {
                revision: 2,
                truncated: false
            }
        );
    }

    #[test]
    fn stale_replies_below_the_displayed_summary_are_discarded() {
        let mut logs = AgentSessionLogController::default();
        let session = id(4);
        let now = t0();
        logs.select(session, 5, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        // A newer summary lands while the reply for revision 5 is on its way.
        logs.summary_changed(
            session,
            6,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported,
        );
        assert!(
            !logs.complete(
                request.token,
                reply(session, 5, &[1]),
                now + AGENT_SESSION_LOG_DEBOUNCE
            ),
            "a reply older than the displayed summary is stale"
        );
        assert!(logs.cached_log(session).is_none());
    }

    #[test]
    fn activity_fences_stale_replies_before_the_summary_delta_lands() {
        let mut logs = AgentSessionLogController::default();
        let session = id(5);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        logs.activity(
            session,
            3,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported,
        );
        assert!(!logs.complete(
            request.token,
            reply(session, 1, &[1]),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        let next = logs
            .poll_due(now + 2 * AGENT_SESSION_LOG_DEBOUNCE)
            .expect("revision 3 request");
        assert_eq!(next.revision, 3);
        assert!(logs.complete(
            next.token,
            reply(session, 3, &[1, 2, 3]),
            now + 2 * AGENT_SESSION_LOG_DEBOUNCE
        ));
    }

    #[test]
    fn errors_degrade_and_a_newer_revision_recovers() {
        let mut logs = AgentSessionLogController::default();
        let session = id(6);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        assert!(logs.complete(
            request.token,
            Err(io::Error::new(io::ErrorKind::TimedOut, "timed out")),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        match logs.status() {
            AgentSessionLogStatus::Failed {
                revision: 1,
                message,
            } => {
                assert!(message.contains("timed out"), "{message}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(!logs.summary_changed(
            session,
            1,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported
        ));
        assert!(!logs.activity(
            session,
            1,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported
        ));
        assert!(!logs.has_pending(), "the failed revision is not retried");
        assert!(logs.activity(
            session,
            2,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported
        ));
        let retry = logs
            .poll_due(now + 2 * AGENT_SESSION_LOG_DEBOUNCE)
            .expect("retry due");
        assert!(logs.complete(
            retry.token,
            reply(session, 2, &[1, 2]),
            now + 2 * AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert!(matches!(
            logs.status(),
            AgentSessionLogStatus::Ready { revision: 2, .. }
        ));
    }

    #[test]
    fn unsupported_daemon_and_offline_node_never_schedule_a_fetch() {
        for (availability, expected) in [
            (
                AgentSessionLogAvailability::Unsupported,
                AgentSessionLogStatus::Unsupported,
            ),
            (
                AgentSessionLogAvailability::Offline,
                AgentSessionLogStatus::Offline,
            ),
        ] {
            let mut logs = AgentSessionLogController::default();
            let session = id(7);
            let now = t0();
            assert!(!logs.select(session, 1, now, availability));
            assert!(!logs.has_pending());
            assert_eq!(logs.status(), &expected);
            assert_eq!(logs.poll_due(now + Duration::from_secs(1)), None);
        }

        // Recovering availability reschedules the selected session's log.
        let mut logs = AgentSessionLogController::default();
        let session = id(8);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Offline);
        assert!(logs.set_availability(AgentSessionLogAvailability::Supported, now));
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("fetch resumes after reconnect");
        assert_eq!((request.id, request.revision), (session, 1));

        // A reply error that reveals an old daemon degrades to Unsupported.
        assert!(logs.complete(
            request.token,
            Err(io::Error::new(io::ErrorKind::Unsupported, "old daemon")),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert_eq!(logs.status(), &AgentSessionLogStatus::Unsupported);
        assert!(!logs.has_pending());
    }

    #[test]
    fn removal_and_reset_clean_the_cache_and_inflight_work() {
        let mut logs = AgentSessionLogController::default();
        let first = id(9);
        let second = id(10);
        let now = t0();
        logs.select(first, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("first request");
        logs.complete(
            request.token,
            reply(first, 1, &[1]),
            now + AGENT_SESSION_LOG_DEBOUNCE,
        );

        logs.select(second, 1, now, AgentSessionLogAvailability::Supported);
        let in_flight = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("second request");

        // Removing the selected session clears selection, cache and replies;
        // it must not choose a tab (the tab state lives outside this module).
        assert!(logs.session_removed(second));
        assert_eq!(logs.selected(), None);
        assert_eq!(logs.status(), &AgentSessionLogStatus::Idle);
        assert!(logs.cached_log(second).is_none());
        assert!(!logs.complete(
            in_flight.token,
            reply(second, 1, &[1]),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert!(
            logs.cached_log(first).is_some(),
            "another session's log is untouched by removal"
        );

        logs.reset();
        assert_eq!(logs.cache_len(), 0);
        assert_eq!(logs.selected(), None);
        assert_eq!(logs.status(), &AgentSessionLogStatus::Idle);
    }

    #[test]
    fn cache_is_bounded_and_evicts_least_recently_used() {
        let mut logs = AgentSessionLogController::default();
        let now = t0();
        let count = MAX_AGENT_SESSION_LOG_CACHE + 4;
        for n in 0..count {
            let session = id(100 + n as u128);
            logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
            let request = logs
                .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
                .expect("request due");
            assert!(logs.complete(
                request.token,
                reply(session, 1, &[1]),
                now + AGENT_SESSION_LOG_DEBOUNCE
            ));
        }
        assert_eq!(logs.cache_len(), MAX_AGENT_SESSION_LOG_CACHE);
        assert!(
            logs.cached_log(id(100)).is_none(),
            "the oldest cache entry is evicted"
        );
        assert!(logs.cached_log(id(100 + (count - 1) as u128)).is_some());
    }

    #[test]
    fn replies_are_sorted_and_clipped_to_the_ring_bounds() {
        let mut logs = AgentSessionLogController::default();
        let session = id(11);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        let seqs: Vec<u64> = (1..=(MAX_AGENT_SESSION_LOG_ENTRIES as u64 + 5)).collect();
        assert!(logs.complete(
            request.token,
            reply(session, 1, &seqs),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        let cached = logs.cached_log(session).unwrap();
        assert_eq!(cached.entries.len(), MAX_AGENT_SESSION_LOG_ENTRIES);
        assert_eq!(cached.entries.first().unwrap().seq, 6);
        assert!(cached.truncated);
        assert!(cached.older_entries_dropped());
        assert_eq!(
            logs.status_message().as_deref(),
            Some(t(L10nKey::AgentSessionLogOlderDropped))
        );
    }

    #[test]
    fn switching_to_a_tab_stops_pending_work_but_keeps_the_workspace_cache() {
        let mut logs = AgentSessionLogController::default();
        let session = id(12);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        logs.complete(
            request.token,
            reply(session, 1, &[1]),
            now + AGENT_SESSION_LOG_DEBOUNCE,
        );
        logs.activity(
            session,
            2,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Supported,
        );
        assert!(logs.has_pending());
        assert!(logs.deselect(now + AGENT_SESSION_LOG_DEBOUNCE));
        assert_eq!(logs.selected(), None);
        assert!(!logs.has_pending());
        assert_eq!(logs.status(), &AgentSessionLogStatus::Idle);
        assert!(logs.cached_log(session).is_some());
        assert_eq!(logs.poll_due(now + Duration::from_secs(1)), None);
    }

    #[test]
    fn a_dropped_control_link_degrades_to_offline_and_recovers_on_reconnect() {
        let mut logs = AgentSessionLogController::default();
        let session = id(14);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        assert!(logs.complete(
            request.token,
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "control connection is down"
            )),
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert_eq!(logs.status(), &AgentSessionLogStatus::Offline);
        assert_eq!(
            logs.status_message().as_deref(),
            Some(t(L10nKey::AgentSessionLogOffline))
        );
        assert!(!logs.summary_changed(
            session,
            1,
            now + AGENT_SESSION_LOG_DEBOUNCE,
            AgentSessionLogAvailability::Offline
        ));
        assert!(!logs.has_pending());

        // Reconnect restores Supported and schedules a fresh fetch.
        assert!(logs.set_availability(
            AgentSessionLogAvailability::Supported,
            now + AGENT_SESSION_LOG_DEBOUNCE
        ));
        let retry = logs
            .poll_due(now + 2 * AGENT_SESSION_LOG_DEBOUNCE)
            .expect("fetch resumes after reconnect");
        assert!(logs.complete(
            retry.token,
            reply(session, 1, &[1]),
            now + 2 * AGENT_SESSION_LOG_DEBOUNCE
        ));
        assert!(matches!(
            logs.status(),
            AgentSessionLogStatus::Ready { revision: 1, .. }
        ));
    }

    #[test]
    fn replies_over_the_byte_cap_keep_only_the_newest_tail() {
        use tty7_core::core::agent_session::AgentSessionEventKind;
        let mut logs = AgentSessionLogController::default();
        let session = id(13);
        let now = t0();
        logs.select(session, 1, now, AgentSessionLogAvailability::Supported);
        let request = logs
            .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
            .expect("request due");
        let big = "x".repeat(200_000);
        let reply = Ok(ControlLogReply {
            task: None,
            operation: None,
            id: session,
            revision: 1,
            entries: vec![
                AgentSessionLogEntry {
                    seq: 1,
                    at_ms: 1,
                    event: AgentSessionEventKind::Reply { text: big.clone() },
                },
                AgentSessionLogEntry {
                    seq: 2,
                    at_ms: 2,
                    event: AgentSessionEventKind::Reply { text: big },
                },
            ],
            truncated: false,
        });
        assert!(logs.complete(request.token, reply, now + AGENT_SESSION_LOG_DEBOUNCE));
        let cached = logs.cached_log(session).unwrap();
        assert_eq!(cached.entries.len(), 1);
        assert_eq!(cached.entries[0].seq, 2);
        assert!(agent_session_log_bytes(&cached.entries) <= MAX_AGENT_SESSION_LOG_BYTES);
        assert!(cached.truncated);
        assert!(cached.older_entries_dropped());
    }

    fn decision_summary(
        id: AgentSessionId,
        request_id: Option<&str>,
        waiting: bool,
    ) -> AgentSessionSummary {
        let waiting_summary = waiting.then(|| tty7_core::core::agent_session::WaitingSummary {
            kind: tty7_core::core::agent_session::WaitingKind::Permission,
            summary: Some("Bash".into()),
            request_id: request_id.map(str::to_string),
            since_ms: 1,
        });
        AgentSessionSummary {
            id,
            workspace: tty7_core::core::session::WorkspaceId::new(),
            parent: None,
            agent: "claude".into(),
            title: "decision".into(),
            cwd: None,
            project_root: None,
            group: None,
            phase: tty7_core::core::agent_session::SessionPhase::Running,
            status: if waiting {
                tty7_core::core::cli_agent::AgentStatus::Waiting
            } else {
                tty7_core::core::cli_agent::AgentStatus::Working
            },
            outcome: None,
            current: None,
            waiting: waiting_summary,
            created_at: 1,
            started_at: Some(1),
            last_activity_at: 1,
            ended_at: None,
            lost_at: None,
            external_id: None,
            external_sub_id: None,
            instance: None,
            resumable: true,
            capabilities: tty7_core::core::agent_session::SessionCapabilities {
                decision_via_hook: true,
                input_channel: false,
            },
            reported_by: tty7_core::core::agent_session::ReportedBy::Hook,
            revision: 1,
        }
    }

    #[test]
    fn decision_controller_never_completes_optimistically_and_handles_every_outcome() {
        let mut controller = AgentSessionDecisionController::default();
        let session = id(30);
        let request_id = "req-ui-1";
        let token = controller
            .begin(session, request_id, AgentSessionDecision::Allow)
            .expect("first attempt starts");
        assert!(matches!(
            controller.status_for(session, request_id),
            Some(AgentSessionDecisionStatus::Sending { .. })
        ));
        assert_eq!(controller.status_for(id(31), request_id), None);
        assert_eq!(controller.status_for(session, "other"), None);
        assert!(
            controller
                .begin(session, request_id, AgentSessionDecision::Deny)
                .is_none(),
            "a sending attempt locks the buttons"
        );
        assert!(controller.acknowledge(token));
        assert!(!controller.acknowledge(token), "ack is single use");
        assert!(matches!(
            controller.status_for(session, request_id),
            Some(AgentSessionDecisionStatus::Sent { .. })
        ));
        // The sent state is not completion: while waiting is unchanged, no
        // optimistic resolution happens.
        assert!(!controller.summary_changed(&decision_summary(session, Some(request_id), true)));
        assert!(matches!(
            controller.status_for(session, request_id),
            Some(AgentSessionDecisionStatus::Sent { .. })
        ));
        // An authoritative delta clearing/replacing the waiting request is the
        // only source of Resolved.
        assert!(controller.summary_changed(&decision_summary(session, None, false)));
        assert!(matches!(
            controller.status_for(session, request_id),
            Some(AgentSessionDecisionStatus::Resolved { .. })
        ));
        assert!(
            controller
                .begin(session, request_id, AgentSessionDecision::Allow)
                .is_none(),
            "resolved request stays locked"
        );

        // A new request id starts clean; timeout failure is retryable and
        // NotFound means the request is gone.
        let request2 = "req-ui-2";
        let token2 = controller
            .begin(session, request2, AgentSessionDecision::Deny)
            .expect("new request");
        assert!(controller.fail(
            token2,
            &io::Error::new(io::ErrorKind::TimedOut, "timed out"),
        ));
        match controller.status_for(session, request2) {
            Some(AgentSessionDecisionStatus::Failed { timed_out, .. }) => assert!(timed_out),
            other => panic!("expected timed-out failure, got {other:?}"),
        }
        let token3 = controller
            .begin(session, request2, AgentSessionDecision::Deny)
            .expect("failed request can retry");
        assert!(!controller.fail(token2, &io::Error::new(io::ErrorKind::Other, "stale")));
        assert!(controller.fail(
            token3,
            &io::Error::new(io::ErrorKind::NotFound, "no such pending"),
        ));
        assert!(matches!(
            controller.status_for(session, request2),
            Some(AgentSessionDecisionStatus::Gone { .. })
        ));
        assert!(
            controller
                .begin(session, request2, AgentSessionDecision::Deny)
                .is_none(),
            "gone request stays locked"
        );
        // Sent attempts cannot fail retroactively, and removal/deselect/reset
        // clear the attempt.
        let token4 = controller
            .begin(session, "req-ui-3", AgentSessionDecision::Allow)
            .unwrap();
        assert!(controller.acknowledge(token4));
        assert!(!controller.fail(token4, &io::Error::other("late failure")));
        assert!(!controller.session_removed(id(99)));
        assert!(controller.session_removed(session));
        assert_eq!(controller.status_for(session, "req-ui-3"), None);
        let token5 = controller
            .begin(session, "req-ui-4", AgentSessionDecision::Allow)
            .unwrap();
        assert!(controller.deselect());
        assert_eq!(controller.status_for(session, "req-ui-4"), None);
        let _ = controller.begin(session, "req-ui-5", AgentSessionDecision::Allow);
        controller.reset();
        assert_eq!(controller.status_for(session, "req-ui-5"), None);
        let _ = token5;
    }
}
