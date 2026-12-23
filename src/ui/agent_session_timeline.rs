//! The activity timeline of a virtual agent session's detail page.
//!
//! The log is a flat list of normalized events, the same for every agent. This
//! module turns it into the rows a person reads: a tool call is one row from
//! its start to its end, prose stands out from tool calls, and long text folds.
//! Nothing here looks at which agent wrote the log.

use std::collections::HashSet;

use gpui::{AnyElement, Context, SharedString, div, prelude::*, px, rems};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};
use tty7_core::core::agent_session::{
    ActivityCall, ActivityPhase, AgentSessionEventKind, AgentSessionId, AgentSessionLogEntry,
    normalize_agent_session_event, normalize_error_message, normalize_prompt, normalize_reply,
    sanitize_single_line,
};

use crate::ui::agent_session::{outcome_label, waiting_kind_label};
use crate::ui::agent_session_data::{AgentSessionLogStatus, CachedAgentSessionLog};
use crate::ui::app::Tty7App;
use crate::ui::diff_overlay::tabular;
use crate::ui::github::detail::short_duration;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// UI-side cap on one line of event text, on top of the daemon's own clipping.
const LINE_BYTES: usize = 512;
/// Prose longer than this starts folded.
const FOLD_CHARS: usize = 600;
const FOLD_LINES: usize = 8;
/// A tool name longer than this may not fit its column.
const NAME_CHARS: usize = 20;
/// How close to the end still counts as reading the end.
const FOLLOW_SLACK: f32 = 24.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionTimelineKind {
    Start,
    Prompt,
    Tool,
    Waiting,
    Reply,
    TurnDone,
    Error,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolState {
    Running,
    Finished,
    Failed,
    /// The log moved on without an end for this call. Some agents report no
    /// end for a call that failed, so this is not called a failure or success.
    Unreported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolCall {
    pub state: ToolState,
    /// As the agent reports it, else from start to end when the two surely
    /// belong together.
    pub duration_ms: Option<u64>,
    /// What the end said, when that is not just the call again. The error when
    /// the call failed.
    pub result: Option<String>,
    /// What the agent says the call is for.
    pub purpose: Option<String>,
    /// `body` without the `cd` a shell command often opens with.
    pub line: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSessionTimelineRow {
    pub seq: u64,
    pub at_ms: u64,
    pub kind: AgentSessionTimelineKind,
    pub heading: String,
    /// The waiting kind, when the event carries one.
    pub detail: Option<String>,
    /// Sanitized, clipped event text (or the outcome label for `End`).
    pub body: String,
    /// Set on `Tool` rows and only there.
    pub tool: Option<ToolCall>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentSessionTimelineNotice {
    Loading,
    Unsupported,
    Offline,
    Failed(String),
    Empty,
    OlderDropped,
}

impl AgentSessionTimelineNotice {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Loading => t(L10nKey::AgentSessionLogLoading).to_string(),
            Self::Unsupported => t(L10nKey::AgentSessionLogUnsupported).to_string(),
            Self::Offline => t(L10nKey::AgentSessionLogOffline).to_string(),
            Self::Failed(error) => t_fmt(L10nKey::AgentSessionLogError, &[("error", error)]),
            Self::Empty => t(L10nKey::AgentSessionLogEmpty).to_string(),
            Self::OlderDropped => t(L10nKey::AgentSessionLogOlderDropped).to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentSessionTimelineView {
    pub rows: Vec<AgentSessionTimelineRow>,
    pub notices: Vec<AgentSessionTimelineNotice>,
}

impl AgentSessionTimelineView {
    /// Leave out the prompt that is `task` word for word: the page shows the
    /// task at its top.
    pub(crate) fn drop_prompt(&mut self, task: &str) {
        let first = self
            .rows
            .iter()
            .position(|row| row.kind == AgentSessionTimelineKind::Prompt);
        if let Some(first) = first.filter(|at| self.rows[*at].body == task) {
            self.rows.remove(first);
        }
    }

    /// The newest tool call still running.
    pub(crate) fn running_tool(&self) -> Option<&AgentSessionTimelineRow> {
        self.rows.iter().rev().find(|row| {
            row.tool
                .as_ref()
                .is_some_and(|tool| tool.state == ToolState::Running)
        })
    }
}

/// What the reader has opened on the detail page.
#[derive(Debug, Default)]
pub(crate) struct AgentSessionDetailUi {
    /// Ids, paths and unavailable actions are shown. Kept across sessions:
    /// whoever wants them wants them for the next one too.
    pub details_open: bool,
    session: Option<AgentSessionId>,
    /// Rows switched away from how they start, by log sequence number.
    toggled: HashSet<u64>,
    /// The whole task is shown, not just how it begins.
    task_open: bool,
    /// The reader scrolled away from the end, so new rows must not take them
    /// back to it.
    paused: bool,
}

impl AgentSessionDetailUi {
    /// Forget what belonged to the session that was on screen.
    pub(crate) fn reset(&mut self) {
        self.session = None;
        self.toggled.clear();
        self.task_open = false;
        self.paused = false;
    }

    fn is_toggled(&self, id: AgentSessionId, seq: u64) -> bool {
        self.session == Some(id) && self.toggled.contains(&seq)
    }

    pub(crate) fn is_task_open(&self, id: AgentSessionId) -> bool {
        self.session == Some(id) && self.task_open
    }

    pub(crate) fn toggle_task(&mut self, id: AgentSessionId) {
        let ui = self.on(id);
        ui.task_open = !ui.task_open;
    }

    fn follows(&self, id: AgentSessionId) -> bool {
        self.session != Some(id) || !self.paused
    }

    fn on(&mut self, id: AgentSessionId) -> &mut Self {
        if self.session != Some(id) {
            self.reset();
            self.session = Some(id);
        }
        self
    }

    /// Opening a row holds the page still, or the row would run off the top.
    fn toggle_row(&mut self, id: AgentSessionId, seq: u64) {
        let ui = self.on(id);
        if !ui.toggled.remove(&seq) {
            ui.toggled.insert(seq);
        }
        ui.paused = true;
    }

    fn scrolled(&mut self, id: AgentSessionId, at_end: bool) {
        self.on(id).paused = !at_end;
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// Tools whose summary is a shell command line.
fn runs_a_shell(tool: &str) -> bool {
    matches!(
        tool.trim().to_ascii_lowercase().as_str(),
        "bash"
            | "sh"
            | "zsh"
            | "shell"
            | "local_shell"
            | "powershell"
            | "exec"
            | "exec_command"
            | "command"
            | "command_execution"
            | "commandexecution"
            | "run_command"
            | "run_shell_command"
            | "terminal"
            | "execute"
    )
}

/// The byte length of the shell word `text` starts with. `None` for a word
/// this does not read: an open quote, or an unquoted substitution, whose
/// spaces do not end the word.
fn shell_word_len(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => {
                chars.next();
            }
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, '`') => return None,
            (None, '$') if chars.peek().is_some_and(|(_, next)| *next == '(') => return None,
            (None, ch) if ch.is_whitespace() || matches!(ch, ';' | '&' | '|') => {
                return (at > 0).then_some(at);
            }
            _ => {}
        }
    }
    quote.is_none().then_some(text.len())
}

/// A command without the `cd <dir>` it opens with, which says where rather
/// than what and hides the rest of the line. Unchanged when there is nothing
/// after the `cd`, when the `cd` decides whether the rest runs (`||`), and when
/// there is more to the `cd` than a directory: an option or a redirection.
///
/// The daemon joins lines with a space, so `cd /repo git status` is two lines.
fn without_leading_cd(command: &str) -> &str {
    let Some(rest) = command.trim_start().strip_prefix("cd ") else {
        return command;
    };
    let rest = rest.trim_start();
    if rest.starts_with('-') {
        return command;
    }
    let Some(word) = shell_word_len(rest) else {
        return command;
    };
    let after = rest[word..].trim_start();
    let after = after
        .strip_prefix("&&")
        .or_else(|| after.strip_prefix(';'))
        .unwrap_or(after)
        .trim_start();
    // `2>` redirects as well as `>` does.
    let past_fd = after.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if after.is_empty() || after.starts_with(['|', '&', ';']) || past_fd.starts_with(['>', '<']) {
        return command;
    }
    after
}

fn tool_line(tool: Option<&str>, body: &str) -> String {
    match tool {
        Some(tool) if runs_a_shell(tool) => without_leading_cd(body).to_string(),
        _ => body.to_string(),
    }
}

fn plain_row(
    entry: &AgentSessionLogEntry,
    kind: AgentSessionTimelineKind,
    heading: &str,
    detail: Option<String>,
    body: String,
) -> AgentSessionTimelineRow {
    AgentSessionTimelineRow {
        seq: entry.seq,
        at_ms: entry.at_ms,
        kind,
        heading: heading.to_string(),
        detail,
        body,
        tool: None,
    }
}

fn tool_row(
    entry: &AgentSessionLogEntry,
    tool: Option<&str>,
    body: String,
    state: ToolState,
    call: Option<&ActivityCall>,
) -> AgentSessionTimelineRow {
    AgentSessionTimelineRow {
        seq: entry.seq,
        at_ms: entry.at_ms,
        kind: AgentSessionTimelineKind::Tool,
        heading: tool
            .map(str::to_string)
            .unwrap_or_else(|| t(L10nKey::AgentSessionToolUnnamed).to_string()),
        detail: None,
        tool: Some(ToolCall {
            state,
            duration_ms: call.and_then(|call| call.duration_ms),
            result: call.and_then(|call| call.error.clone()),
            purpose: call.and_then(|call| call.description.clone()),
            line: tool_line(tool, &body),
        }),
        body,
    }
}

/// A start whose end has not been seen.
struct OpenCall {
    row: usize,
    /// The agent's own id for the call, when it reports one.
    id: Option<String>,
    tool: Option<String>,
    /// Some other call ended after this one started.
    others_ended: bool,
    /// An end that could have been this call's was put down to another.
    doubtful: bool,
}

/// The start an end belongs to. The call's id settles it where the agent
/// reports one. Otherwise a match is by tool and text; `sure` is false when
/// several calls would fit.
fn matching_start(
    open: &[OpenCall],
    rows: &[AgentSessionTimelineRow],
    id: Option<&str>,
    tool: Option<&str>,
    summary: &str,
) -> Option<(usize, bool)> {
    if let Some(at) = id.and_then(|id| open.iter().position(|c| c.id.as_deref() == Some(id))) {
        return Some((at, true));
    }
    // Two ids that differ are two calls, however alike.
    let fits = |call: &OpenCall| {
        (id.is_none() || call.id.is_none())
            && match (call.tool.as_deref(), tool) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    };
    let running = |call: &OpenCall| {
        rows[call.row]
            .tool
            .as_ref()
            .is_some_and(|t| t.state == ToolState::Running)
    };
    let same_text = |call: &OpenCall| !summary.is_empty() && rows[call.row].body == summary;
    // The same command twice: run side by side, either will do; run again after
    // a try that never ended, the end is the newer one's. So the newest, and
    // one still running before one given up on.
    let newest = |pred: &dyn Fn(&OpenCall) -> bool| {
        let at = open.iter().rposition(pred)?;
        let only = open.iter().filter(|call| pred(call)).count() == 1;
        Some((at, only && !open[at].doubtful))
    };
    if let Some(found) = newest(&|c| fits(c) && same_text(c) && running(c))
        .or_else(|| newest(&|c| fits(c) && same_text(c)))
    {
        return Some(found);
    }
    let candidates = open.iter().filter(|c| fits(c) && running(c)).count();
    let at = open.iter().position(|c| fits(c) && running(c))?;
    match candidates {
        1 => Some((at, !open[at].doubtful)),
        // Which of them ended is anyone's guess. Text would land on the wrong
        // call; an end without any only takes one off the running ones.
        _ if summary.is_empty() => Some((at, false)),
        _ => None,
    }
}

/// The rows for a log, oldest first. `active` is whether the session is still
/// going: once it is over, nothing in it is running.
pub(crate) fn timeline_rows(
    entries: &[AgentSessionLogEntry],
    active: bool,
) -> Vec<AgentSessionTimelineRow> {
    let mut entries: Vec<&AgentSessionLogEntry> = entries.iter().collect();
    entries.sort_by_key(|entry| entry.seq);
    let mut rows: Vec<AgentSessionTimelineRow> = Vec::with_capacity(entries.len());
    let mut open: Vec<OpenCall> = Vec::new();

    fn give_up(rows: &mut [AgentSessionTimelineRow], call: &OpenCall) {
        if let Some(tool) = rows[call.row].tool.as_mut() {
            tool.state = ToolState::Unreported;
        }
    }

    for entry in entries {
        let event = normalize_agent_session_event(&entry.event);
        // An agent speaks, or a turn turns over, only once its tools are done.
        if matches!(
            event,
            AgentSessionEventKind::Prompt { .. }
                | AgentSessionEventKind::Reply { .. }
                | AgentSessionEventKind::TurnDone
                | AgentSessionEventKind::End { .. }
        ) {
            for call in &open {
                give_up(&mut rows, call);
            }
        }
        match event {
            AgentSessionEventKind::Start => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::Start,
                t(L10nKey::AgentSessionEventStart),
                None,
                String::new(),
            )),
            AgentSessionEventKind::Prompt { text } => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::Prompt,
                t(L10nKey::AgentSessionEventPrompt),
                None,
                normalize_prompt(&text),
            )),
            AgentSessionEventKind::Activity {
                phase: ActivityPhase::Start,
                tool,
                summary,
                call,
            } => {
                let tool = named(tool);
                // A new call after another ended: a call from before both was
                // in an earlier batch, and that batch is over.
                for call in open.iter().filter(|call| call.others_ended) {
                    give_up(&mut rows, call);
                }
                rows.push(tool_row(
                    entry,
                    tool.as_deref(),
                    summary,
                    ToolState::Running,
                    call.as_ref(),
                ));
                open.push(OpenCall {
                    row: rows.len() - 1,
                    id: call.and_then(|call| call.id),
                    tool,
                    others_ended: false,
                    doubtful: false,
                });
            }
            AgentSessionEventKind::Activity {
                phase: ActivityPhase::End,
                tool,
                summary,
                call: told,
            } => {
                let tool = named(tool);
                let state = match told.as_ref().and_then(|told| told.failed) {
                    Some(true) => ToolState::Failed,
                    _ => ToolState::Finished,
                };
                let id = told.as_ref().and_then(|told| told.id.as_deref());
                match matching_start(&open, &rows, id, tool.as_deref(), &summary) {
                    Some((at, sure)) => {
                        let call = open.remove(at);
                        if !sure {
                            for other in &mut open {
                                let same_tool = match (&other.tool, &tool) {
                                    (Some(a), Some(b)) => a == b,
                                    _ => true,
                                };
                                other.doubtful |= same_tool
                                    && (summary.is_empty() || rows[other.row].body == summary);
                            }
                        }
                        let row = &mut rows[call.row];
                        let started = row.at_ms;
                        let told = told.unwrap_or_default();
                        let result = told.error.or_else(|| {
                            (!summary.is_empty() && summary != row.body).then_some(summary)
                        });
                        if let Some(tool) = row.tool.as_mut() {
                            tool.state = state;
                            tool.duration_ms = told
                                .duration_ms
                                .or_else(|| sure.then(|| entry.at_ms.saturating_sub(started)));
                            tool.result = result;
                            tool.purpose = tool.purpose.take().or(told.description);
                        }
                    }
                    // Its start was evicted from the ring, or is anyone's.
                    None => rows.push(tool_row(
                        entry,
                        tool.as_deref(),
                        summary,
                        state,
                        told.as_ref(),
                    )),
                }
                for call in &mut open {
                    call.others_ended = true;
                }
            }
            AgentSessionEventKind::Waiting {
                kind,
                summary,
                request_id: _,
            } => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::Waiting,
                t(L10nKey::AgentSessionEventWaiting),
                Some(waiting_kind_label(kind).to_string()),
                summary
                    .map(|s| sanitize_single_line(&s, LINE_BYTES))
                    .unwrap_or_default(),
            )),
            AgentSessionEventKind::Reply { text } => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::Reply,
                t(L10nKey::AgentSessionEventReply),
                None,
                normalize_reply(&text),
            )),
            AgentSessionEventKind::TurnDone => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::TurnDone,
                t(L10nKey::AgentSessionEventTurnDone),
                None,
                String::new(),
            )),
            AgentSessionEventKind::Error { message } => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::Error,
                t(L10nKey::AgentSessionEventError),
                None,
                normalize_error_message(&message),
            )),
            AgentSessionEventKind::End { outcome } => rows.push(plain_row(
                entry,
                AgentSessionTimelineKind::End,
                t(L10nKey::AgentSessionEventEnd),
                None,
                outcome_label(outcome).unwrap_or_default().to_string(),
            )),
        }
    }
    if !active {
        for call in &open {
            give_up(&mut rows, call);
        }
    }
    rows
}

fn named(tool: Option<String>) -> Option<String> {
    tool.map(|tool| sanitize_single_line(&tool, LINE_BYTES))
        .filter(|tool| !tool.is_empty())
}

pub(crate) fn timeline_view(
    status: &AgentSessionLogStatus,
    cached: Option<&CachedAgentSessionLog>,
    stale: bool,
    active: bool,
) -> AgentSessionTimelineView {
    let rows = cached
        .map(|cached| timeline_rows(&cached.entries, active))
        .unwrap_or_default();
    let mut notices = Vec::new();
    let offline = stale || matches!(status, AgentSessionLogStatus::Offline);
    match status {
        _ if offline => notices.push(AgentSessionTimelineNotice::Offline),
        // Every event of a working session fetches the log again. What was
        // read before stays on screen meanwhile, or the page would blink.
        AgentSessionLogStatus::Idle | AgentSessionLogStatus::Loading { .. } => {
            if rows.is_empty() {
                notices.push(AgentSessionTimelineNotice::Loading);
            }
        }
        AgentSessionLogStatus::Unsupported => {
            return AgentSessionTimelineView {
                rows: Vec::new(),
                notices: vec![AgentSessionTimelineNotice::Unsupported],
            };
        }
        AgentSessionLogStatus::Offline => {}
        AgentSessionLogStatus::Failed { message, .. } => {
            notices.push(AgentSessionTimelineNotice::Failed(sanitize_single_line(
                message, LINE_BYTES,
            )));
        }
        AgentSessionLogStatus::Ready { .. } => {
            if rows.is_empty() {
                notices.push(AgentSessionTimelineNotice::Empty);
            }
        }
    }
    if !rows.is_empty() && cached.is_some_and(CachedAgentSessionLog::older_entries_dropped) {
        notices.push(AgentSessionTimelineNotice::OlderDropped);
    }
    AgentSessionTimelineView { rows, notices }
}

/// `14:03`, on the clock of the machine the window is on.
fn clock_time(at_ms: u64) -> String {
    use chrono::TimeZone as _;
    i64::try_from(at_ms)
        .ok()
        .and_then(|ms| chrono::Local.timestamp_millis_opt(ms).single())
        .map(|at| at.format("%H:%M").to_string())
        .unwrap_or_default()
}

/// How a tool row says what became of the call, in words: the dot beside a
/// running one is not the only sign of it.
fn tool_status_text(tool: &ToolCall, at_ms: u64, now_ms: u64) -> String {
    let seconds = |ms: u64| short_duration((ms / 1000) as i64);
    match tool.state {
        ToolState::Running => {
            let running = t(L10nKey::AgentSessionPhaseRunning);
            match now_ms.saturating_sub(at_ms) {
                ms if ms < 1000 => running.to_string(),
                ms => format!("{running} · {}", seconds(ms)),
            }
        }
        // Under a second is not worth a number.
        ToolState::Finished | ToolState::Failed => {
            let took = tool.duration_ms.filter(|ms| *ms >= 1000).map(seconds);
            let failed = (tool.state == ToolState::Failed)
                .then(|| t(L10nKey::AgentSessionOutcomeFailed).to_string());
            [failed, took]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        }
        ToolState::Unreported => t(L10nKey::AgentSessionToolNoResult).to_string(),
    }
}

/// Whether a text is long enough to start folded.
fn runs_long(text: &str) -> bool {
    text.chars().count() > FOLD_CHARS || text.lines().count() > FOLD_LINES
}

// ---------------------------------------------------------------------------
// Drawing
// ---------------------------------------------------------------------------

impl Tty7App {
    /// Back to the end of the timeline with nothing opened, for a selection
    /// that is about to show something else.
    pub(crate) fn reset_agent_session_view(&mut self) {
        self.agent_session_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.agent_session_detail_ui.reset();
    }

    pub(crate) fn render_agent_session_timeline(
        &self,
        id: AgentSessionId,
        view: &AgentSessionTimelineView,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        if self.agent_session_detail_ui.follows(id) {
            self.agent_session_scroll.scroll_to_bottom();
        }

        // The page opens at the end, where a notice at the top is out of
        // sight; only the one about the top belongs there.
        let mut above = v_flex().gap_1();
        let mut rows = v_flex()
            .id("agent-session-timeline")
            .debug_selector(|| "agent-session-timeline".into())
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.agent_session_scroll)
            .on_scroll_wheel(cx.listener(
                move |this, event: &gpui::ScrollWheelEvent, window, _cx| {
                    let handle = &this.agent_session_scroll;
                    let dy = event.delta.pixel_delta(window.line_height()).y;
                    // The list has moved by `dy` already: its own listener is
                    // registered after this one, and the last one runs first.
                    let left = handle.max_offset().y + handle.offset().y;
                    let at_end = left <= px(FOLLOW_SLACK) && dy <= px(0.);
                    // Nothing to scroll: still at the end.
                    let fits = handle.max_offset().y <= px(0.);
                    this.agent_session_detail_ui.scrolled(id, at_end || fits);
                },
            ));
        for (index, notice) in view.notices.iter().enumerate() {
            let line = div()
                .id(("agent-session-timeline-notice", index))
                .text_sm()
                .text_color(match notice {
                    AgentSessionTimelineNotice::Failed(_) => danger,
                    _ => muted,
                })
                .child(notice.message());
            if *notice == AgentSessionTimelineNotice::OlderDropped {
                rows = rows.child(line.pb_2());
            } else {
                above = above.child(line);
            }
        }
        let last_reply = view
            .rows
            .iter()
            .rev()
            .find(|row| row.kind == AgentSessionTimelineKind::Reply)
            .map(|row| row.seq);
        for row in &view.rows {
            rows = rows.child(self.timeline_row(id, row, last_reply, now_ms, cx));
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap_2()
            .when(
                view.notices
                    .iter()
                    .any(|n| *n != AgentSessionTimelineNotice::OlderDropped),
                |page| page.child(above),
            )
            .child(rows)
            .into_any_element()
    }

    fn timeline_row(
        &self,
        id: AgentSessionId,
        row: &AgentSessionTimelineRow,
        last_reply: Option<u64>,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let clock = div()
            .flex_none()
            .w(rems(3.))
            .text_xs()
            .line_height(rems(1.25))
            .text_color(muted)
            .font_features(tabular())
            .child(clock_time(row.at_ms));
        let content = match row.kind {
            AgentSessionTimelineKind::Tool => return self.timeline_tool_row(id, row, now_ms, cx),
            AgentSessionTimelineKind::Prompt | AgentSessionTimelineKind::Reply => {
                self.timeline_prose(id, row, last_reply, cx)
            }
            AgentSessionTimelineKind::Start
            | AgentSessionTimelineKind::TurnDone
            | AgentSessionTimelineKind::End => h_flex()
                .gap_2()
                .text_xs()
                .line_height(rems(1.25))
                .text_color(muted)
                .child(row.heading.clone())
                .when(!row.body.is_empty(), |line| line.child(row.body.clone()))
                .into_any_element(),
            AgentSessionTimelineKind::Waiting | AgentSessionTimelineKind::Error => {
                let ink = if row.kind == AgentSessionTimelineKind::Error {
                    cx.theme().danger
                } else {
                    cx.theme().warning
                };
                v_flex()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .line_height(rems(1.25))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(ink)
                            .child(row.heading.clone())
                            .children(row.detail.clone()),
                    )
                    .when(!row.body.is_empty(), |block| {
                        block.child(div().text_sm().whitespace_normal().child(row.body.clone()))
                    })
                    .into_any_element()
            }
        };
        h_flex()
            .id(("agent-session-timeline-row", row.seq))
            .debug_selector({
                let seq = row.seq;
                move || format!("agent-session-timeline-row-{seq}")
            })
            .w_full()
            .items_start()
            .gap_2()
            .px_2()
            .py_1()
            .child(clock)
            .child(div().flex_1().min_w_0().child(content))
            .into_any_element()
    }

    /// One tool call on one line, opened to the whole command by a click.
    fn timeline_tool_row(
        &self,
        id: AgentSessionId,
        row: &AgentSessionTimelineRow,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(tool) = row.tool.as_ref() else {
            return div().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let foreground = cx.theme().foreground;
        let danger = cx.theme().danger;
        let mono = cx.theme().mono_font_family.clone();
        let hover = cx.global::<crate::ui::presets::Surfaces>().window.hover;
        let seq = row.seq;
        // The line cuts a long tool name; the names of MCP tools often are.
        let long_name = row.heading.chars().count() > NAME_CHARS;
        let opens = !row.body.is_empty() || tool.result.is_some() || long_name;
        let open = opens && self.agent_session_detail_ui.is_toggled(id, seq);
        let running = tool.state == ToolState::Running;
        let failed = tool.state == ToolState::Failed;
        let status = tool_status_text(tool, row.at_ms, now_ms);
        let line = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .text_xs()
            .line_height(rems(1.25))
            .child(
                div()
                    .flex_none()
                    .w(rems(3.))
                    .text_color(muted)
                    .font_features(tabular())
                    .child(clock_time(row.at_ms)),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(rems(10.))
                    .truncate()
                    .text_color(muted)
                    .child(row.heading.clone()),
            )
            // What the call is for says more than its command, which is then
            // there to recognize it by.
            .children(tool.purpose.clone().map(|purpose| {
                div()
                    .debug_selector(move || format!("agent-session-timeline-purpose-{seq}"))
                    .flex_none()
                    .max_w(gpui::relative(0.6))
                    .truncate()
                    .text_color(foreground)
                    .child(purpose)
            }))
            .child(
                div()
                    .debug_selector(move || format!("agent-session-timeline-command-{seq}"))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(mono.clone())
                    .text_color(if tool.purpose.is_some() {
                        muted
                    } else {
                        foreground
                    })
                    .child(tool.line.clone()),
            )
            .when(running, |line| {
                line.child(
                    div().flex_none().size(px(5.)).rounded_full().bg(gpui::rgb(
                        crate::core::cli_agent::AgentStatus::Working
                            .dot_rgb()
                            .unwrap_or(0x3B82F6),
                    )),
                )
            })
            .when(!status.is_empty(), |line| {
                line.child(
                    div()
                        .flex_none()
                        .text_color(if failed { danger } else { muted })
                        .font_features(tabular())
                        .child(status.clone()),
                )
            });
        let block = |text: String| {
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .font_family(mono.clone())
                .whitespace_normal()
                .child(text)
        };
        let aria = SharedString::from(
            [
                row.heading.as_str(),
                tool.purpose.as_deref().unwrap_or_default(),
                tool.line.as_str(),
                status.as_str(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" — "),
        );
        v_flex()
            .id(("agent-session-timeline-row", seq))
            .debug_selector(move || format!("agent-session-timeline-row-{seq}"))
            .w_full()
            .min_w_0()
            .flex_none()
            .px_2()
            .py(px(3.))
            .rounded(crate::ui::rounding::ROW_RADIUS)
            .child(line)
            .when(open, |column| {
                column.child(
                    v_flex()
                        .debug_selector(move || format!("agent-session-timeline-open-{seq}"))
                        .w_full()
                        .min_w_0()
                        .pl(rems(3.5))
                        .pt_1()
                        .pb_1()
                        .gap_1()
                        .when(long_name, |b| {
                            b.child(block(row.heading.clone()).text_color(muted))
                        })
                        .when(!row.body.is_empty(), |b| b.child(block(row.body.clone())))
                        .children(tool.result.clone().map(|text| {
                            block(text).text_color(if failed { danger } else { muted })
                        })),
                )
            })
            .when(opens, |column| {
                column
                    .role(gpui::Role::Button)
                    .aria_label(aria)
                    .cursor_pointer()
                    .hover(move |s| s.bg(gpui::rgb(hover)))
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.agent_session_detail_ui.toggle_row(id, seq);
                        cx.notify();
                    }))
            })
            .into_any_element()
    }

    /// What was asked and what the agent said. Long text starts folded, apart
    /// from the last reply, which is what the page was opened for.
    fn timeline_prose(
        &self,
        id: AgentSessionId,
        row: &AgentSessionTimelineRow,
        last_reply: Option<u64>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let seq = row.seq;
        let is_reply = row.kind == AgentSessionTimelineKind::Reply;
        let long = runs_long(&row.body);
        let starts_folded = long && last_reply != Some(seq);
        let folded = starts_folded != (long && self.agent_session_detail_ui.is_toggled(id, seq));
        let text = if is_reply {
            crate::ui::github::detail::safe_markdown(
                format!("agent-session-reply-{id}-{seq}"),
                &row.body,
                tty7_core::core::github::markdown::Images::None,
                cx,
            )
        } else {
            div()
                .whitespace_normal()
                .child(row.body.clone())
                .into_any_element()
        };
        v_flex()
            .w_full()
            .min_w_0()
            .text_sm()
            .when(!is_reply, |block| {
                block
                    .p_2()
                    .rounded(crate::ui::rounding::ROW_RADIUS)
                    .bg(cx.theme().secondary.opacity(0.35))
                    .child(div().text_xs().text_color(muted).child(row.heading.clone()))
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .when(folded, |d| d.max_h(rems(8.)).overflow_hidden())
                    .child(text),
            )
            .when(long, |block| {
                block.child(
                    div()
                        .id(("agent-session-timeline-fold", seq))
                        .debug_selector(move || format!("agent-session-timeline-fold-{seq}"))
                        .role(gpui::Role::Button)
                        .pt_1()
                        .text_xs()
                        .text_color(muted)
                        .cursor_pointer()
                        .child(if folded {
                            t(L10nKey::GitHubShowFullText)
                        } else {
                            t(L10nKey::GitHubShowLess)
                        })
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            this.agent_session_detail_ui.toggle_row(id, seq);
                            cx.notify();
                        })),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::core::agent_session::{
        AgentSessionDecision, AgentSessionSummary, MAX_AGENT_SESSION_PROMPT_BYTES, ReportedBy,
        SessionCapabilities, SessionOutcome, SessionPhase, WaitingKind, WaitingSummary,
    };
    use tty7_core::core::cli_agent::AgentStatus;
    use tty7_core::core::session::WorkspaceId;
    use tty7_core::core::tool_operation::ToolOperation;
    use tty7_core::daemon::control::RequestedOperation;

    fn session_id(n: u128) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{n:012x}").parse().unwrap()
    }

    fn entry(seq: u64, event: AgentSessionEventKind) -> AgentSessionLogEntry {
        AgentSessionLogEntry {
            seq,
            at_ms: seq * 1000,
            event,
        }
    }

    fn activity(seq: u64, phase: ActivityPhase, tool: &str, summary: &str) -> AgentSessionLogEntry {
        entry(
            seq,
            AgentSessionEventKind::Activity {
                phase,
                tool: (!tool.is_empty()).then(|| tool.to_string()),
                summary: summary.into(),
                call: None,
            },
        )
    }

    fn start(seq: u64, tool: &str, summary: &str) -> AgentSessionLogEntry {
        activity(seq, ActivityPhase::Start, tool, summary)
    }

    fn end(seq: u64, tool: &str, summary: &str) -> AgentSessionLogEntry {
        activity(seq, ActivityPhase::End, tool, summary)
    }

    /// `activity` with what the agent says about the call itself.
    fn told(
        seq: u64,
        phase: ActivityPhase,
        summary: &str,
        call: ActivityCall,
    ) -> AgentSessionLogEntry {
        entry(
            seq,
            AgentSessionEventKind::Activity {
                phase,
                tool: Some("Bash".into()),
                summary: summary.into(),
                call: Some(call),
            },
        )
    }

    fn call_id(id: &str) -> ActivityCall {
        ActivityCall {
            id: Some(id.into()),
            ..ActivityCall::default()
        }
    }

    fn reply(seq: u64, text: &str) -> AgentSessionLogEntry {
        entry(seq, AgentSessionEventKind::Reply { text: text.into() })
    }

    fn cached(
        id: AgentSessionId,
        revision: u64,
        entries: Vec<AgentSessionLogEntry>,
        truncated: bool,
    ) -> CachedAgentSessionLog {
        CachedAgentSessionLog::from_parts(id, revision, entries, truncated)
    }

    /// What each tool row says: its command, where the call stands, how long
    /// it took.
    fn calls(rows: &[AgentSessionTimelineRow]) -> Vec<(&str, ToolState, Option<u64>)> {
        rows.iter()
            .filter_map(|row| {
                let tool = row.tool.as_ref()?;
                Some((row.body.as_str(), tool.state, tool.duration_ms))
            })
            .collect()
    }

    #[test]
    fn timeline_renders_every_normalized_event_kind_and_clips_untrusted_text() {
        let long_prompt = format!("{} \x1b[31msecret\x1b[0m {}", "p".repeat(10_000), "tail");
        let long_reply = format!("\x1b]0;title\x07{}", "r".repeat(20_000));
        let entries = vec![
            entry(1, AgentSessionEventKind::Start),
            entry(2, AgentSessionEventKind::Prompt { text: long_prompt }),
            entry(
                3,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".into()),
                    summary: "cargo test".into(),
                    call: None,
                },
            ),
            entry(
                4,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::End,
                    tool: Some("Bash".into()),
                    summary: "exit 0".into(),
                    call: None,
                },
            ),
            entry(
                5,
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Bash: rm -rf target".into()),
                    request_id: Some("req-1".into()),
                },
            ),
            entry(6, AgentSessionEventKind::Reply { text: long_reply }),
            entry(7, AgentSessionEventKind::TurnDone),
            entry(
                8,
                AgentSessionEventKind::Error {
                    message: "tool failed".into(),
                },
            ),
            entry(
                9,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Succeeded,
                },
            ),
        ];
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 9,
                truncated: false,
            },
            Some(&cached(session_id(1), 9, entries, false)),
            false,
            true,
        );
        assert!(view.notices.is_empty());
        let kinds: Vec<_> = view.rows.iter().map(|r| r.kind).collect();
        assert_eq!(
            kinds,
            vec![
                AgentSessionTimelineKind::Start,
                AgentSessionTimelineKind::Prompt,
                AgentSessionTimelineKind::Tool,
                AgentSessionTimelineKind::Waiting,
                AgentSessionTimelineKind::Reply,
                AgentSessionTimelineKind::TurnDone,
                AgentSessionTimelineKind::Error,
                AgentSessionTimelineKind::End,
            ]
        );
        let prompt = &view.rows[1];
        assert!(
            !prompt.body.contains('\x1b'),
            "ANSI is stripped: {:?}",
            prompt.body
        );
        assert!(prompt.body.len() <= MAX_AGENT_SESSION_PROMPT_BYTES);
        let unsaid = AgentSessionEventKind::End {
            outcome: SessionOutcome::Unknown,
        };
        assert_eq!(
            timeline_rows(&[entry(1, unsaid)], false)[0].body,
            "",
            "nobody said how it went"
        );
        assert_eq!(view.rows[2].heading, "Bash");
        assert_eq!(view.rows[2].body, "cargo test");
        assert_eq!(
            view.rows[2].tool,
            Some(ToolCall {
                state: ToolState::Finished,
                duration_ms: Some(1000),
                result: Some("exit 0".into()),
                purpose: None,
                line: "cargo test".into(),
            }),
            "the end is part of the call's row"
        );
        assert_eq!(view.rows[3].detail.as_deref(), Some("Permission"));
        assert_eq!(view.rows[3].body, "Bash: rm -rf target");
        assert!(view.rows[4].body.len() <= 8192);
        assert!(!view.rows[4].body.contains('\x1b'));
        assert_eq!(view.rows[6].body, "tool failed");
        assert_eq!(view.rows[7].body, "Succeeded");
    }

    #[test]
    fn timeline_empty_loading_error_and_unsupported_states_are_distinct() {
        let id = session_id(2);
        let empty = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 1,
                truncated: false,
            },
            Some(&cached(id, 1, Vec::new(), false)),
            false,
            true,
        );
        assert!(empty.rows.is_empty());
        assert_eq!(empty.notices, vec![AgentSessionTimelineNotice::Empty]);
        assert_eq!(empty.notices[0].message(), t(L10nKey::AgentSessionLogEmpty));

        let loading = timeline_view(
            &AgentSessionLogStatus::Loading { revision: 2 },
            None,
            false,
            true,
        );
        assert_eq!(loading.notices, vec![AgentSessionTimelineNotice::Loading]);

        let unsupported = timeline_view(&AgentSessionLogStatus::Unsupported, None, false, true);
        assert_eq!(
            unsupported.notices,
            vec![AgentSessionTimelineNotice::Unsupported]
        );
        assert_eq!(
            unsupported.notices[0].message(),
            t(L10nKey::AgentSessionLogUnsupported)
        );

        let offline = timeline_view(&AgentSessionLogStatus::Offline, None, false, true);
        assert_eq!(offline.notices, vec![AgentSessionTimelineNotice::Offline]);
        assert_eq!(
            offline.notices[0].message(),
            t(L10nKey::AgentSessionLogOffline)
        );

        let failed = timeline_view(
            &AgentSessionLogStatus::Failed {
                revision: 3,
                message: "timed out".into(),
            },
            None,
            false,
            true,
        );
        assert_eq!(
            failed.notices,
            vec![AgentSessionTimelineNotice::Failed("timed out".into())]
        );
        assert!(failed.notices[0].message().contains("timed out"));
    }

    #[test]
    fn evicted_ring_and_truncated_reply_show_the_older_events_notice() {
        let id = session_id(3);
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 2,
                truncated: true,
            },
            Some(&cached(
                id,
                2,
                vec![entry(6, AgentSessionEventKind::TurnDone)],
                true,
            )),
            false,
            true,
        );
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.notices, vec![AgentSessionTimelineNotice::OlderDropped]);
        assert_eq!(
            view.notices[0].message(),
            t(L10nKey::AgentSessionLogOlderDropped)
        );
    }

    #[test]
    fn stale_parent_and_offline_cache_still_show_summary_and_last_rows() {
        let id = session_id(10);
        let log = cached(
            id,
            3,
            vec![entry(4, AgentSessionEventKind::TurnDone)],
            false,
        );
        let view = timeline_view(
            &AgentSessionLogStatus::Ready {
                revision: 3,
                truncated: false,
            },
            Some(&log),
            true,
            true,
        );
        assert_eq!(view.rows.len(), 1);
        assert!(view.notices.contains(&AgentSessionTimelineNotice::Offline));
        assert!(
            view.notices
                .contains(&AgentSessionTimelineNotice::OlderDropped)
        );
    }

    #[test]
    fn a_call_and_its_end_are_one_row() {
        let rows = timeline_rows(
            &[
                start(1, "Bash", "cargo test"),
                end(4, "Bash", "cargo test"),
                start(5, "Read", "src/main.rs"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("cargo test", ToolState::Finished, Some(3000)),
                ("src/main.rs", ToolState::Running, None),
            ]
        );
        assert_eq!(
            rows[0].tool.as_ref().unwrap().result,
            None,
            "an end that only repeats the command adds nothing"
        );
        assert_eq!((rows[0].seq, rows[0].at_ms), (1, 1000), "the start's own");
    }

    #[test]
    fn parallel_calls_are_told_apart_by_their_text() {
        let rows = timeline_rows(
            &[
                start(1, "Read", "a.rs"),
                start(2, "Read", "b.rs"),
                end(3, "Read", "b.rs"),
                end(6, "Read", "a.rs"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("a.rs", ToolState::Finished, Some(5000)),
                ("b.rs", ToolState::Finished, Some(1000)),
            ]
        );
    }

    #[test]
    fn an_end_that_could_be_anyones_gives_no_duration() {
        // Pi's ends carry no text at all.
        let rows = timeline_rows(
            &[
                start(1, "read", "a.rs"),
                start(2, "read", "b.rs"),
                end(3, "read", ""),
                end(6, "read", ""),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("a.rs", ToolState::Finished, None),
                ("b.rs", ToolState::Finished, None),
            ],
            "both are over, and which took how long is not known"
        );

        // Its text belongs to one of the two, and nothing says to which.
        let rows = timeline_rows(
            &[
                start(1, "bash", "make a"),
                start(2, "bash", "make b"),
                end(3, "bash", "exit 1"),
            ],
            true,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(
            calls(&rows),
            vec![
                ("make a", ToolState::Running, None),
                ("make b", ToolState::Running, None),
                ("exit 1", ToolState::Finished, None),
            ]
        );
    }

    #[test]
    fn a_command_run_again_takes_the_end_itself() {
        // The first run failed, and Claude says nothing about that.
        let rows = timeline_rows(
            &[
                start(1, "Bash", "make"),
                start(5, "Bash", "make"),
                end(7, "Bash", "make"),
                start(8, "Bash", "ls"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("make", ToolState::Unreported, None),
                ("make", ToolState::Finished, None),
                ("ls", ToolState::Running, None),
            ],
            "side by side is possible too, so no duration"
        );
    }

    #[test]
    fn a_calls_id_settles_which_end_is_whose() {
        use ActivityPhase::{End, Start};
        let rows = timeline_rows(
            &[
                told(1, Start, "make", call_id("a")),
                told(2, Start, "make", call_id("b")),
                told(3, Start, "make", call_id("c")),
                // Out of order, and the other's text does not mislead.
                told(4, End, "make", call_id("a")),
                told(
                    9,
                    End,
                    "",
                    ActivityCall {
                        duration_ms: Some(6500),
                        ..call_id("b")
                    },
                ),
                // Its start is gone: no other call takes it.
                told(10, End, "make", call_id("z")),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("make", ToolState::Finished, Some(3000)),
                ("make", ToolState::Finished, Some(6500)),
                ("make", ToolState::Running, None),
                ("make", ToolState::Finished, None),
            ]
        );
    }

    #[test]
    fn a_failed_call_says_so_and_why() {
        use ActivityPhase::{End, Start};
        let failure = |id: &str| ActivityCall {
            failed: Some(true),
            error: Some("Exit code 2".into()),
            duration_ms: Some(2000),
            description: Some("Build it".into()),
            ..call_id(id)
        };
        let rows = timeline_rows(
            &[
                told(1, Start, "make", call_id("a")),
                told(3, End, "make", failure("a")),
                // An end alone tells as much.
                told(4, End, "make", failure("evicted")),
            ],
            true,
        );
        assert_eq!(rows.len(), 2);
        for row in &rows {
            let tool = row.tool.as_ref().unwrap();
            assert_eq!(tool.state, ToolState::Failed);
            assert_eq!(tool.result.as_deref(), Some("Exit code 2"));
            assert_eq!(tool.purpose.as_deref(), Some("Build it"));
            assert_eq!(
                tool_status_text(tool, row.at_ms, 99_000),
                format!("{} · 2s", t(L10nKey::AgentSessionOutcomeFailed))
            );
        }
    }

    #[test]
    fn the_task_is_not_shown_again_as_the_first_prompt() {
        let prompt =
            |seq, text: &str| entry(seq, AgentSessionEventKind::Prompt { text: text.into() });
        let view = |entries: Vec<_>| {
            timeline_view(
                &AgentSessionLogStatus::Idle,
                Some(&cached(session_id(1), 1, entries, false)),
                false,
                true,
            )
        };
        let bodies = |view: &AgentSessionTimelineView| -> Vec<String> {
            view.rows.iter().map(|row| row.body.clone()).collect()
        };
        let mut same = view(vec![prompt(1, "do it"), reply(2, "ok"), prompt(3, "do it")]);
        same.drop_prompt("do it");
        assert_eq!(bodies(&same), ["ok", "do it"], "asked again is asked again");
        let mut other = view(vec![prompt(1, "go on"), prompt(2, "do it")]);
        other.drop_prompt("do it");
        assert_eq!(bodies(&other), ["go on", "do it"]);
    }

    #[test]
    fn two_runs_of_one_command_side_by_side_have_no_duration() {
        // Which end is whose is unknown at the first end, and so at the second.
        let rows = timeline_rows(
            &[
                start(1, "Read", "a.rs"),
                start(2, "Bash", "make"),
                start(3, "Bash", "make"),
                end(4, "Bash", "make"),
                end(9, "Bash", "make"),
                end(10, "Read", "a.rs"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("a.rs", ToolState::Finished, Some(9000)),
                ("make", ToolState::Finished, None),
                ("make", ToolState::Finished, None),
            ],
            "the other tool's call is not in doubt"
        );
    }

    #[test]
    fn a_call_the_log_moved_past_is_neither_running_nor_done() {
        // Claude reports no end for a call that failed.
        let rows = timeline_rows(
            &[
                start(1, "Bash", "cargo test"),
                start(2, "Read", "a.rs"),
                end(3, "Read", "a.rs"),
                start(4, "Bash", "cargo test"),
                end(9, "Bash", "cargo test"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows),
            vec![
                ("cargo test", ToolState::Unreported, None),
                ("a.rs", ToolState::Finished, Some(1000)),
                ("cargo test", ToolState::Finished, Some(5000)),
            ],
            "the end is the second run's, not the first's"
        );

        for after in [
            reply(2, "it failed"),
            entry(2, AgentSessionEventKind::TurnDone),
            entry(2, AgentSessionEventKind::Prompt { text: "go".into() }),
            entry(
                2,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Unknown,
                },
            ),
        ] {
            let rows = timeline_rows(&[start(1, "Bash", "make"), after], true);
            assert_eq!(calls(&rows), vec![("make", ToolState::Unreported, None)]);
        }
        // Waiting for permission is waiting for this very call.
        let rows = timeline_rows(
            &[
                start(1, "Bash", "make"),
                entry(
                    2,
                    AgentSessionEventKind::Waiting {
                        kind: WaitingKind::Permission,
                        summary: None,
                        request_id: None,
                    },
                ),
            ],
            true,
        );
        assert_eq!(calls(&rows), vec![("make", ToolState::Running, None)]);
    }

    #[test]
    fn a_call_given_up_on_still_takes_its_end() {
        let rows = timeline_rows(
            &[
                start(1, "Read", "a.rs"),
                start(2, "Bash", "make"),
                end(3, "Read", "a.rs"),
                start(4, "Read", "b.rs"),
                end(8, "Bash", "make"),
            ],
            true,
        );
        assert_eq!(
            calls(&rows)[1],
            ("make", ToolState::Finished, Some(6000)),
            "a call started alongside may outlive the next one's start"
        );
    }

    #[test]
    fn nothing_is_running_in_a_session_that_is_over() {
        let log = [start(1, "Bash", "make")];
        assert_eq!(
            calls(&timeline_rows(&log, true)),
            vec![("make", ToolState::Running, None)]
        );
        assert_eq!(
            calls(&timeline_rows(&log, false)),
            vec![("make", ToolState::Unreported, None)]
        );
    }

    #[test]
    fn an_end_whose_start_was_evicted_keeps_a_row() {
        let rows = timeline_rows(&[end(7, "Bash", "make"), end(8, "", "")], true);
        assert_eq!(
            calls(&rows),
            vec![
                ("make", ToolState::Finished, None),
                ("", ToolState::Finished, None),
            ]
        );
        assert_eq!(rows[1].heading, t(L10nKey::AgentSessionToolUnnamed));
    }

    #[test]
    fn a_shell_command_is_shown_without_the_cd_it_opens_with() {
        for (command, shown) in [
            ("cd /repo && cargo test", "cargo test"),
            ("cd /repo; cargo test", "cargo test"),
            ("cd /repo git status", "git status"),
            ("cd '/a b' && ls", "ls"),
            ("cd \"/a b\"/c && ls", "ls"),
            (r"cd /a\ b && ls", "ls"),
            ("cd $HOME/x && ls", "ls"),
            // Nothing after it, or the rest hangs on it.
            ("cd /repo", "cd /repo"),
            ("cd /repo &&", "cd /repo &&"),
            ("cd /repo || exit 1", "cd /repo || exit 1"),
            ("cd /repo | cat", "cd /repo | cat"),
            // More to it than a directory.
            ("cd -P /srv/app && make", "cd -P /srv/app && make"),
            ("cd -- /srv/app && make", "cd -- /srv/app && make"),
            (
                "cd /repo 2>/dev/null || exit 1",
                "cd /repo 2>/dev/null || exit 1",
            ),
            ("cd /repo >/dev/null && ls", "cd /repo >/dev/null && ls"),
            ("cd /repo && 7z x a.7z", "7z x a.7z"),
            // Not read, so not cut.
            ("cd $(git root) && ls", "cd $(git root) && ls"),
            ("cd `pwd` && ls", "cd `pwd` && ls"),
            ("cd '/open && ls", "cd '/open && ls"),
            ("cdrecord x", "cdrecord x"),
            ("ls", "ls"),
            ("", ""),
        ] {
            assert_eq!(without_leading_cd(command), shown, "{command}");
        }
        // The whole command is still there to open, and only a shell's text
        // is read as a command.
        let rows = timeline_rows(
            &[
                start(1, "Bash", "cd /repo && make"),
                start(2, "Task", "cd /repo && make"),
            ],
            true,
        );
        assert_eq!(rows[0].body, "cd /repo && make");
        assert_eq!(rows[0].tool.as_ref().unwrap().line, "make");
        assert_eq!(rows[1].tool.as_ref().unwrap().line, "cd /repo && make");
    }

    #[test]
    fn fetching_the_log_again_keeps_what_was_read_before() {
        let log = cached(
            session_id(5),
            3,
            vec![entry(1, AgentSessionEventKind::Start)],
            false,
        );
        let view = timeline_view(
            &AgentSessionLogStatus::Loading { revision: 4 },
            Some(&log),
            false,
            true,
        );
        assert_eq!(view.rows.len(), 1);
        assert!(view.notices.is_empty(), "{:?}", view.notices);
    }

    #[test]
    fn a_reader_who_scrolled_away_is_left_alone_until_the_next_session() {
        let (one, two) = (session_id(1), session_id(2));
        let mut ui = AgentSessionDetailUi {
            details_open: true,
            ..Default::default()
        };
        assert!(ui.follows(one));
        ui.scrolled(one, false);
        assert!(!ui.follows(one));
        ui.scrolled(one, true);
        assert!(ui.follows(one));
        ui.toggle_row(one, 7);
        assert!(ui.is_toggled(one, 7) && !ui.follows(one));
        assert!(!ui.is_toggled(two, 7) && ui.follows(two));
        ui.reset();
        assert!(!ui.is_toggled(one, 7) && ui.follows(one));
        assert!(ui.details_open, "kept: it is a preference, not a position");
    }

    #[test]
    fn the_status_of_a_call_is_said_in_words() {
        let call = |state, duration_ms| ToolCall {
            state,
            duration_ms,
            result: None,
            purpose: None,
            line: String::new(),
        };
        let text = |tool: ToolCall| tool_status_text(&tool, 1000, 66_000);
        let running = t(L10nKey::AgentSessionPhaseRunning);
        assert_eq!(
            text(call(ToolState::Running, None)),
            format!("{running} · 1m 5s")
        );
        assert_eq!(text(call(ToolState::Finished, Some(65_000))), "1m 5s");
        assert_eq!(text(call(ToolState::Finished, Some(400))), "");
        assert_eq!(text(call(ToolState::Finished, None)), "");
        assert_eq!(
            text(call(ToolState::Unreported, None)),
            t(L10nKey::AgentSessionToolNoResult)
        );
    }

    // -- the page as drawn --------------------------------------------------

    #[cfg(unix)]
    struct Page {
        app: gpui::Entity<Tty7App>,
        vcx: gpui::VisualTestContext,
        id: AgentSessionId,
        _streams: Vec<crate::daemon::transport::Stream>,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl Page {
        fn open(cx: &mut gpui::TestAppContext, log: Vec<AgentSessionLogEntry>) -> Self {
            let (app, mut vcx, streams) = crate::ui::app::test_window::harness_with_tabs(cx, 1);
            let dir = vcx.update(|_, cx| {
                crate::ui::local_link::LocalLink::install_test_agent_sessions_link(cx)
            });
            let id = session_id(1);
            let mut page = Self {
                app,
                vcx,
                id,
                _streams: streams,
                _dir: dir,
            };
            page.show(|_| ());
            page.app.update_in(&mut page.vcx, |app, _, cx| {
                assert!(app.select_agent_session(id, cx));
            });
            page.load(1, log);
            page
        }

        /// Put the session on the page's machine, as it stands after `change`.
        fn show(&mut self, change: impl FnOnce(&mut AgentSessionSummary)) {
            use tty7_core::core::machine::{Machine, Workspace};
            let ws = self.app.read_with(&self.vcx, |app, _| app.workspace);
            let mut session = summary(ws, self.id);
            change(&mut session);
            self.vcx.update(|_, cx| {
                crate::ui::machine_mirror::MachineMirrors::install(
                    cx,
                    tty7_core::host::HostId::LOCAL,
                    Machine {
                        workspaces: vec![Workspace {
                            id: ws,
                            agent_sessions: vec![session],
                            ..Workspace::default()
                        }],
                        panes: Vec::new(),
                    },
                );
            });
        }

        /// The agent asks for permission, and the daemon says for what.
        fn ask(&mut self, revision: u64, text: &str, complete: bool, task: Option<&str>) {
            let request_id = format!("ask-{revision}");
            self.show(|session| {
                session.revision = revision;
                session.status = AgentStatus::Waiting;
                session.capabilities.decision_via_hook = true;
                session.waiting = Some(WaitingSummary {
                    kind: WaitingKind::Permission,
                    summary: Some("what it is, in a line ".repeat(20)),
                    request_id: Some(request_id.clone()),
                    since_ms: 1000,
                });
            });
            let operation = RequestedOperation {
                request_id,
                operation: ToolOperation {
                    tool: "Bash".into(),
                    text: text.into(),
                    complete,
                },
            };
            self.load_reply(revision, Vec::new(), task, Some(operation));
        }

        /// Put a log on the page as a fetch would.
        fn load(&mut self, revision: u64, entries: Vec<AgentSessionLogEntry>) {
            self.load_with_task(revision, entries, None);
        }

        fn load_with_task(
            &mut self,
            revision: u64,
            entries: Vec<AgentSessionLogEntry>,
            task: Option<&str>,
        ) {
            self.load_reply(revision, entries, task, None);
        }

        fn load_reply(
            &mut self,
            revision: u64,
            entries: Vec<AgentSessionLogEntry>,
            task: Option<&str>,
            operation: Option<RequestedOperation>,
        ) {
            use crate::ui::agent_session_data::{
                AGENT_SESSION_LOG_DEBOUNCE, AgentSessionLogAvailability,
            };
            let id = self.id;
            self.app.update_in(&mut self.vcx, |app, _, cx| {
                let now = std::time::Instant::now();
                app.agent_session_logs.summary_changed(
                    id,
                    revision,
                    now,
                    AgentSessionLogAvailability::Supported,
                );
                let request = app
                    .agent_session_logs
                    .poll_due(now + AGENT_SESSION_LOG_DEBOUNCE)
                    .expect("a fetch is due");
                assert!(app.agent_session_logs.complete(
                    request.token,
                    Ok(tty7_core::daemon::control::AgentSessionLogReply {
                        task: task.map(str::to_string),
                        operation,
                        id,
                        revision,
                        entries,
                        truncated: false,
                    }),
                    now + AGENT_SESSION_LOG_DEBOUNCE,
                ));
                cx.notify();
            });
            self.draw();
        }

        /// Twice: the first drawing measures what the second scrolls to.
        fn draw(&mut self) {
            for _ in 0..2 {
                self.vcx.update(|window, cx| {
                    window.refresh();
                    let _ = window.draw(cx);
                });
            }
        }

        fn bounds(&mut self, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
            self.vcx
                .debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
        }

        fn drawn(&mut self, selector: &str) -> gpui::Bounds<gpui::Pixels> {
            self.bounds(selector)
                .unwrap_or_else(|| panic!("{selector} is drawn"))
        }

        fn click(&mut self, selector: &str) {
            let at = self.drawn(selector).center();
            self.vcx.simulate_click(at, gpui::Modifiers::default());
            self.draw();
        }
    }

    #[cfg(unix)]
    fn summary(workspace: WorkspaceId, id: AgentSessionId) -> AgentSessionSummary {
        AgentSessionSummary {
            id,
            workspace,
            parent: None,
            agent: "claude".into(),
            title: "a title that says what it is for ".repeat(20),
            cwd: Some("/repo".into()),
            project_root: Some("/repo".into()),
            group: None,
            phase: SessionPhase::Running,
            status: AgentStatus::Working,
            outcome: None,
            current: None,
            waiting: None,
            created_at: 1000,
            started_at: Some(1000),
            last_activity_at: 1000,
            ended_at: None,
            lost_at: None,
            external_id: Some("ext".into()),
            external_sub_id: Some("sub".into()),
            instance: None,
            resumable: false,
            capabilities: SessionCapabilities::default(),
            reported_by: ReportedBy::Explicit,
            revision: 1,
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    fn long_text_stays_inside_the_page(cx: &mut gpui::TestAppContext) {
        let long = "run --with a very long list of arguments ".repeat(12);
        let mut page = Page::open(
            cx,
            vec![
                start(1, "Bash", &long),
                end(2, "Bash", &long),
                start(3, "Bash", &long),
            ],
        );
        let timeline = page.drawn("agent-session-timeline");
        assert!(timeline.size.width > px(0.));
        let current = page.drawn("agent-session-current");
        let title = page.drawn("agent-session-title");
        for (name, bounds) in [("current", current), ("title", title)] {
            assert!(
                bounds.right() <= timeline.right() + px(1.),
                "{name}: {bounds:?} in {timeline:?}"
            );
            assert!(
                bounds.size.height < px(32.),
                "{name} is one line: {bounds:?}"
            );
        }
        let row = page.drawn("agent-session-timeline-row-1");
        let command = page.drawn("agent-session-timeline-command-1");
        assert!(row.size.height < px(32.), "one line: {row:?}");
        assert!(command.right() <= row.right(), "{command:?} in {row:?}");
        assert!(page.bounds("agent-session-timeline-row-2").is_none());

        page.click("agent-session-timeline-row-1");
        let open = page.drawn("agent-session-timeline-open-1");
        assert!(open.size.height > px(32.), "wrapped, whole: {open:?}");
        assert!(open.right() <= timeline.right() + px(1.));
        page.click("agent-session-timeline-command-1");
        assert!(page.bounds("agent-session-timeline-open-1").is_none());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn the_task_opens_in_a_box_that_leaves_room_for_the_timeline(cx: &mut gpui::TestAppContext) {
        let log = || vec![start(1, "Bash", "make")];
        let mut page = Page::open(cx, log());
        assert!(page.bounds("agent-session-task").is_none(), "none is known");

        let task = "a line of the task that goes on for a while\n".repeat(150);
        page.load_with_task(2, log(), Some(&task));
        let line = page.drawn("agent-session-task");
        assert!(line.size.height < px(32.), "one line: {line:?}");
        assert!(page.bounds("agent-session-task-text").is_none());

        page.click("agent-session-task");
        let text = page.drawn("agent-session-task-text");
        assert!(text.size.height > px(100.), "{text:?}");
        let timeline = page.drawn("agent-session-timeline");
        let row = page.drawn("agent-session-timeline-row-1");
        assert!(
            text.bottom() <= timeline.top(),
            "{text:?} over {timeline:?}"
        );
        assert!(row.bottom() <= timeline.bottom() && timeline.size.height > px(32.));
        page.click("agent-session-task");
        assert!(page.bounds("agent-session-task-text").is_none());
    }

    /// Whoever clicks Allow has the whole of it in front of them, or a bar that
    /// says there is more, and the buttons, however little room there is.
    #[cfg(unix)]
    #[gpui::test]
    fn a_long_operation_scrolls_and_leaves_the_buttons_on_the_page(cx: &mut gpui::TestAppContext) {
        let mut page = Page::open(cx, Vec::new());
        page.vcx.simulate_resize(gpui::size(px(720.), px(520.)));
        page.ask(2, "ls", true, None);
        let short = page.drawn("agent-session-operation-text");

        let lines = "a line of the command that goes on for a while\n".repeat(150);
        let task = "a line of the task that goes on for a while\n".repeat(150);
        page.ask(3, &lines, true, Some(&task));
        page.click("agent-session-task");
        page.click("agent-session-details-toggle");
        let text = page.drawn("agent-session-operation-text");
        let frame = page.drawn("agent-session-operation");
        assert!(text.size.height > short.size.height + px(60.), "{text:?}");
        assert!(text.bottom() <= frame.bottom(), "{text:?} in {frame:?}");
        for button in [
            "agent-session-decision-allow",
            "agent-session-decision-deny",
        ] {
            let bounds = page.drawn(button);
            assert!(bounds.top() >= frame.bottom(), "{bounds:?} on {frame:?}");
            assert!(bounds.bottom() < px(520.), "{button} is out: {bounds:?}");
        }
        assert!(page.drawn("agent-session-decision").top() >= px(0.));

        // Read to its end, and the next request opens at its start.
        let hidden = |page: &mut Page| {
            page.drawn("agent-session-operation-text").top()
                - page.drawn("agent-session-operation-lines").top()
        };
        assert!(hidden(&mut page) <= px(0.));
        page.vcx.simulate_event(gpui::ScrollWheelEvent {
            position: text.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-500.))),
            ..Default::default()
        });
        page.draw();
        assert!(hidden(&mut page) > px(400.));
        page.ask(4, &lines, true, Some(&task));
        assert!(hidden(&mut page) <= px(0.), "opened past its start");
    }

    #[cfg(unix)]
    #[gpui::test]
    fn allow_keeps_its_place_and_does_nothing_without_the_whole_operation(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut page = Page::open(cx, Vec::new());
        let (allow, deny) = (
            "agent-session-decision-allow",
            "agent-session-decision-deny",
        );
        page.ask(2, "make\nmake install", true, None);
        let places = (page.drawn(allow).left(), page.drawn(deny).left());
        let refused = |page: &mut Page, request: &str| {
            page.draw();
            assert_eq!(
                (page.drawn(allow).left(), page.drawn(deny).left()),
                places,
                "a button moved to where the other one is next"
            );
            let sent = page.app.update_in(&mut page.vcx, |app, _, cx| {
                let allow = AgentSessionDecision::Allow;
                app.decide_agent_session(session_id(1), request.into(), allow, cx)
            });
            assert!(!sent, "allowed without the whole of it");
        };

        page.ask(3, "make\n…", false, None);
        assert!(page.bounds("agent-session-operation").is_some());
        refused(&mut page, "ask-3");

        // The next request is there before what it asks for.
        page.show(|session| {
            session.revision = 4;
            session.status = AgentStatus::Waiting;
            session.capabilities.decision_via_hook = true;
            session.waiting = Some(WaitingSummary {
                kind: WaitingKind::Permission,
                summary: None,
                request_id: Some("ask-4".into()),
                since_ms: 1000,
            });
        });
        page.draw();
        assert!(page.bounds("agent-session-operation").is_none());
        refused(&mut page, "ask-4");

        // A daemon that has nothing to say of it.
        page.load(4, Vec::new());
        refused(&mut page, "ask-4");
    }

    #[cfg(unix)]
    #[gpui::test]
    fn what_a_call_is_for_leaves_room_for_its_command(cx: &mut gpui::TestAppContext) {
        let call = ActivityCall {
            description: Some("Say at length what this is for ".repeat(8)),
            ..call_id("a")
        };
        let command = "run --with a long list of arguments ".repeat(8);
        let mut page = Page::open(cx, vec![told(1, ActivityPhase::Start, &command, call)]);
        let row = page.drawn("agent-session-timeline-row-1");
        let purpose = page.drawn("agent-session-timeline-purpose-1");
        let command = page.drawn("agent-session-timeline-command-1");
        assert!(row.size.height < px(32.), "one line: {row:?}");
        assert!(purpose.right() <= command.left(), "{purpose:?} {command:?}");
        assert!(command.size.width > px(60.), "{command:?} in {row:?}");
        assert!(command.right() <= row.right());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn ids_and_paths_are_behind_details(cx: &mut gpui::TestAppContext) {
        let mut page = Page::open(cx, vec![start(1, "Bash", "make")]);
        assert!(page.bounds("agent-session-facts").is_none());
        page.click("agent-session-details-toggle");
        assert!(page.bounds("agent-session-facts").is_some());
        page.click("agent-session-details-toggle");
        assert!(page.bounds("agent-session-facts").is_none());
    }

    #[cfg(unix)]
    #[gpui::test]
    fn the_page_opens_at_the_newest_row_and_follows_it(cx: &mut gpui::TestAppContext) {
        let log = |upto: u64| -> Vec<_> {
            (1..=upto)
                .map(|n| start(n, "Read", &format!("file-{n}.rs")))
                .collect()
        };
        let mut page = Page::open(cx, log(120));
        let shown = |page: &mut Page, seq: u64| {
            let timeline = page.drawn("agent-session-timeline");
            page.bounds(&format!("agent-session-timeline-row-{seq}"))
                .is_some_and(|row| {
                    row.top() >= timeline.top() - px(1.)
                        && row.bottom() <= timeline.bottom() + px(1.)
                })
        };
        assert!(shown(&mut page, 120), "opens at the newest");
        assert!(!shown(&mut page, 1));
        page.load(2, log(130));
        assert!(shown(&mut page, 130), "and follows it");

        // Scrolled up to read, the page stays where it was put.
        let at = page.drawn("agent-session-timeline").center();
        page.vcx.simulate_event(gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(400.))),
            ..Default::default()
        });
        page.draw();
        assert!(!shown(&mut page, 130));
        let before = page.drawn("agent-session-timeline-row-100");
        page.load(3, log(140));
        assert_eq!(page.drawn("agent-session-timeline-row-100"), before);

        // Nearly back is not back: what is still below is what they skipped.
        let to_end = page.app.read_with(&page.vcx, |app, _| {
            let handle = &app.agent_session_scroll;
            handle.max_offset().y + handle.offset().y
        });
        page.vcx.simulate_event(gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(60.) - to_end)),
            ..Default::default()
        });
        page.draw();
        let before = page.drawn("agent-session-timeline-row-120");
        page.load(4, log(145));
        assert_eq!(page.drawn("agent-session-timeline-row-120"), before);

        // Back at the end, it follows again.
        page.vcx.simulate_event(gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-9000.))),
            ..Default::default()
        });
        page.draw();
        page.load(5, log(150));
        assert!(shown(&mut page, 150));
    }
}
