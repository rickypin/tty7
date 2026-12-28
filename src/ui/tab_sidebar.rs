use gpui::{
    Animation, AnimationExt as _, AnyElement, Axis, Bounds, Context, Div, ExternalPaths,
    FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, SharedString,
    Stateful, Window, canvas, deferred, div, ease_out_quint, linear_color_stop, linear_gradient,
    prelude::*, px, rems,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent};
use gpui_component::menu::{ContextMenu, ContextMenuExt as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use std::path::{Path, PathBuf};

use tty7_core::core::agent_session::{
    AgentSessionId, AgentSessionSummary, ParentRef, SessionGroup, SessionOutcome, SessionPhase,
    normalize_agent_key, sanitize_single_line,
};

use crate::core::config::Config;
use crate::core::group_key::{
    AutoKey, GroupId, GroupKey, PinnedGroup, WorkspaceGroups, auto_key, auto_names, pinned_names,
    place,
};
use crate::core::session::WorkspaceStore;
use crate::terminal::git_status::GitStatusCache;
use crate::ui::agent_session_data::AgentSessionLogAvailability;
use crate::ui::app::{MainSelection, TITLE_BAR_BORDER, Tab, TitleStripRow as _, Tty7App};
use crate::ui::bots::{BotLine, ShownBot};
use crate::ui::hints::tab_badge_label;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;
use crate::ui::reorder::{self, Reorder, Surface};
use crate::ui::right_panel::RESIZE_HANDLE_WIDTH;
use crate::ui::tab_strip::{
    DragTab, REORDER_SLIDE_MS, ROW_STATUS_DOT, UNKNOWN_DOT, abbreviate_home, elide_end_clusters,
    elide_label, elide_path_keep_tail, measure_text,
};

pub(crate) const MIN_SIDEBAR_WIDTH: f32 = 180.;

const GRAB_HANDLE_W: f32 = 48.;

const ROW_GAP: f32 = 1.;

/// What marks a kept group, and what the header button that keeps one reads.
///
/// A pin, drawn: it names what was done to the group, where the `◆` it
/// replaced only said "different". With no line between kept and derived
/// groups it is also the only thing that tells the two apart, so every kept
/// group carries it.
const PIN_MARK: &str = "icons/pin.svg";

/// The mark's size: the header's 11px text, like a row's branch icon.
const PIN_MARK_SIZE: f32 = 11.;

/// A single-line tab row: one line of `text_sm` and a little air.
const ROW_HEIGHT: f32 = 30.;

/// A row with a branch line under its title.
const ROW_HEIGHT_TWO_LINE: f32 = 42.;

/// The air between two groups — what makes a group a group without a box.
const GROUP_GAP: f32 = 16.;

/// A group heading's line.
const HEADER_HEIGHT: f32 = 22.;

/// The group heading and the row's branch line: 11.5px at the default size.
const META_REM: f32 = 11.5 / 16.;

/// The rail's side inset, for its header tiles, controls and rows alike.
const RAIL_INSET: f32 = 12.;

/// The workspace chip and the search field under the rail's header.
const HEAD_CONTROL_HEIGHT: f32 = 28.;
const HEAD_CONTROL_RADIUS: f32 = 7.;

/// What sits between a group's branch and its diff counts.
const META_SEP_TRIMMED: &str = "·";

/// Tabular numerals, so a column of diff counts lines up digit for digit.
fn tabular() -> gpui::FontFeatures {
    gpui::FontFeatures(std::sync::Arc::new(vec![("tnum".to_string(), 1)]))
}

/// The row chrome the text budget has to be measured around. These are the
/// numbers the layout below is built from, not a second guess at it — a row
/// that elides against a budget wider than it really has falls back to CSS
/// truncation, which drops the tail this whole module exists to keep.
mod row_metrics {
    /// `border_r_1` on the sidebar itself.
    pub(super) const BORDER: f32 = 1.;
    /// `px_3` on the scrolling list that holds the rows.
    pub(super) const LIST_PAD: f32 = 12.;
    /// `pl_2` + `pr_2` on the row.
    pub(super) const ROW_PAD: f32 = 8.;
    /// The avatar handed to `tab_avatar_plain`.
    pub(super) const AVATAR: f32 = 16.;
    /// `gap_2p5` between the row's children.
    pub(super) const GAP: f32 = 10.;
    /// The trailing status mark, when the row has one.
    pub(super) const STATUS: f32 = crate::ui::tab_strip::ROW_STATUS_SLOT;
    /// The ⌘N badge, when one is shown.
    pub(super) const BADGE: f32 = 20.;
    /// The zoom mark, when the tab has a pane zoomed over the others.
    pub(super) const ZOOM: f32 = 16.;
    /// `gap_1p5`, between a branch and the counts after it.
    pub(super) const META_GAP: f32 = 6.;
    /// `px_2` on a group header.
    pub(super) const HEADER_PAD: f32 = 8. + 8.;
    /// The chevron a header opens with, and the pin that marks a folder
    /// group: both `xsmall` icons, which resolve to 12px.
    pub(super) const HEADER_ICON: f32 = 12.;

    /// What a row can spend on text, before the badge is taken out.
    pub(super) const fn text_budget(width: f32) -> f32 {
        width - BORDER - 2. * LIST_PAD - 2. * ROW_PAD - AVATAR - GAP
    }

    /// What a group header can spend on its name and the branch beside it.
    /// The chevron, the pin and the folded row count come off at the call
    /// site, which knows whether they are drawn — an open group draws no
    /// chevron, and reserving one anyway elided its branch with 18px to spare.
    pub(super) const fn header_budget(width: f32) -> f32 {
        width - BORDER - 2. * LIST_PAD - HEADER_PAD
    }
}

/// The narrowest a group's heading is allowed to get: three or four capitals
/// and an ellipsis, which is still a name and not a stub.
const HEADER_NAME_FLOOR: f32 = 40.;

/// The narrowest a row's title is allowed to get before the working directory
/// beside it stops taking room, and the narrowest that path may be drawn at:
/// below this it is an ellipsis and a slash, which names no directory.
const ROW_TITLE_FLOOR: f32 = 48.;
const ROW_CWD_FLOOR: f32 = 24.;

/// How a group header divides its line between the heading and the branch its
/// rows share. The branch takes what it wants up to half the line, and the
/// heading keeps the rest — so a long branch can no longer crush the name
/// (flex used to hand the overflow to them in proportion to what each asked
/// for, which gave the longer string the smaller cut), and a long group name
/// cannot crush the branch in return. `git_want` is `None` for a header with
/// no shared branch on it, which then owns the whole line.
fn header_name_avail(avail: f32, git_want: Option<f32>) -> f32 {
    match git_want {
        Some(want) => (avail - want.min(avail * 0.5)).max(HEADER_NAME_FLOOR),
        None => avail,
    }
}

/// What a diff's counts occupy on a line, measured against real glyphs: the
/// two numbers, the gap between them when both are drawn, and the gap that
/// separates them from the branch. They never wrap and never shrink, so this
/// is the width a branch has to be elided around — on a row and on the group
/// header that lifts the branch off its rows alike.
fn counts_width(
    ts: &gpui::WindowTextSystem,
    font: &gpui::Font,
    size: f32,
    status: &crate::terminal::git_status::GitStatus,
) -> f32 {
    let mut w = 0.;
    if status.added > 0 {
        w += measure_text(ts, font, size, &format!("+{}", status.added));
    }
    if status.removed > 0 {
        w += measure_text(ts, font, size, &format!("−{}", status.removed));
    }
    if status.added > 0 && status.removed > 0 {
        w += row_metrics::META_GAP;
    }
    if w > 0. {
        w += row_metrics::META_GAP;
    }
    w
}

/// The branch a whole group shares, lifted off its rows and onto its header.
struct SharedGit {
    status: crate::terminal::git_status::GitStatus,
    /// Where a click on the counts opens the diff overlay, if the setting
    /// allows one.
    click: Option<(crate::ui::host_ops::HostId, PathBuf)>,
    /// Every row the group counts, drawn or folded away.
    rows: Vec<usize>,
}

/// What a sidebar row rendered, next to what it had to leave out, so the
/// hover card can be built by comparison instead of deriving the same strings
/// a second time — the two derivations have to agree, and the shortest way to
/// guarantee that is to only ever have one.
struct SidebarRowShown {
    /// The elided title, and the full string it came from. `None` when the
    /// row is showing a placeholder (`Shell 3`) rather than a real title,
    /// which nothing can expand.
    title: Option<(SharedString, SharedString)>,
    branch: Option<(SharedString, SharedString, u32, u32)>,
    cwd: Option<(SharedString, SharedString)>,
}

#[derive(Clone)]
pub(crate) struct DragGroup;

impl Render for DragGroup {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Every detail a sidebar row could not fit, collected so the hover card can
/// be rendered from cloneable data (an `AnyElement` cannot be cloned, but the
/// tooltip closure has to rebuild its content on every hover).
#[derive(Clone)]
struct SidebarInfo {
    /// Full path, when the row's title was elided.
    title: Option<SharedString>,
    /// Full branch plus diff counts, when the row's branch was elided.
    branch: Option<(SharedString, u32, u32)>,
    /// Full working directory, when the row's second line was elided.
    cwd: Option<SharedString>,
    /// Remote host, when the avatar only shows a dot for it.
    host: Option<SharedString>,
}

/// Which parent's virtual-session subtree is folded shut. Kept in window
/// memory only; tab and session ids survive reordering and refreshes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum VirtualCollapseKey {
    Tab(tty7_core::core::machine::TabId),
    Session(AgentSessionId),
}

/// The visible state of a virtual-session row, derived from its phase,
/// status, waiting summary, and outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualSessionStatus {
    Starting,
    Running,
    Waiting,
    Done,
    Error,
    Ended,
    Lost,
}

impl VirtualSessionStatus {
    pub(crate) fn label_key(self) -> L10nKey {
        match self {
            Self::Starting => L10nKey::AgentSessionPhaseStarting,
            Self::Running => L10nKey::AgentSessionPhaseRunning,
            Self::Waiting => L10nKey::AgentSessionWaiting,
            Self::Done => L10nKey::AgentStatusDone,
            Self::Error => L10nKey::AgentSessionEventError,
            Self::Ended => L10nKey::AgentSessionPhaseEnded,
            Self::Lost => L10nKey::AgentSessionPhaseLost,
        }
    }

    pub(crate) fn dot_rgb(self) -> u32 {
        match self {
            Self::Running => crate::core::cli_agent::AgentStatus::Working
                .dot_rgb()
                .unwrap_or(UNKNOWN_DOT),
            Self::Waiting => crate::core::cli_agent::AgentStatus::Waiting
                .dot_rgb()
                .unwrap_or(0xF59E0B),
            Self::Done => crate::core::cli_agent::AgentStatus::Done
                .dot_rgb()
                .unwrap_or(0x22C55E),
            Self::Error => 0xEF4444,
            Self::Starting | Self::Ended | Self::Lost => UNKNOWN_DOT,
        }
    }

    pub(crate) fn hollow(self) -> bool {
        matches!(self, Self::Waiting)
    }
}

/// What a virtual-session row paints as its status dot and reads aloud.
pub(crate) fn virtual_session_status(summary: &AgentSessionSummary) -> VirtualSessionStatus {
    use crate::core::cli_agent::AgentStatus;
    match summary.phase {
        SessionPhase::Starting => VirtualSessionStatus::Starting,
        SessionPhase::Running => {
            if summary.waiting.is_some() || summary.status == AgentStatus::Waiting {
                VirtualSessionStatus::Waiting
            } else {
                match summary.status {
                    AgentStatus::Working | AgentStatus::Idle => VirtualSessionStatus::Running,
                    AgentStatus::Done => VirtualSessionStatus::Done,
                    AgentStatus::Waiting => VirtualSessionStatus::Waiting,
                }
            }
        }
        SessionPhase::Ended => match summary.outcome {
            Some(SessionOutcome::Succeeded) => VirtualSessionStatus::Done,
            Some(SessionOutcome::Failed) => VirtualSessionStatus::Error,
            Some(SessionOutcome::Cancelled | SessionOutcome::Unknown) | None => {
                VirtualSessionStatus::Ended
            }
        },
        SessionPhase::Lost => VirtualSessionStatus::Lost,
    }
}

pub(crate) fn virtual_session_status_label(status: VirtualSessionStatus) -> &'static str {
    t(status.label_key())
}

/// Ended and lost rows stay on screen but recede until TTL or dismissal.
pub(crate) fn virtual_session_dimmed(summary: &AgentSessionSummary) -> bool {
    matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost)
}

pub(crate) fn virtual_session_is_waiting(summary: &AgentSessionSummary) -> bool {
    matches!(summary.phase, SessionPhase::Running)
        && (summary.waiting.is_some()
            || summary.status == crate::core::cli_agent::AgentStatus::Waiting)
}

/// Truncate a single-line UI string by scalar values, never splitting UTF-8.
pub(crate) fn clip_single_line(input: &str, max_chars: usize) -> String {
    let cleaned = sanitize_single_line(input, 512);
    let mut out = String::new();
    let mut chars = cleaned.chars();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Elapsed time from `started_at`/`created_at` to `ended_at`/`lost_at` for a
/// finished session, or to the supplied wall-clock milliseconds while active.
pub(crate) fn virtual_session_elapsed_ms(summary: &AgentSessionSummary, now_ms: u64) -> u64 {
    let start = summary.started_at.unwrap_or(summary.created_at);
    let end = match summary.phase {
        SessionPhase::Ended => summary.ended_at.unwrap_or(summary.last_activity_at),
        SessionPhase::Lost => summary.lost_at.unwrap_or(summary.last_activity_at),
        SessionPhase::Starting | SessionPhase::Running => now_ms,
    };
    end.max(start).saturating_sub(start)
}

pub(crate) fn virtual_session_elapsed_text(summary: &AgentSessionSummary, now_ms: u64) -> String {
    let secs = (virtual_session_elapsed_ms(summary, now_ms) / 1000) as i64;
    crate::ui::github::detail::short_duration(secs)
}

pub(crate) fn virtual_session_agent(
    summary: &AgentSessionSummary,
) -> Option<crate::core::cli_agent::CLIAgent> {
    crate::core::cli_agent::CLIAgent::from_slug(&normalize_agent_key(&summary.agent))
}

/// Whether the dismiss item can run, or why it is disabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualDismissState {
    Enabled,
    Active,
    Offline,
    Unsupported,
}

pub(crate) fn virtual_dismiss_state(
    summary: &AgentSessionSummary,
    availability: AgentSessionLogAvailability,
) -> VirtualDismissState {
    if !matches!(summary.phase, SessionPhase::Ended | SessionPhase::Lost) {
        return VirtualDismissState::Active;
    }
    match availability {
        AgentSessionLogAvailability::Supported => VirtualDismissState::Enabled,
        AgentSessionLogAvailability::Offline => VirtualDismissState::Offline,
        AgentSessionLogAvailability::Unsupported => VirtualDismissState::Unsupported,
    }
}

/// Where a virtual-session row is drawn inside its sidebar group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualRowParent {
    Root,
    Tab(usize),
    Session(AgentSessionId),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacedVirtualSession {
    pub id: AgentSessionId,
    pub group: Option<GroupKey>,
    pub parent: VirtualRowParent,
}

/// The sidebar group a summary names without inheriting from a parent tab,
/// using the shared `group_key` placement rules. `None` means the summary had
/// no explicit project or group attribution, so the caller may inherit its
/// parent tab's group.
pub(crate) fn virtual_group_attribution(
    summary: &AgentSessionSummary,
    groups: &WorkspaceGroups,
    auto_grouping: bool,
) -> Option<Option<GroupKey>> {
    if let Some(group) = &summary.group {
        let project_auto = || {
            summary
                .project_root
                .as_deref()
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(|root| AutoKey::Repo(PathBuf::from(root)))
        };
        let (stated, auto) = match group {
            SessionGroup::Pinned { id } => (Some(*id), project_auto()),
            SessionGroup::Repo { root } if !root.trim().is_empty() => {
                (None, Some(AutoKey::Repo(PathBuf::from(root))))
            }
            SessionGroup::SshHost { host } if !host.trim().is_empty() => {
                (None, Some(AutoKey::SshHost(host.clone())))
            }
            SessionGroup::Repo { .. } | SessionGroup::SshHost { .. } => (None, project_auto()),
        };
        return Some(place(stated, groups, auto_grouping, auto));
    }
    if let Some(root) = summary
        .project_root
        .as_deref()
        .filter(|root| !root.is_empty())
    {
        let root_path = Path::new(root);
        let cwd = summary
            .cwd
            .as_deref()
            .filter(|c| !c.is_empty())
            .map(Path::new);
        let pinned = groups.folder_for(cwd, Some(root_path));
        let auto = Some(AutoKey::Repo(root_path.to_path_buf()));
        return Some(place(pinned, groups, auto_grouping, auto));
    }
    None
}

/// Flattened group key for a standalone summary. Kept as the compatibility
/// helper for the detail-view grouping test; sidebar placement uses
/// [`virtual_group_attribution`] so it can distinguish "inherit parent" from
/// "explicitly ungrouped".
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn virtual_session_group_key(
    summary: &AgentSessionSummary,
    groups: &WorkspaceGroups,
    auto_grouping: bool,
) -> Option<GroupKey> {
    virtual_group_attribution(summary, groups, auto_grouping).flatten()
}

fn resolve_virtual_group(
    id: AgentSessionId,
    by_id: &HashMap<AgentSessionId, &AgentSessionSummary>,
    tab_keys: &[Option<GroupKey>],
    pane_tab: &HashMap<u64, usize>,
    groups: &WorkspaceGroups,
    auto_grouping: bool,
    memo: &mut HashMap<AgentSessionId, Option<GroupKey>>,
    visiting: &mut HashSet<AgentSessionId>,
) -> Option<GroupKey> {
    if let Some(group) = memo.get(&id) {
        return group.clone();
    }
    if !visiting.insert(id) {
        return None;
    }
    let resolved = match by_id.get(&id).copied() {
        Some(summary) => match virtual_group_attribution(summary, groups, auto_grouping) {
            Some(group) => group,
            None => match &summary.parent {
                Some(ParentRef::Pane { pane }) => pane_tab
                    .get(pane)
                    .and_then(|&tab| tab_keys.get(tab))
                    .cloned()
                    .flatten(),
                Some(ParentRef::Session { id: parent }) if *parent != id => resolve_virtual_group(
                    *parent,
                    by_id,
                    tab_keys,
                    pane_tab,
                    groups,
                    auto_grouping,
                    memo,
                    visiting,
                ),
                _ => None,
            },
        },
        None => None,
    };
    visiting.remove(&id);
    memo.insert(id, resolved.clone());
    resolved
}

fn session_parent_cycle(
    start: AgentSessionId,
    by_id: &HashMap<AgentSessionId, &AgentSessionSummary>,
) -> bool {
    let mut seen = HashSet::new();
    let mut current = Some(start);
    while let Some(id) = current {
        if !seen.insert(id) {
            return true;
        }
        current = match by_id.get(&id).and_then(|summary| summary.parent.as_ref()) {
            Some(ParentRef::Session { id }) => Some(*id),
            _ => None,
        };
    }
    false
}

/// Place every summary in a sidebar group and decide whether it nests under
/// its parent tab/session or stands as a root row in its resolved group.
pub(crate) fn place_virtual_sessions(
    summaries: &[AgentSessionSummary],
    tab_keys: &[Option<GroupKey>],
    pane_tab: &HashMap<u64, usize>,
    groups: &WorkspaceGroups,
    auto_grouping: bool,
) -> Vec<PlacedVirtualSession> {
    let by_id: HashMap<AgentSessionId, &AgentSessionSummary> = summaries
        .iter()
        .map(|summary| (summary.id, summary))
        .collect();
    let mut memo = HashMap::new();
    let mut groups_by_id = HashMap::new();
    for summary in summaries {
        let group = resolve_virtual_group(
            summary.id,
            &by_id,
            tab_keys,
            pane_tab,
            groups,
            auto_grouping,
            &mut memo,
            &mut HashSet::new(),
        );
        groups_by_id.insert(summary.id, group);
    }
    summaries
        .iter()
        .map(|summary| {
            let group = groups_by_id.get(&summary.id).cloned().flatten();
            let parent = match &summary.parent {
                Some(ParentRef::Pane { pane }) => match pane_tab.get(pane) {
                    Some(&tab)
                        if tab_keys.get(tab).and_then(|key| key.as_ref()) == group.as_ref() =>
                    {
                        VirtualRowParent::Tab(tab)
                    }
                    _ => VirtualRowParent::Root,
                },
                Some(ParentRef::Session { id: parent })
                    if *parent != summary.id
                        && by_id.contains_key(parent)
                        && groups_by_id.get(parent).and_then(|g| g.as_ref()) == group.as_ref()
                        && !session_parent_cycle(summary.id, &by_id) =>
                {
                    VirtualRowParent::Session(*parent)
                }
                _ => VirtualRowParent::Root,
            };
            PlacedVirtualSession {
                id: summary.id,
                group,
                parent,
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TabVirtualBadge {
    pub count: usize,
    pub waiting: bool,
}

fn root_tab_for_virtual_session(
    id: AgentSessionId,
    by_id: &HashMap<AgentSessionId, &AgentSessionSummary>,
    pane_tab: &HashMap<u64, usize>,
    visiting: &mut HashSet<AgentSessionId>,
) -> Option<usize> {
    if !visiting.insert(id) {
        return None;
    }
    let result = match by_id.get(&id).and_then(|summary| summary.parent.as_ref()) {
        Some(ParentRef::Pane { pane }) => pane_tab.get(pane).copied(),
        Some(ParentRef::Session { id: parent }) => {
            root_tab_for_virtual_session(*parent, by_id, pane_tab, visiting)
        }
        None => None,
    };
    visiting.remove(&id);
    result
}

/// Child count and waiting state each parent tab row badges, including
/// virtual descendants nested under another virtual session.
pub(crate) fn tab_virtual_badges(
    summaries: &[AgentSessionSummary],
    pane_tab: &HashMap<u64, usize>,
) -> HashMap<usize, TabVirtualBadge> {
    let by_id: HashMap<AgentSessionId, &AgentSessionSummary> = summaries
        .iter()
        .map(|summary| (summary.id, summary))
        .collect();
    let mut badges: HashMap<usize, TabVirtualBadge> = HashMap::new();
    for summary in summaries {
        let Some(tab) =
            root_tab_for_virtual_session(summary.id, &by_id, pane_tab, &mut HashSet::new())
        else {
            continue;
        };
        let badge = badges.entry(tab).or_default();
        badge.count += 1;
        badge.waiting |= virtual_session_is_waiting(summary);
    }
    badges
}

/// The virtual descendant whose detail view a parent tab's waiting badge
/// opens: the waiting descendant (including nested ones) under that tab that
/// has waited longest, with creation order and id breaking ties.
pub(crate) fn tab_waiting_target(
    summaries: &[AgentSessionSummary],
    pane_tab: &HashMap<u64, usize>,
    tab: usize,
) -> Option<AgentSessionId> {
    let by_id: HashMap<AgentSessionId, &AgentSessionSummary> = summaries
        .iter()
        .map(|summary| (summary.id, summary))
        .collect();
    summaries
        .iter()
        .filter(|summary| virtual_session_is_waiting(summary))
        .filter(|summary| {
            root_tab_for_virtual_session(summary.id, &by_id, pane_tab, &mut HashSet::new())
                == Some(tab)
        })
        .min_by_key(|summary| {
            (
                summary
                    .waiting
                    .as_ref()
                    .map(|waiting| waiting.since_ms)
                    .unwrap_or(u64::MAX),
                summary.created_at,
                summary.id,
            )
        })
        .map(|summary| summary.id)
}

/// Waiting badge click targets for every parent tab that has a waiting
/// descendant.
pub(crate) fn tab_virtual_waiting_targets(
    summaries: &[AgentSessionSummary],
    pane_tab: &HashMap<u64, usize>,
) -> HashMap<usize, AgentSessionId> {
    let tabs: HashSet<usize> = pane_tab.values().copied().collect();
    tabs.into_iter()
        .filter_map(|tab| tab_waiting_target(summaries, pane_tab, tab).map(|id| (tab, id)))
        .collect()
}

fn walk_virtual_rows<F>(
    id: AgentSessionId,
    depth: usize,
    children: &HashMap<AgentSessionId, Vec<AgentSessionId>>,
    collapsed: &HashSet<VirtualCollapseKey>,
    include: &F,
    out: &mut Vec<(AgentSessionId, usize)>,
) where
    F: Fn(AgentSessionId) -> bool,
{
    if !include(id) {
        return;
    }
    out.push((id, depth));
    if collapsed.contains(&VirtualCollapseKey::Session(id)) {
        return;
    }
    if let Some(kids) = children.get(&id) {
        for &kid in kids {
            walk_virtual_rows(kid, depth + 1, children, collapsed, include, out);
        }
    }
}

fn flatten_virtual_rows<F>(
    roots: &[AgentSessionId],
    start_depth: usize,
    children: &HashMap<AgentSessionId, Vec<AgentSessionId>>,
    collapsed: &HashSet<VirtualCollapseKey>,
    include: &F,
) -> Vec<(AgentSessionId, usize)>
where
    F: Fn(AgentSessionId) -> bool,
{
    let mut out = Vec::new();
    for &root in roots {
        walk_virtual_rows(root, start_depth, children, collapsed, include, &mut out);
    }
    out
}

fn collect_session_pane_ids(pane: &crate::core::session::SessionPane, out: &mut Vec<u64>) {
    match pane {
        crate::core::session::SessionPane::Leaf {
            pane_id: Some(id), ..
        } => out.push(*id),
        crate::core::session::SessionPane::Leaf { .. } => {}
        crate::core::session::SessionPane::Split { a, b, .. } => {
            collect_session_pane_ids(a, out);
            collect_session_pane_ids(b, out);
        }
    }
}

pub(crate) fn tab_pane_ids(tab: &Tab, cx: &gpui::App) -> Vec<u64> {
    let mut ids = Vec::new();
    for leaf in tab.pane.leaves() {
        match leaf {
            crate::ui::pane::PaneSlot::Ready(view) => ids.push(view.read(cx).pane_id),
            crate::ui::pane::PaneSlot::Connecting(pending) => {
                if let Some(id) = pending.read(cx).spawn.restore_pane {
                    ids.push(id);
                }
            }
        }
    }
    if let Some(layout) = tab.asleep_layout() {
        collect_session_pane_ids(layout, &mut ids);
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

impl Tty7App {
    /// Whether the tab rail is on screen — the same three conditions `render`
    /// assembles the layout from, in one place the panel opposite can ask.
    pub(crate) fn sidebar_open(&self, cx: &gpui::App) -> bool {
        let has_virtual = !WorkspaceStore::agent_sessions(cx, self.workspace).is_empty();
        cx.global::<Config>().tab_bar_position == crate::core::config::TabBarPosition::Left
            && (!self.tabs.is_empty() || has_virtual || self.has_bots_here(cx))
            && !self.sidebar_collapsed
    }

    /// What the right panel has reserved, from the sidebar's point of view.
    pub(crate) fn right_panel_floor(&self, window: &Window, cx: &gpui::App) -> f32 {
        if self.right_panel_open(cx) {
            self.right_panel_min_px(window, cx)
        } else {
            0.
        }
    }

    pub(crate) fn sidebar_max_px(&self, window: &Window, cx: &gpui::App) -> f32 {
        crate::ui::app::side_panel_max(
            window.viewport_size().width.as_f32(),
            MIN_SIDEBAR_WIDTH,
            self.right_panel_floor(window, cx) + self.document_floor(cx),
        )
    }

    /// How wide the sidebar is drawn, given the live cell and the cap the rest
    /// of the window leaves it. Read here rather than clamped at each caller so
    /// the document column's budget and the sidebar itself can never disagree
    /// about how much width is already spoken for.
    pub(crate) fn sidebar_px(&self, window: &Window, cx: &gpui::App) -> f32 {
        self.sidebar_width
            .get()
            .clamp(MIN_SIDEBAR_WIDTH, self.sidebar_max_px(window, cx))
    }

    /// The sidebar. Not built for every frame of the window, see
    /// [`crate::ui::side_panels`].
    pub(crate) fn tab_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let active = self.active;
        // Its own row is the one that is selected then.
        let on_bot_page = self.on_bot_page();
        let sf = cx.global::<crate::ui::presets::Surfaces>().rail;
        let show_badges = self.mod_hint_badges;
        let width = self.sidebar_px(window, cx);
        let query = self.sidebar_search.read(cx).value().trim().to_lowercase();
        // Blanked here, written again from paint: a row filtered out by the
        // search — or hidden with its collapsed group — must leave no rectangle
        // behind for a pane to be dropped between.
        *self.sidebar_slots.borrow_mut() = vec![Bounds::default(); self.tabs.len()];
        // Read before it is blanked: the rectangles a tab held over the
        // sidebar is measured against are the ones drawn last frame, the
        // same way a pane dropped here is. Blanked and written again below
        // so a group that folds or filters away stops accepting drops.
        let over_group = self.sidebar_regroup_target(window);
        // Taken rather than read, for the same reason: last frame's divider is
        // what a drag is measured against, and the one drawn below replaces it.
        let divider_last = self.sidebar_divider.take();
        let lifting_row = crate::ui::reorder::dragged_sidebar_tab(&self.reorder).is_some();
        // Offered every frame the pointer is over a group, and cleared with
        // the rest of the drag's pending state on the frames it is not — so
        // letting go anywhere else drops on nothing.
        if let Some(target) = over_group {
            crate::ui::reorder::set_regroup(&self.reorder, target);
        }
        self.sidebar_group_slots.borrow_mut().clear();
        // Every group drops itself when its rows filter out, so a query that
        // matches nothing left the sidebar showing only its own search box.
        let bots = self.bot_group(&query, cx);
        let mut any_rows = bots.is_some();

        let mut list = v_flex()
            .id("tab-sidebar-list")
            // A folder dragged in from Finder is pinned as a group of its own.
            .drag_over::<ExternalPaths>(|s, _, _, cx| s.bg(cx.theme().drag_border.opacity(0.06)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.pin_dropped_folders(paths.paths(), cx)
            }))
            .track_scroll(&self.sidebar_scroll)
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .px_3()
            .pb(px(20.))
            .gap(px(GROUP_GAP))
            .children(bots);

        let keys: Rc<Vec<Option<GroupKey>>> = Rc::new(self.sidebar_group_keys(cx));
        let groups = &self.sidebar_groups;
        let auto_grouping = cx.global::<Config>().sidebar_auto_grouping;
        let virtual_sessions = WorkspaceStore::agent_sessions(cx, self.workspace);
        let summary_by_id: HashMap<AgentSessionId, AgentSessionSummary> = virtual_sessions
            .iter()
            .cloned()
            .map(|summary| (summary.id, summary))
            .collect();
        let pane_tab: HashMap<u64, usize> = self
            .tabs
            .iter()
            .enumerate()
            .flat_map(|(index, tab)| {
                tab_pane_ids(tab, cx)
                    .into_iter()
                    .map(move |pane| (pane, index))
            })
            .collect();
        let placements =
            place_virtual_sessions(&virtual_sessions, &keys, &pane_tab, groups, auto_grouping);
        let virtual_keys: Vec<Option<GroupKey>> = placements
            .iter()
            .map(|placed| placed.group.clone())
            .collect();
        let sections = sidebar_sections_with_virtual(&keys, groups, &virtual_keys);
        let mut tab_virtual_children: HashMap<usize, Vec<AgentSessionId>> = HashMap::new();
        let mut session_virtual_children: HashMap<AgentSessionId, Vec<AgentSessionId>> =
            HashMap::new();
        let mut virtual_roots: HashMap<Option<GroupKey>, Vec<AgentSessionId>> = HashMap::new();
        for placed in &placements {
            match placed.parent {
                VirtualRowParent::Root => virtual_roots
                    .entry(placed.group.clone())
                    .or_default()
                    .push(placed.id),
                VirtualRowParent::Tab(tab) => {
                    tab_virtual_children.entry(tab).or_default().push(placed.id)
                }
                VirtualRowParent::Session(parent) => session_virtual_children
                    .entry(parent)
                    .or_default()
                    .push(placed.id),
            }
        }
        let tab_virtual_badges = tab_virtual_badges(&virtual_sessions, &pane_tab);
        let tab_virtual_waiting_targets = tab_virtual_waiting_targets(&virtual_sessions, &pane_tab);
        let collapsed_virtual = self.sidebar_virtual_collapsed.borrow().clone();
        let log_availability = self.agent_session_log_availability(cx);
        let now_ms = crate::core::config::unix_now().saturating_mul(1000);
        // A search outranks a fold. Typing something that matches a row inside
        // a folded group has to show that row — a box that says nothing
        // matches while the match sits behind a chevron is just lying.
        let folds_apply = query.is_empty();

        // ⌘N runs ActivateTabN, which goes through `activate_visual` — the
        // Nth row as the sidebar lays it out, not the Nth tab in `self.tabs`.
        // The badge has to be read off the same order or it names a chord that
        // opens a different tab, so take it from `visual_tab_order` rather than
        // flattening `sections` a second time here.
        let badge_pos: Vec<usize> = {
            let mut pos = vec![0usize; self.tabs.len()];
            for (n, i) in self.visual_tab_order(cx).into_iter().enumerate() {
                pos[i] = n;
            }
            pos
        };

        // The row shows an elided title and a branch; the filter used to read
        // only the elided title, so typing the branch you can see, or the part
        // of the path the row dropped, matched nothing. The label is built
        // here only when there is a query to match it against — the rows
        // themselves elide against measured width and no longer need it.
        let visible_by_section: Vec<Vec<usize>> = sections
            .iter()
            .map(|s| {
                s.tabs
                    .iter()
                    .copied()
                    .filter(|&i| {
                        query.is_empty()
                            || self
                                .tab_label(&self.tabs[i], i, Some(window), cx)
                                .to_lowercase()
                                .contains(&query)
                            || self.tabs[i]
                                .leaf_title(Some(window), cx)
                                .to_lowercase()
                                .contains(&query)
                            || self.tabs[i]
                                .git_status(Some(window), cx)
                                .is_some_and(|g| g.branch.to_lowercase().contains(&query))
                    })
                    .collect()
            })
            .collect();

        let virtual_matches = |summary: &AgentSessionSummary| -> bool {
            query.is_empty()
                || summary.title.to_lowercase().contains(&query)
                || summary.agent.to_lowercase().contains(&query)
                || summary
                    .current
                    .as_deref()
                    .is_some_and(|text| text.to_lowercase().contains(&query))
                || summary.id.to_string().contains(&query)
        };
        let virtual_visible_by_section: Vec<Vec<AgentSessionId>> = sections
            .iter()
            .map(|section| {
                placements
                    .iter()
                    .filter(|placed| placed.group.as_ref() == section.key.as_ref())
                    .filter(|placed| {
                        summary_by_id
                            .get(&placed.id)
                            .is_some_and(|summary| virtual_matches(summary))
                    })
                    .map(|placed| placed.id)
                    .collect()
            })
            .collect();

        let pointer = window.mouse_position();
        // The row text is measured against real glyphs before it is elided:
        // `text_sm` is 0.875rem and `text_xs` 0.75rem, resolved here so the
        // measurement and the render use the same sizes and family.
        let font = gpui::Font {
            family: cx.theme().font_family.clone(),
            features: Default::default(),
            fallbacks: None,
            weight: Default::default(),
            style: Default::default(),
        };
        // The active row renders its title at `FontWeight::MEDIUM`, which is
        // wider than the regular weight in any proportional face. Measuring
        // it as regular would let the one row the user is looking at overflow
        // into the truncation this is here to avoid.
        let title_font_active = gpui::Font {
            weight: FontWeight::MEDIUM,
            ..font.clone()
        };
        let rem = window.rem_size().as_f32();
        // Measure with the same interface scale used to paint the header.
        let header_size = rem * META_REM;
        // The git lines and the group header paint with `tabular()` figures,
        // which set a `1` as wide as an `8`; measuring them proportionally
        // came out a few pixels short on counts like `+1565 −124`, and the
        // front-elided branch then lost its tail to CSS truncation as well.
        let meta_font = gpui::Font {
            features: tabular(),
            ..font.clone()
        };
        let header_font = gpui::Font {
            weight: FontWeight::MEDIUM,
            ..meta_font.clone()
        };
        // On the rail the diff counts are metadata like the branch beside
        // them, so they take its caption ink; the hover card, which is where
        // someone goes to read them, keeps the resting green and red.
        let rail_fill: gpui::Hsla = gpui::rgb(sf.base).into();
        let count_ink = cx.theme().muted_foreground;
        let added_ink = crate::ui::presets::resting_ink(
            cx.theme().success,
            cx.theme().muted_foreground,
            rail_fill,
        );
        let removed_ink = crate::ui::presets::resting_ink(
            cx.theme().danger,
            cx.theme().muted_foreground,
            rail_fill,
        );
        // A pinned group is drawn with no tabs in it — it is kept, and the
        // row it grows says how to fill it — except while a search is
        // narrowing the list, where a group with nothing matching is noise.
        let rendered = |ix: &usize| {
            !visible_by_section[*ix].is_empty()
                || !virtual_visible_by_section[*ix].is_empty()
                || (query.is_empty() && sections[*ix].pinned().is_some())
        };
        // Pinned headers reorder among themselves, by hand; that order is the
        // workspace's and is written back whole when a drag lands.
        let pinned_slots: Vec<usize> = (0..sections.len())
            .filter(|&ix| sections[ix].pinned().is_some())
            .filter(rendered)
            .collect();
        let pinned_rects: Rc<RefCell<Vec<Bounds<Pixels>>>> =
            Rc::new(RefCell::new(vec![Bounds::default(); pinned_slots.len()]));
        let pinned_preview = reorder::preview(
            &self.reorder,
            &Surface::PinnedGroups,
            pinned_slots.len(),
            pointer,
        )
        .filter(|p| reorder::dragged_group(&self.reorder) == sections[pinned_slots[p.from]].key);
        let pinned_display: Vec<usize> = match &pinned_preview {
            Some(p) => {
                let all: Vec<GroupId> = groups.pinned.iter().map(|g| g.id).collect();
                let shown: Vec<GroupId> = pinned_slots
                    .iter()
                    .filter_map(|&ix| sections[ix].pinned())
                    .collect();
                if let Some(order) = reordered_pinned(&all, &shown, p.from, p.target) {
                    let listed = self.listed_groups();
                    reorder::set_pending(&self.reorder, &Surface::PinnedGroups, order, listed);
                }
                p.order.clone()
            }
            None => (0..pinned_slots.len()).collect(),
        };
        // Every auto group draws a header, and a header is what there is to
        // grab, so these are the slots the auto-group surface runs over.
        // Ungrouped is excluded: it is where the keyless tabs fall, and it
        // always sits last.
        let keyed_slots: Vec<usize> = (0..sections.len())
            .filter(|&ix| {
                sections[ix]
                    .key
                    .as_ref()
                    .is_some_and(|k| k.auto().is_some())
            })
            .filter(rendered)
            .collect();
        let keyed_groups = keyed_slots.len();
        let group_slots: Rc<RefCell<Vec<Bounds<Pixels>>>> =
            Rc::new(RefCell::new(vec![Bounds::default(); keyed_groups]));
        let group_preview = reorder::preview(
            &self.reorder,
            &Surface::SidebarGroups,
            keyed_groups,
            pointer,
        )
        .filter(|p| reorder::dragged_group(&self.reorder) == sections[keyed_slots[p.from]].key);
        let keyed_keys: Vec<AutoKey> = keyed_slots
            .iter()
            .filter_map(|&ix| sections[ix].key.as_ref()?.auto().cloned())
            .collect();
        let slot_display: Vec<usize> = match &group_preview {
            Some(p) => {
                if let (Some(from), Some(to)) = (keyed_keys.get(p.from), keyed_keys.get(p.target))
                    && let Some(order) = regrouped_order(&keys, from, to)
                {
                    let listed = self.listed_tabs();
                    reorder::set_pending(&self.reorder, &Surface::SidebarGroups, order, listed);
                }
                p.order.clone()
            }
            None => (0..keyed_groups).collect(),
        };
        let mut blocks: Vec<(Option<HeaderSlot>, usize)> = pinned_display
            .into_iter()
            .map(|slot| (Some(HeaderSlot::Pinned(slot)), pinned_slots[slot]))
            .collect();
        let first_unpinned = blocks.len();
        blocks.extend(
            slot_display
                .into_iter()
                .map(|slot| (Some(HeaderSlot::Auto(slot)), keyed_slots[slot])),
        );
        blocks.extend(
            (0..sections.len())
                .filter(|&ix| sections[ix].key.is_none())
                .filter(rendered)
                .map(|ix| (None, ix)),
        );
        // The divider: kept groups above it, derived ones below. Drawn
        // whenever something is kept, and while an auto header is in the air
        // even when nothing is yet — carrying it above the divider is how it
        // gets pinned, so there has to be a divider to carry it above.
        let lifted_auto = reorder::dragged_auto_group(&self.reorder);
        let show_divider = !groups.pinned.is_empty() || lifted_auto.is_some();
        let pin_hover = lifted_auto.is_some()
            && divider_last.is_some_and(|d| pointer.y < d.origin.y + d.size.height);
        if pin_hover {
            reorder::set_pin(&self.reorder);
        }
        let divider_lit = pin_hover || over_group == Some(reorder::Regroup::ToAuto);
        let divider_zone = groups.pinned.is_empty();
        let mut divider_drawn = false;
        // Whether the tab in the air is kept in a pinned group — then
        // everything below the divider is somewhere it can go.
        let lifted_is_kept = reorder::dragged_sidebar_tab(&self.reorder).is_some_and(|id| {
            self.tabs
                .iter()
                .find(|t| t.tree_id.get() == id)
                .and_then(|t| t.group.get())
                .is_some_and(|g| groups.contains(g))
        });
        let workspace_is_local = !crate::core::session::WorkspaceStore::all(cx)
            .get(self.workspace)
            .is_some_and(|w| w.is_remote());

        // A reveal whose row is not drawn this frame (folded away, or the tab
        // gone) is dropped, so it cannot fire when the row turns up later.
        let reveal = self.sidebar_reveal.get();
        let mut reveal_drawn = false;
        for (n, (group_slot, group_ix)) in blocks.into_iter().enumerate() {
            if n == first_unpinned && show_divider {
                list = list.child(self.sidebar_divider(divider_lit, divider_zone, cx));
                divider_drawn = true;
            }
            let section = &sections[group_ix];
            let group_key = section.key.clone();
            // Only a group that draws a header can be folded — there is
            // nothing to click otherwise, and the one headerless section (the
            // list below the pinned groups, when nothing else is there) must
            // never answer to Ungrouped's fold.
            let folded =
                section.name.is_some() && folds_apply && groups.is_folded(group_key.as_ref());
            let mut rows: Vec<ContextMenu<Stateful<Div>>> = Vec::new();
            // The header keeps counting every row the group has; folding only
            // stops them being drawn. Nothing downstream then registers a
            // rectangle for them, which is what keeps a pane from being
            // dropped into a group that is shut.
            //
            // No exception for the active tab. A fold that leaves one row
            // hanging under a shut chevron, with the header counting rows
            // that are not there, reads as a list that failed to load. The
            // cost is that ⌘T inside a folded group — `spawn_group` seeds
            // the new tab with the group it came from — puts the new tab
            // behind the chevron: the pane area shows the fresh shell and the
            // header count goes up, but the row waits for the group to open.
            let row_count =
                visible_by_section[group_ix].len() + virtual_visible_by_section[group_ix].len();
            let visible: Vec<usize> = match folded {
                true => Vec::new(),
                false => visible_by_section[group_ix].clone(),
            };
            let visible_tabs: Vec<usize> = visible.clone();
            let row_slots: Rc<RefCell<Vec<Bounds<Pixels>>>> =
                Rc::new(RefCell::new(vec![Bounds::default(); visible.len()]));
            let virtual_included = |id: AgentSessionId| -> bool {
                summary_by_id
                    .get(&id)
                    .is_some_and(|summary| virtual_matches(summary))
            };
            let root_virtual_rows: Vec<(AgentSessionId, usize)> = if folded {
                Vec::new()
            } else {
                flatten_virtual_rows(
                    virtual_roots
                        .get(&group_key)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    0,
                    &session_virtual_children,
                    &collapsed_virtual,
                    &virtual_included,
                )
            };
            let mut tab_virtual_rows: HashMap<usize, Vec<(AgentSessionId, usize)>> = HashMap::new();
            if !folded {
                for &tab_index in &visible {
                    let Some(kids) = tab_virtual_children.get(&tab_index) else {
                        continue;
                    };
                    let tab_id = self.tabs[tab_index].tree_id.get();
                    if collapsed_virtual.contains(&VirtualCollapseKey::Tab(tab_id)) {
                        continue;
                    }
                    let rows = flatten_virtual_rows(
                        kids,
                        1,
                        &session_virtual_children,
                        &collapsed_virtual,
                        &virtual_included,
                    );
                    if !rows.is_empty() {
                        tab_virtual_rows.insert(tab_index, rows);
                    }
                }
            }
            let row_preview = reorder::preview(
                &self.reorder,
                &Surface::SidebarRows(group_key.clone()),
                visible.len(),
                pointer,
            )
            .filter(|p| {
                let from = &self.tabs[visible[p.from]];
                reorder::dragged_tab(&self.reorder) == Some(from.tree_id.get())
            });
            // A group whose rows all sit on the same branch with the same
            // diff says so once, on its header, instead of once per row.
            // Four copies of `pr-818 +94 −26` under one heading describe the
            // repo, not the tabs, and being the only coloured text in the
            // column they were also the loudest thing in it. Read off every
            // row the group counts rather than the ones it draws, so a folded
            // group still names its branch.
            //
            // A lone row is no exception. Its branch describes the same repo
            // the heading above it names, and leaving it down there gave a
            // one-tab group a shape no other group in the column has: a
            // bare heading over a two-line row. It lifts like any other.
            let shared_git: Option<SharedGit> = section.name.as_ref().and_then(|_| {
                let rows = &visible_by_section[group_ix];
                if rows.is_empty() {
                    return None;
                }
                // Only rows that *have* a status get a vote. A tab that was
                // just opened has none until its shell reports a directory
                // and the poll comes back; counting it as a disagreement
                // pulled the branch off the header and grew a branch line
                // under every sibling for the half second it took, then
                // folded them all back — the column jumped twice for every
                // ⌘T. Unknown is not different; it is not yet known.
                let mut known = rows
                    .iter()
                    .filter_map(|&i| Some((i, self.tabs[i].git_status(Some(window), cx)?)));
                let (first, status) = known.next()?;
                let same = known.all(|(_, other)| other == status);
                same.then(|| SharedGit {
                    status,
                    click: git_click(&self.tabs[first], window, cx),
                    rows: rows.clone(),
                })
            });
            for (slot, i) in visible.into_iter().enumerate() {
                let badge_pos = badge_pos[i];
                let tab = &self.tabs[i];
                let tab_tree_id = tab.tree_id.get();
                reveal_drawn |= reveal == Some(tab_tree_id);
                let is_active = i == active && !on_bot_page;
                let virtual_badge = tab_virtual_badges.get(&i).copied().unwrap_or_default();
                let virtual_waiting_target = tab_virtual_waiting_targets.get(&i).copied();
                let has_virtual_children = tab_virtual_children
                    .get(&i)
                    .is_some_and(|children| !children.is_empty());
                let tab_virtual_collapsed =
                    collapsed_virtual.contains(&VirtualCollapseKey::Tab(tab_tree_id));
                let close_overlay = !(show_badges && badge_pos < 9);
                let ssh_dot = self.tab_ssh_dot(tab, cx);
                let asleep = tab.is_asleep();
                let agent = tab.agent(cx).or_else(|| tab.asleep_agent());
                let agent_status = tab.agent_status(cx);
                let agent_unread = tab.agent_unread_count(cx);
                let git_cwd = git_click(tab, window, cx);
                let badge_extra = if show_badges && badge_pos < 9 {
                    row_metrics::BADGE + row_metrics::GAP
                } else {
                    0.
                };
                let zoomed = self.tab_is_zoomed(i);
                let zoom_extra = if zoomed {
                    row_metrics::ZOOM + row_metrics::GAP
                } else {
                    0.
                };
                // The sleep mark takes the zoom mark's size; a sleeping tab
                // has no panes on screen to zoom, so the two never share a row.
                let zoom_extra = if asleep {
                    zoom_extra + row_metrics::ZOOM + row_metrics::GAP
                } else {
                    zoom_extra
                };
                // Status rides at the row's trailing end, where the badge
                // would be; the badge wins while the modifier is held.
                let status_dot = match show_badges && badge_pos < 9 {
                    true => None,
                    false => self.row_status_dot(agent_status, agent_unread, rail_fill),
                };
                let status_extra = match status_dot.is_some() {
                    true => row_metrics::STATUS + row_metrics::GAP,
                    false => 0.,
                };
                let virtual_badge_shown = has_virtual_children || virtual_badge.count > 0;
                let virtual_badge_reserve = close_overlay && status_dot.is_none();
                let virtual_badge_extra = if virtual_badge_shown {
                    row_metrics::ZOOM
                        + row_metrics::BADGE
                        + row_metrics::GAP
                        + if virtual_badge_reserve {
                            crate::ui::tab_strip::MIN_TARGET + 12.
                        } else {
                            0.
                        }
                } else {
                    0.
                };
                // Elision is measured against this budget so the label and
                // branch never wrap or overflow into CSS truncation.
                let label_avail = (row_metrics::text_budget(width)
                    - badge_extra
                    - zoom_extra
                    - status_extra
                    - virtual_badge_extra)
                    .max(48.);
                let title_size = 0.875 * rem;
                let meta_size = META_REM * rem;
                let title_font = if is_active { &title_font_active } else { &font };
                // Title: the *full* label, elided further down once the
                // working directory beside it has said how much of the line
                // it wants. A wide sidebar shows the whole thing and a narrow
                // one keeps whichever end identifies it — the tail for a
                // path, both edges for anything else. A fixed segment cap
                // (`short_title`) would elide even when the row has room, so
                // only the width may decide here.
                //
                // `full_title` is the unelided string the card can expand
                // back to; `None` means the row is showing a placeholder that
                // no card can improve on.
                //
                // The ladder the strip and the switcher climb, read here for
                // the name and not for the shortening: this column measures in
                // pixels and lets a card expand the row back to the whole
                // string, so it wants what `label_of` would have cut down
                // rather than the cut. A renamed tab is elided like anything
                // else — and so the card has to be able to spell it back out.
                let (title_text, full_title) = match self.full_tab_label(tab, Some(window), cx) {
                    Some(raw) => {
                        let full = SharedString::from(raw);
                        (full.clone(), Some(full))
                    }
                    // Nothing to expand: the row is naming an unnamed shell,
                    // not hiding a title behind an ellipsis.
                    None => {
                        let placeholder = SharedString::from(t_fmt(
                            L10nKey::TabUnnamedShell,
                            &[("n", &((i + 1).to_string()))],
                        ));
                        (placeholder, None)
                    }
                };
                let mut branch_shown: Option<(SharedString, SharedString, u32, u32)> = None;
                let mut cwd_shown: Option<(SharedString, SharedString)> = None;
                let git_line = match shared_git.is_some() {
                    true => None,
                    false => tab.git_status(Some(window), cx),
                }
                .map(|g| {
                    let mut line = h_flex()
                        .id(("sidebar-git", i))
                        .w_full()
                        .items_center()
                        .gap_1p5()
                        .text_size(px(meta_size))
                        .text_color(cx.theme().muted_foreground)
                        .font_features(tabular());
                    let counts_w = counts_width(&window.text_system(), &meta_font, meta_size, &g);
                    // Branch: cut from the end, the way any other label is.
                    let branch_avail = (label_avail - counts_w).max(0.);
                    let shown = elide_end_clusters(
                        &window.text_system(),
                        &meta_font,
                        meta_size,
                        &g.branch,
                        branch_avail,
                    );
                    branch_shown = Some((
                        shown.clone(),
                        SharedString::from(g.branch.clone()),
                        g.added,
                        g.removed,
                    ));
                    line = line.child(div().flex_1().min_w_0().truncate().child(shown));
                    if g.added > 0 || g.removed > 0 {
                        let mut counts = h_flex()
                            .id(("sidebar-diff", i))
                            .flex_shrink_0()
                            .items_center()
                            .gap_1p5()
                            .when_some(git_cwd, |counts, (host, cwd)| {
                                // A click target inside a click target: the row
                                // highlights as a whole, which says nothing
                                // about the counts being their own button. The
                                // underline the SFTP breadcrumb uses for
                                // clickable text says where this one starts.
                                counts
                                    .cursor_pointer()
                                    .hover(|s| s.underline())
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            // Swallowing the press also swallows the
                                            // row's click, the only thing that
                                            // activates a tab — so this row has to
                                            // activate itself, or the overlay lands
                                            // in whichever tab was already on
                                            // screen, carrying this row's repo (#706).
                                            this.activate(i, window, cx);
                                            this.toggle_diff_overlay(host, cwd.clone(), window, cx);
                                        }),
                                    )
                            });
                        if g.added > 0 {
                            counts = counts
                                .child(div().text_color(count_ink).child(format!("+{}", g.added)));
                        }
                        if g.removed > 0 {
                            counts = counts.child(
                                div().text_color(count_ink).child(format!("−{}", g.removed)),
                            );
                        }
                        line = line.child(counts);
                    }
                    line
                });
                // Outside a repo there is no branch line, and the working
                // directory rides on the title's own line rather than growing
                // a second one under it: a group of plain shells was a column
                // of two-line rows describing paths that mostly agree, which
                // is twice the height for a line of small grey text nobody
                // was reading. A row keeps its second line only for a branch.
                let cwd_full: Option<SharedString> = match git_line.is_none()
                    && shared_git.is_none()
                {
                    false => None,
                    true => tab
                        .pane
                        .focused_or_first(window, cx)
                        .and_then(|leaf| {
                            let leaf = leaf.read(cx);
                            Some((leaf.effective_cwd()?, leaf.display_home(cx)))
                        })
                        .map(|(cwd, home)| {
                            let text = cwd.display().to_string();
                            SharedString::from(abbreviate_home(&text, home.as_deref()).into_owned())
                        })
                        // The title already carries the whole path; a second
                        // copy adds noise, not information.
                        .filter(|full| full.as_ref() != title_text.as_ref()),
                };
                // The path takes what it needs up to half the line and the
                // title keeps the rest — the same split a group header makes
                // with the branch beside its heading. Flex would hand the
                // overflow to the two of them in proportion to what each
                // asked for, which cuts the longer string hardest.
                let cwd_want = cwd_full.as_ref().map(|full| {
                    row_metrics::META_GAP
                        + measure_text(&window.text_system(), &font, meta_size, full)
                });
                let title_avail = match cwd_want {
                    Some(want) => (label_avail - want.min(label_avail * 0.5)).max(ROW_TITLE_FLOOR),
                    None => label_avail,
                };
                let shown_title = elide_label(
                    &window.text_system(),
                    title_font,
                    title_size,
                    &title_text,
                    title_avail,
                );
                if let Some(full) = cwd_full {
                    // Measured against what the title actually took, not what
                    // it was allowed to: a short title hands the slack back
                    // instead of leaving the path elided around a gap.
                    let avail = (label_avail
                        - measure_text(
                            &window.text_system(),
                            title_font,
                            title_size,
                            &shown_title,
                        )
                        - row_metrics::META_GAP)
                        .max(0.);
                    if avail >= ROW_CWD_FLOOR {
                        let shown = elide_path_keep_tail(
                            &window.text_system(),
                            &font,
                            meta_size,
                            &full,
                            avail,
                        );
                        cwd_shown = Some((shown, full));
                    }
                }
                let rename_input = self
                    .renaming
                    .as_ref()
                    .filter(|r| r.tab == tab.tree_id.get())
                    .map(|r| r.input.clone());

                let shown = SidebarRowShown {
                    title: full_title.map(|full| (shown_title.clone(), full)),
                    branch: branch_shown.clone(),
                    cwd: cwd_shown.clone(),
                };
                let info = self.sidebar_info(tab, window, cx, &shown);
                // Colors are captured by value so the tooltip builder (which
                // borrows no app state) can style the card on its own.
                let muted = cx.theme().muted_foreground;
                let success = added_ink;
                let danger = removed_ink;

                // A row that grows a branch line under its title stands at
                // `ROW_HEIGHT_TWO_LINE`; a one-line row at `ROW_HEIGHT`.
                let two_line = git_line.is_some();
                let row_h = match two_line {
                    true => ROW_HEIGHT_TWO_LINE,
                    false => ROW_HEIGHT,
                };
                let label_region = match rename_input {
                    Some(input) => div()
                        .id(("sidebar-rename", i))
                        .flex_1()
                        .min_w_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        // The row switches tabs on the *release* now, so
                        // holding the press back is no longer enough: a click
                        // landing in the field would reach the row behind it
                        // and switch away from the name being typed, taking
                        // the focus with it.
                        .on_click(|_, _, cx| cx.stop_propagation())
                        // No inset of its own: the label it replaces starts
                        // flush, and the field's 12px padding jumped the name
                        // sideways the moment rename began.
                        .child(Input::new(&input).appearance(false).px_0())
                        .into_any_element(),
                    None => v_flex()
                        .id(("sidebar-label", i))
                        .flex_1()
                        .min_w_0()
                        .justify_center()
                        .when_some(info, |col, info| {
                            col.tooltip(move |window, cx| {
                                // `Tooltip::element` rebuilds its content on
                                // every hover, so the captured info is cloned
                                // per call instead of being moved out.
                                let info = info.clone();
                                gpui_component::tooltip::Tooltip::element(move |_window, _cx| {
                                    let card = v_flex()
                                        .gap_1()
                                        // The card is the one place that
                                        // promised the whole string, so a long
                                        // path wraps here rather than being
                                        // truncated a second time.
                                        .when_some(info.title.clone(), |c, title| {
                                            c.child(
                                                div()
                                                    .max_w(px(420.))
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(title),
                                            )
                                        })
                                        .when_some(
                                            info.branch.clone(),
                                            |c, (branch, added, removed)| {
                                                let mut line = h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(
                                                        gpui::svg()
                                                            .path("icons/git-branch.svg")
                                                            .flex_shrink_0()
                                                            .size(px(11.))
                                                            .text_color(muted),
                                                    )
                                                    .child(div().child(branch));
                                                if added > 0 {
                                                    line = line.child(
                                                        div()
                                                            .text_color(success)
                                                            .child(format!("+{added}")),
                                                    );
                                                }
                                                if removed > 0 {
                                                    line = line.child(
                                                        div()
                                                            .text_color(danger)
                                                            .child(format!("−{removed}")),
                                                    );
                                                }
                                                c.child(line)
                                            },
                                        )
                                        .when_some(info.cwd.clone(), |c, cwd| {
                                            c.child(
                                                div()
                                                    .max_w(px(420.))
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(cwd),
                                            )
                                        })
                                        .when_some(info.host.clone(), |c, host| {
                                            c.child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(
                                                        gpui::svg()
                                                            .path("icons/machine-remote.svg")
                                                            .flex_shrink_0()
                                                            .size(px(11.))
                                                            .text_color(muted),
                                                    )
                                                    .child(div().truncate().child(host)),
                                            )
                                        });
                                    card
                                })
                                .build(window, cx)
                            })
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .when(is_active, |d| d.font_weight(FontWeight::MEDIUM))
                                        .child(shown_title),
                                )
                                // The path is elided to the room the title
                                // left, so it may not shrink again here — a
                                // second cut would come out of its tail, the
                                // half that says which directory this is.
                                .when_some(cwd_shown.map(|(cwd, _)| cwd), |line, cwd| {
                                    line.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(cwd),
                                    )
                                }),
                        )
                        .children(git_line)
                        .into_any_element(),
                };

                let row = h_flex()
                    .id(("tab-row", i))
                    // What a screen reader announces and presses: the full
                    // title, not the elided one drawn.
                    .role(gpui::Role::Tab)
                    .aria_label(SharedString::from(title_text.to_string()))
                    .aria_selected(is_active)
                    .group(SharedString::from(format!("tab-row-{i}")))
                    .cursor_pointer()
                    .on_drag(DragTab, {
                        let state = self.reorder.clone();
                        let slots = row_slots.clone();
                        let group_key = group_key.clone();
                        let id = tab.tree_id.get();
                        move |_drag, grab, _window, cx| {
                            cx.stop_propagation();
                            *state.borrow_mut() = Some(
                                Reorder::new(
                                    Surface::SidebarRows(group_key.clone()),
                                    slot,
                                    slots.borrow().clone(),
                                    Axis::Vertical,
                                    px(ROW_GAP),
                                    grab,
                                )
                                .of_tab(id),
                            );
                            cx.new(|_| DragTab)
                        }
                    })
                    .w_full()
                    .h(px(row_h))
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .gap(px(row_metrics::GAP))
                    .px_2()
                    .rounded(crate::ui::rounding::ROW_RADIUS)
                    .when(is_active, |s| {
                        s.bg(gpui::rgb(sf.selected))
                            .text_color(gpui::rgb(sf.text_selected))
                    })
                    .when(!is_active, |s| {
                        s.text_color(gpui::rgb(sf.text_resting))
                            .hover(|s| s.bg(gpui::rgb(sf.hover)))
                    })
                    // Faded as well as marked, the way the strip's chip is: the
                    // tabs holding nothing should be the quiet ones in the column.
                    .when(asleep, |s| s.opacity(0.6))
                    .when(row_preview.as_ref().is_some_and(|p| p.from == slot), |s| {
                        s.opacity(0.75)
                    })
                    .child(
                        canvas(
                            {
                                let slots = row_slots.clone();
                                // The row by tab as well as by slot: reordering
                                // reads the slots of one group, a pane dropped
                                // on the sidebar reads every row there is.
                                let by_tab = self.sidebar_slots.clone();
                                let reveal = self.sidebar_reveal.clone();
                                let scroll = self.sidebar_scroll.clone();
                                let id = tab.tree_id.get();
                                // The header sits directly above a group's
                                // first row, one gap away.
                                let lead = match slot == 0 && section.name.is_some() {
                                    true => px(HEADER_HEIGHT + ROW_GAP),
                                    false => px(0.),
                                };
                                move |bounds, window, _cx| {
                                    if let Some(s) = slots.borrow_mut().get_mut(slot) {
                                        *s = bounds;
                                    }
                                    if let Some(s) = by_tab.borrow_mut().get_mut(i) {
                                        *s = bounds;
                                    }
                                    if reveal.get() == Some(id) {
                                        reveal.set(None);
                                        let view = scroll.bounds();
                                        let shift = reveal_shift(
                                            (bounds.top(), bounds.bottom()),
                                            lead,
                                            (view.top(), view.bottom()),
                                        );
                                        if shift != px(0.) {
                                            let mut offset = scroll.offset();
                                            offset.y += shift;
                                            scroll.set_offset(offset);
                                            window.refresh();
                                        }
                                    }
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    // Switched on the release, not the press: a press that turns
                    // into a drag is the tab being picked up, and a tab on its
                    // way into another tab's layout must not put itself on
                    // screen on the way there.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, ev, window, cx| {
                        cx.stop_propagation();
                        this.click_tab(i, ev, window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(i, window, cx);
                        }),
                    )
                    .child(self.tab_avatar_plain(
                        ("sidebar-avatar", i),
                        agent,
                        agent_status,
                        ssh_dot,
                        row_metrics::AVATAR,
                        cx,
                    ))
                    // Leading, like the chip's: the trailing end of a row is
                    // the badge's, and the close button fades in over it.
                    .when(zoomed, |row| {
                        row.child(self.zoom_mark(("sidebar-zoom", i), cx))
                    })
                    .when(asleep, |row| {
                        row.child(self.sleep_mark(("sidebar-asleep", i), cx))
                    })
                    .child(label_region)
                    .when(virtual_badge_shown, |row| {
                        row.child(self.parent_tab_virtual_badge(
                            i,
                            virtual_badge,
                            virtual_waiting_target,
                            Some((tab_virtual_collapsed, VirtualCollapseKey::Tab(tab_tree_id))),
                            is_active,
                            virtual_badge_reserve,
                            cx,
                        ))
                    })
                    .children(status_dot)
                    .when(show_badges && badge_pos < 9, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(20.))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if is_active {
                                    gpui::rgb(sf.text_selected).into()
                                } else {
                                    cx.theme().muted_foreground
                                })
                                .child(tab_badge_label(badge_pos)),
                        )
                    })
                    .when(!(show_badges && badge_pos < 9), |row| {
                        let backing: gpui::Hsla = if is_active {
                            gpui::rgb(sf.selected).into()
                        } else {
                            gpui::rgb(sf.hover).into()
                        };
                        let mut fade_from = backing;
                        fade_from.a = 0.;
                        row.child(
                            // The row's full height, not the button's: on a
                            // two-line row the diff count sits under the
                            // button's band, and a band-high backing left the
                            // bottom of "+2" showing beneath the ×.
                            h_flex()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .right(px(6.))
                                .opacity(0.)
                                .group_hover(SharedString::from(format!("tab-row-{i}")), |s| {
                                    s.opacity(1.)
                                })
                                .child(div().w(px(10.)).h_full().bg(linear_gradient(
                                    90.,
                                    linear_color_stop(fade_from, 0.),
                                    linear_color_stop(backing, 1.),
                                )))
                                .child(
                                    div().h_full().flex().items_center().bg(backing).child(
                                        crate::ui::tab_strip::hit_target(
                                            Button::new(("sidebar-close", i))
                                                .icon(IconName::Close)
                                                .ghost()
                                                .xsmall(),
                                        )
                                        .tooltip(t(L10nKey::TabContextCloseTab))
                                        // Held here, because the row behind it
                                        // switches tabs on the release too:
                                        // without this the same click closes
                                        // tab `i` and then activates whichever
                                        // tab slid into its place.
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.close_tab(i, window, cx);
                                            }),
                                        ),
                                    ),
                                ),
                        )
                    });

                let menu_app = cx.entity().downgrade();
                rows.push(row.context_menu(move |menu, window, cx| {
                    Tty7App::tab_context_menu(menu, i, true, &menu_app, window, cx)
                }));
            }

            // An empty pinned group is still drawn: it is kept until deleted.
            if row_count == 0 && section.pinned().is_none() {
                continue;
            }

            let row_display: Vec<usize> = match &row_preview {
                Some(p) => {
                    if let Some(order) =
                        reordered_rows(&keys, groups, &group_key, &visible_tabs, p.from, p.target)
                    {
                        reorder::set_pending(
                            &self.reorder,
                            &Surface::SidebarRows(group_key.clone()),
                            order,
                            self.listed_tabs(),
                        );
                    }
                    p.order.clone()
                }
                None => (0..rows.len()).collect(),
            };
            let mut rows: Vec<Option<ContextMenu<Stateful<Div>>>> =
                rows.into_iter().map(Some).collect();
            let mut ordered_rows: Vec<AnyElement> = Vec::new();
            for slot in row_display {
                ordered_rows.push(match &row_preview {
                    Some(p) if p.from == slot => deferred(
                        rows[slot]
                            .take()
                            .expect("each slot emitted once")
                            .relative()
                            .top(p.held),
                    )
                    .into_any_element(),
                    Some(p) => {
                        let offset = p.offsets[slot].as_f32();
                        rows[slot]
                            .take()
                            .expect("each slot emitted once")
                            .with_animation(
                                (
                                    SharedString::from(format!("row-slide-{}", p.generation)),
                                    slot,
                                ),
                                Animation::new(std::time::Duration::from_millis(REORDER_SLIDE_MS))
                                    .with_easing(ease_out_quint()),
                                move |el, delta| el.top(px(offset * (1. - delta))),
                            )
                            .into_any_element()
                    }
                    None => rows[slot]
                        .take()
                        .expect("each slot emitted once")
                        .into_any_element(),
                });
                let Some(&tab_index) = visible_tabs.get(slot) else {
                    continue;
                };
                if let Some(children) = tab_virtual_rows.get(&tab_index) {
                    for &(id, depth) in children {
                        let Some(summary) = summary_by_id.get(&id) else {
                            continue;
                        };
                        ordered_rows.push(
                            self.virtual_session_row(
                                summary,
                                depth,
                                session_virtual_children
                                    .get(&id)
                                    .is_some_and(|kids| !kids.is_empty()),
                                collapsed_virtual.contains(&VirtualCollapseKey::Session(id)),
                                None,
                                log_availability,
                                now_ms,
                                cx,
                            ),
                        );
                    }
                }
            }
            for &(id, depth) in &root_virtual_rows {
                let Some(summary) = summary_by_id.get(&id) else {
                    continue;
                };
                ordered_rows.push(
                    self.virtual_session_row(
                        summary,
                        depth,
                        session_virtual_children
                            .get(&id)
                            .is_some_and(|kids| !kids.is_empty()),
                        collapsed_virtual.contains(&VirtualCollapseKey::Session(id)),
                        None,
                        log_availability,
                        now_ms,
                        cx,
                    ),
                );
            }
            // A pinned group carries a mark. It is the only thing separating
            // it on sight from a derived one — they behave differently (a
            // `cd` moves a tab out of a repo group and never out of this
            // one), and a group pinned on a real repo would otherwise print a
            // header identical to that repo's.
            let pinned_id = section.pinned();
            let pinned = pinned_id.is_some();
            let pinned_folder: Option<SharedString> = pinned_id
                .and_then(|id| groups.get(id))
                .and_then(|g| g.folder.clone())
                .map(SharedString::from);
            let auto_key_here = group_key.as_ref().and_then(GroupKey::auto).cloned();
            let renaming_group = self
                .group_rename
                .as_ref()
                .filter(|r| Some(r.group) == pinned_id)
                .map(|r| r.input.clone());
            let header = section.name.clone().map(|name| {
                // The header packs a heading and the branch its whole group
                // shares onto one 11px line, and the branch is the unbounded
                // half of it: beside `fix/rpc-proxy-and-error-classification`,
                // `DELTA-NEUTRAL-BOT` came out as `DEL…`. Flex splits an
                // overflow between the two in proportion to how much room each
                // asked for, which is backwards here — the name is what the
                // group *is*, the branch only what it happens to be sitting
                // on. So both are measured against the header's real chrome:
                // the branch gets what it needs up to half the line, the name
                // keeps the rest, and each is elided into its share the way a
                // row already elides its own.
                let ts = window.text_system();
                let mut avail = row_metrics::header_budget(width);
                if folded {
                    avail -= row_metrics::HEADER_ICON + row_metrics::META_GAP;
                }
                if pinned {
                    avail -= PIN_MARK_SIZE + row_metrics::META_GAP;
                }
                let count_label = row_count.to_string();
                if folded {
                    avail -= measure_text(&ts, &meta_font, header_size, &count_label)
                        + row_metrics::META_GAP;
                }
                let avail = avail.max(HEADER_NAME_FLOOR);
                // What the shared branch would take if nothing were in its
                // way: the branch itself, the `·` before its counts, the
                // counts, and the gaps the spacer between the name and the
                // branch sits in.
                // Drawn as a bare `·` with a gap on either side; the gap before
                // it is the one `counts_width` already reserves.
                let sep_w = measure_text(&ts, &meta_font, header_size, META_SEP_TRIMMED)
                    + row_metrics::META_GAP;
                let git_want = shared_git.as_ref().map(|shared| {
                    let counts = counts_width(&ts, &meta_font, header_size, &shared.status);
                    let sep = if counts > 0. { sep_w } else { 0. };
                    2. * row_metrics::META_GAP
                        + measure_text(&ts, &meta_font, header_size, &shared.status.branch)
                        + sep
                        + counts
                });
                let name_avail = header_name_avail(avail, git_want);
                let label = elide_label(&ts, &header_font, header_size, &name, name_avail);
                let name_w = measure_text(&ts, &header_font, header_size, &label);
                let hover_group = SharedString::from(format!("sidebar-group-{group_ix}"));
                let bar = h_flex()
                    .id(("sidebar-group", group_ix))
                    .group(hover_group.clone())
                    .relative()
                    .w_full()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    // The air above a heading is the list's `GROUP_GAP`;
                    // the heading itself is one short caption line.
                    .h(px(HEADER_HEIGHT))
                    .flex_shrink_0()
                    .text_size(px(header_size))
                    .text_color(cx.theme().muted_foreground)
                    .font_features(tabular())
                    .hover(|s| s.text_color(cx.theme().foreground))
                    .on_click(cx.listener({
                        let key = group_key.clone();
                        move |this, _, _window, cx| this.toggle_sidebar_group(key.as_ref(), cx)
                    }))
                    .when_some(group_slot, |header, slot| {
                        let (surface, slot, slots) = match slot {
                            HeaderSlot::Pinned(s) => {
                                (Surface::PinnedGroups, s, pinned_rects.clone())
                            }
                            HeaderSlot::Auto(s) => (Surface::SidebarGroups, s, group_slots.clone()),
                        };
                        let key = group_key.clone();
                        crate::ui::reorder::cursor_grab(header).on_drag(DragGroup, {
                            let state = self.reorder.clone();
                            move |_drag, grab, _window, cx| {
                                cx.stop_propagation();
                                let reorder = Reorder::new(
                                    surface.clone(),
                                    slot,
                                    slots.borrow().clone(),
                                    Axis::Vertical,
                                    px(GROUP_GAP),
                                    grab,
                                );
                                *state.borrow_mut() = Some(match key.clone() {
                                    Some(key) => reorder.of_group(key),
                                    None => reorder,
                                });
                                cx.new(|_| DragGroup)
                            }
                        })
                    })
                    // The heading names the group; the chevron only says
                    // something when there is something behind it. An open
                    // group shows its rows, which is its own answer.
                    .when(folded, |header| {
                        header.child(
                            div()
                                .flex_shrink_0()
                                .child(Icon::new(IconName::ChevronRight).xsmall()),
                        )
                    })
                    // Every kept group carries the mark; it is what sets them
                    // apart from the derived groups below. It is only a mark:
                    // an 11px glyph that reads as status is no place for an
                    // act with no undo, and a stray click on it used to scatter
                    // a folder's tabs back into auto groups. Letting go of a
                    // group is Unpin or Delete Group, in the header's menu. A
                    // click here folds the group like the rest of the header.
                    .when(pinned, |header| {
                        let tip = if pinned_folder.is_some() {
                            L10nKey::SidebarPinnedFolderMark
                        } else {
                            L10nKey::SidebarPinnedGroupMark
                        };
                        header.child(
                            div()
                                .id(("sidebar-group-pin-mark", group_ix))
                                .debug_selector(|| "sidebar-group-pin-mark".into())
                                .flex_shrink_0()
                                .child(Icon::empty().path(PIN_MARK).size(px(PIN_MARK_SIZE)))
                                .tooltip(move |window, cx| {
                                    gpui_component::tooltip::Tooltip::new(t(tip)).build(window, cx)
                                }),
                        )
                    })
                    .child(match renaming_group {
                        Some(input) => div()
                            .id(("sidebar-group-rename", group_ix))
                            .flex_1()
                            .min_w_0()
                            // The header folds the group on click, so a click
                            // landing in the field would shut the very group
                            // whose name is being typed — and take the focus
                            // with it.
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| cx.stop_propagation())
                            // No inset of its own: the label it replaces starts
                            // flush, and the field's 12px padding jumped the name
                            // sideways the moment rename began.
                            .child(Input::new(&input).appearance(false).px_0())
                            .into_any_element(),
                        // Elided above, so the truncation here is only the
                        // backstop for a face that measures wider than it
                        // paints; the name no longer gives room to the branch.
                        None => div()
                            .id(("sidebar-group-name", group_ix))
                            .flex_shrink_0()
                            .min_w_0()
                            .truncate()
                            // A caption, not a title: the rows under it are
                            // what the column is for, so the heading keeps
                            // the metadata's grey and only a medium weight
                            // to stand apart from the branch beside it.
                            .font_weight(FontWeight::MEDIUM)
                            .child(label)
                            // A folder group may have been renamed to anything;
                            // the folder it keeps is what the name stands for.
                            .when_some(pinned_folder.clone(), |name, folder| {
                                name.tooltip(move |window, cx| {
                                    gpui_component::tooltip::Tooltip::new(folder.clone())
                                        .build(window, cx)
                                })
                            })
                            .into_any_element(),
                    })
                    .when_some(shared_git, |bar, shared| {
                        let SharedGit {
                            status,
                            click,
                            rows,
                        } = shared;
                        let counts_w = counts_width(&ts, &meta_font, header_size, &status);
                        let sep = if counts_w > 0. { sep_w } else { 0. };
                        let branch_avail =
                            (avail - name_w - 2. * row_metrics::META_GAP - sep - counts_w).max(0.);
                        // Cut from the end, like a row's.
                        let branch = elide_end_clusters(
                            &ts,
                            &meta_font,
                            header_size,
                            &status.branch,
                            branch_avail,
                        );
                        let mut line = h_flex()
                            .id(("sidebar-group-git", group_ix))
                            .flex_shrink(1.)
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(div().min_w_0().truncate().child(branch));
                        if status.added > 0 || status.removed > 0 {
                            line = line.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .child(META_SEP_TRIMMED),
                            );
                            let mut counts = h_flex()
                                .id(("sidebar-group-diff", group_ix))
                                .flex_shrink_0()
                                .items_center()
                                .gap_1p5()
                                .when_some(click, |counts, (host, cwd)| {
                                    counts
                                        .cursor_pointer()
                                        .hover(|s| s.underline())
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(
                                                move |this, _: &MouseDownEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    // The overlay opens over the
                                                    // active tab; make sure that
                                                    // is one of this group's,
                                                    // the same way a row's counts
                                                    // activate their row first.
                                                    if !rows.contains(&this.active)
                                                        && let Some(&first) = rows.first()
                                                    {
                                                        this.activate(first, window, cx);
                                                    }
                                                    this.toggle_diff_overlay(
                                                        host,
                                                        cwd.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            ),
                                        )
                                });
                            if status.added > 0 {
                                counts = counts.child(
                                    div()
                                        .text_color(count_ink)
                                        .child(format!("+{}", status.added)),
                                );
                            }
                            if status.removed > 0 {
                                counts = counts.child(
                                    div()
                                        .text_color(count_ink)
                                        .child(format!("−{}", status.removed)),
                                );
                            }
                            line = line.child(counts);
                        }
                        bar.child(div().flex_1()).child(line)
                    })
                    // The count is redundant while the rows are on screen; it
                    // is what a shut group has instead of them.
                    .when(folded, |bar| {
                        bar.child(div().flex_shrink_0().child(count_label))
                    })
                    .children(self.header_actions(
                        group_ix,
                        group_key.clone(),
                        hover_group,
                        rail_fill,
                        cx,
                    ));
                // Renaming is offered on a menu rather than a double click:
                // the first click of a double would fold the group, so the
                // name would be edited on a box that just shut. An auto group
                // offers no rename — it is named after its repo or host, and a
                // rename there could only lie about where its tabs are; pin it
                // first, and it is the user's to name.
                //
                // Attached last and erased to `AnyElement`, because the menu
                // wrapper changes the element's type and the arms have to
                // agree.
                let app = cx.entity().downgrade();
                match (pinned_id, auto_key_here.clone()) {
                    (Some(id), _) => {
                        let has_folder = pinned_folder.is_some();
                        bar.context_menu(move |menu, window, cx| {
                            pinned_header_menu(
                                menu,
                                id,
                                has_folder,
                                workspace_is_local,
                                &app,
                                window,
                                cx,
                            )
                        })
                        .into_any_element()
                    }
                    (None, Some(key)) => bar
                        .context_menu(move |menu, _window, _cx| {
                            auto_header_menu(menu, key.clone(), &app)
                        })
                        .into_any_element(),
                    (None, None) => bar.into_any_element(),
                }
            });

            // A tab in the air makes the difference between the two kinds of
            // group visible: the ones that can take it stay lit, the ones
            // that cannot fade back. Until a drag is under way they look
            // alike, and this is where a user finds out which is which
            // without being told.
            let takes_drops = pinned || (lifted_is_kept && n >= first_unpinned);
            let (preview, slot) = match group_slot {
                Some(HeaderSlot::Pinned(s)) => (pinned_preview.as_ref(), Some(s)),
                Some(HeaderSlot::Auto(s)) => (group_preview.as_ref(), Some(s)),
                None => (None, None),
            };
            // An empty pinned group says how to fill it, in the place its
            // rows would be: a tab can be dragged onto it, or opened here.
            let empty_row = (row_count == 0 && !folded)
                .then_some(pinned_id)
                .flatten()
                .map(|id| {
                    h_flex()
                        .id(("sidebar-group-empty", group_ix))
                        .w_full()
                        .h(px(ROW_HEIGHT))
                        .items_center()
                        .gap_2()
                        .pl_2()
                        .rounded(crate::ui::rounding::CARD_RADIUS)
                        .cursor_pointer()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .hover(|s| {
                            s.bg(gpui::rgb(sf.hover))
                                .text_color(cx.theme().sidebar_foreground)
                        })
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .size(px(row_metrics::AVATAR))
                                .child(Icon::empty().path("icons/plus.svg").xsmall()),
                        )
                        .child(t(L10nKey::SidebarGroupNewTab))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.new_tab_in_group(GroupKey::Pinned(id), window, cx)
                        }))
                });
            let block = v_flex()
                .w_full()
                .gap(px(ROW_GAP))
                .when(preview.is_some_and(|p| Some(p.from) == slot), |b| {
                    b.opacity(0.75)
                })
                .when(lifting_row && !takes_drops, |b| b.opacity(0.4))
                .when(
                    pinned_id.is_some_and(|id| over_group == Some(reorder::Regroup::Into(id))),
                    |b| b.rounded_md().bg(cx.theme().drag_border.opacity(0.15)),
                )
                .children(header)
                .children(ordered_rows)
                .children(empty_row)
                .child(
                    canvas(
                        {
                            let slots = match group_slot {
                                Some(HeaderSlot::Pinned(_)) => pinned_rects.clone(),
                                _ => group_slots.clone(),
                            };
                            let landing = self.sidebar_group_slots.clone();
                            // Only a pinned group is recorded, so a drag
                            // looking for somewhere to land finds nothing over
                            // an auto group or over Ungrouped.
                            move |bounds, _window, _cx| {
                                if let Some(slot) = slot
                                    && let Some(s) = slots.borrow_mut().get_mut(slot)
                                {
                                    *s = bounds;
                                }
                                if let Some(id) = pinned_id {
                                    landing.borrow_mut().push((id, bounds));
                                }
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                );

            any_rows = true;
            list = list.child(match (preview, slot) {
                (Some(p), Some(slot)) if p.from == slot => {
                    deferred(block.relative().top(p.held)).into_any_element()
                }
                (Some(p), Some(slot)) => {
                    let offset = p.offsets[slot].as_f32();
                    block
                        .with_animation(
                            (
                                SharedString::from(format!("group-slide-{}", p.generation)),
                                slot,
                            ),
                            Animation::new(std::time::Duration::from_millis(REORDER_SLIDE_MS))
                                .with_easing(ease_out_quint()),
                            move |el, delta| el.top(px(offset * (1. - delta))),
                        )
                        .into_any_element()
                }
                _ => block.into_any_element(),
            });
        }
        if !reveal_drawn {
            self.sidebar_reveal.set(None);
        }
        if show_divider && !divider_drawn {
            list = list.child(self.sidebar_divider(divider_lit, divider_zone, cx));
        }

        // The room under the last row. Right-clicking a row opens that tab's
        // menu, so the list's own — new tab, new group — lives here rather
        // than on the list, where it would open over every row's as well.
        // It keeps a row's height when the list scrolls, so there is always
        // somewhere to click.
        list = list.child(
            div()
                .id("tab-sidebar-empty")
                .flex_1()
                .min_h(px(ROW_HEIGHT))
                .context_menu({
                    let app = cx.entity().downgrade();
                    move |menu, _window, _cx| {
                        let new_tab = app.clone();
                        let new_group = app.clone();
                        menu.min_w(px(200.))
                            .item(PopupMenuItem::new(t(L10nKey::AppMenuNewTab)).on_click(
                                move |_, window, cx| {
                                    let _ = new_tab.update(cx, |this, cx| this.new_tab(window, cx));
                                },
                            ))
                            .item(PopupMenuItem::new(t(L10nKey::SidebarNewGroup)).on_click(
                                move |_, window, cx| {
                                    let _ = new_group
                                        .update(cx, |this, cx| this.new_empty_group(window, cx));
                                },
                            ))
                    }
                }),
        );

        if !any_rows && !query.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(crate::ui::i18n::t_fmt(
                        crate::ui::i18n::L10nKey::SettingsNothingMatches,
                        &[("query", &query)],
                    )),
            );
        }

        // On screen at rest unless the Appearance switch says otherwise; then
        // these two tiles wait for the pointer to reach the rail. The mark
        // stays either way — it names the window rather than doing anything.
        let auto_hide_chrome = cx.global::<Config>().auto_hide_titlebar_buttons;
        let chrome_shown = crate::ui::app::titlebar_chrome_shown(
            auto_hide_chrome,
            self.sidebar_chrome_hover.get(),
        );
        let controls = h_flex()
            .flex_shrink_0()
            .title_strip_row(px(TITLE_BAR_BORDER), cx.theme().transparent)
            .justify_end()
            .gap(px(2.))
            .pr(px(RAIL_INSET))
            .when_some(crate::ui::app::window_mark(), |row, mark| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .pl(px(crate::ui::app::CONTENT_INSET))
                        .child(mark),
                )
                .child(div().flex_1().min_w(px(GRAB_HANDLE_W)))
            })
            .child(
                crate::ui::app::resting_chrome(div().occlude().flex_shrink_0(), chrome_shown)
                    // These are the same controls as the collapsed title bar's
                    // pair. Keep their hit targets and glyphs unchanged when
                    // the sidebar opens, rather than switching to row-sized tiles.
                    .child(self.new_tab_button("sidebar-add", cx)),
            )
            .child(
                crate::ui::app::resting_chrome(div().occlude().flex_shrink_0(), chrome_shown)
                    .child(
                        crate::ui::tab_strip::chrome_tile(
                            Button::new("sidebar-collapse")
                                .icon(Icon::empty().path("icons/panel-left.svg")),
                            false,
                            cx,
                        )
                        .rounded_lg()
                        .accessible_label(t(L10nKey::TabTooltipHideSidebar))
                        .tooltip_element(crate::ui::tab_strip::chord_tooltip(
                            t(L10nKey::TabTooltipHideSidebar),
                            "ToggleLeftPanel",
                            cx,
                        ))
                        .on_click(cx.listener(|this, _, _window, cx| this.toggle_left_panel(cx))),
                    ),
            );
        // The tile inside asks for `w_full`, and a percentage is only a width
        // while some box above it has a real one. This row used to have none of
        // its own and borrowed the column's by cross-axis stretch, which did not
        // always hold; `w_full` here swapped that for a second percentage, and a
        // row whose width is `Percent` is no longer `auto`, so it lost stretch
        // as well — on the passes that size the column from its content there
        // was still nothing to resolve against and the tile fell back to hugging
        // the workspace name. Hand the row real pixels: the rail is
        // `w(px(width))` and layout is border-box, so its content is one pixel
        // narrower than that because of the right border.
        let search = h_flex()
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap(px(7.))
            .h(px(HEAD_CONTROL_HEIGHT))
            .pl_2()
            .pr_1()
            .rounded(px(HEAD_CONTROL_RADIUS))
            .bg(cx.theme().muted)
            .child(
                Icon::new(IconName::Search)
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.sidebar_search)
                        .appearance(false)
                        .cleanable(true)
                        .pl_0(),
                ),
            );
        let workspace_head = v_flex()
            .w(px(width - 1.))
            .flex_shrink_0()
            .gap(px(10.))
            .px(px(RAIL_INSET))
            .pt(px(4.))
            .pb(px(16.))
            .child(self.workspace_head(cx))
            .child(search);

        let container: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        // Read while there is still a `cx` to read it from: the drag handler
        // below only ever sees a `Window`, and the cap it clamps against has to
        // be the same one the layout applies or the sidebar springs back from
        // wherever it was dropped.
        let others_floor = self.right_panel_floor(window, cx) + self.document_floor(cx);
        let backing = canvas(
            {
                let container = container.clone();
                move |bounds, _window, _cx| container.set(Some(bounds))
            },
            {
                let container = container.clone();
                let width_cell = self.sidebar_width.clone();
                let dragging = self.sidebar_dragging.clone();
                move |_bounds, _state, window, _cx| {
                    window.on_mouse_event({
                        let container = container.clone();
                        let width_cell = width_cell.clone();
                        let dragging = dragging.clone();
                        move |ev: &MouseMoveEvent, _phase, window, _cx| {
                            if !dragging.get() {
                                return;
                            }
                            let Some(b) = container.get() else {
                                return;
                            };
                            let raw = (ev.position.x - b.origin.x).as_f32();
                            let max = crate::ui::app::side_panel_max(
                                window.viewport_size().width.as_f32(),
                                MIN_SIDEBAR_WIDTH,
                                others_floor,
                            );
                            width_cell.set(raw.clamp(MIN_SIDEBAR_WIDTH, max));
                            window.refresh();
                        }
                    });
                    window.on_mouse_event({
                        let width_cell = width_cell.clone();
                        let dragging = dragging.clone();
                        move |_ev: &MouseUpEvent, _phase, window, cx| {
                            if !dragging.get() {
                                return;
                            }
                            dragging.set(false);
                            let w = width_cell.get();
                            let cfg = cx.global_mut::<Config>();
                            if cfg.sidebar_width != w {
                                cfg.sidebar_width = w;
                                cfg.save();
                            }
                            window.refresh();
                        }
                    });
                }
            },
        )
        .absolute()
        .size_full();

        let handle_active = self.sidebar_dragging.get();
        let handle = div()
            .group("sidebar-resize")
            .occlude()
            .absolute()
            .top_0()
            .right(px(-(RESIZE_HANDLE_WIDTH / 2.)))
            .w(px(RESIZE_HANDLE_WIDTH))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_col_resize()
            .child(
                div()
                    .w(px(1.))
                    .h_full()
                    .when(handle_active, |d| d.bg(cx.theme().drag_border))
                    .group_hover("sidebar-resize", |s| s.bg(cx.theme().drag_border)),
            )
            .on_mouse_down(MouseButton::Left, {
                let dragging = self.sidebar_dragging.clone();
                move |_ev, window, _cx| {
                    dragging.set(true);
                    window.refresh();
                }
            });

        div()
            .relative()
            .flex_shrink_0()
            .w(px(width))
            .h_full()
            .bg(crate::ui::theme::rail_surface_color(cx))
            .border_r(crate::ui::theme::hairline(window))
            .border_color(cx.theme().sidebar_border)
            .child(backing)
            .child(
                // Real pixels, not `size_full`: the rail's own width is a
                // definite `px`, but a percentage off it is still a percentage,
                // and on the passes that size this column from its content it
                // resolves against nothing. Everything below asks for `w_full`
                // — the tab rows, their group blocks, the scroll area — so one
                // unresolved link here collapsed the whole chain and every row
                // fell back to hugging the longest tab name. Border-box takes
                // the rail's 1px right border off the content width.
                v_flex()
                    .w(px(width - 1.))
                    .h_full()
                    .child(crate::ui::app::title_bar_drag(
                        controls.id("sidebar-titlebar-drag"),
                        "sidebar-titlebar-drag",
                        window,
                        cx,
                    ))
                    .child(workspace_head)
                    .child(crate::ui::scrollbar::with_vertical_scrollbar(
                        "tab-sidebar-scrollbar",
                        list,
                        &self.sidebar_scroll,
                    )),
            )
            .child(handle)
            .when(auto_hide_chrome, |rail| {
                rail.child(crate::ui::app::hover_sheet(
                    "sidebar-chrome-hover",
                    &self.sidebar_chrome_hover,
                ))
            })
    }

    /// The boundary between the kept groups and the derived ones, recording
    /// where it lies so a drag next frame can tell which side it is on.
    ///
    /// Not drawn at rest — the mark on each kept header already says which
    /// side a group is on, and a hairline across the list was one more rule
    /// for the eye to cross. It keeps its place in the layout all the same, so
    /// nothing jumps when a drag starts, and shows as a line only while it is
    /// the target: when letting go would pin a header or hand a tab back.
    ///
    /// With nothing pinned yet it only appears while an auto header is being
    /// carried, and then as a drop zone rather than a hairline: a one-pixel
    /// line at the very top of the list is not something anyone could aim
    /// above. `lit` while letting go would pin the header, or hand a kept tab
    /// back to auto grouping.
    fn sidebar_divider(&self, lit: bool, zone: bool, cx: &Context<Self>) -> AnyElement {
        let bounds = self.sidebar_divider.clone();
        let ink = match (lit, zone) {
            (true, _) => cx.theme().drag_border,
            (false, true) => cx.theme().sidebar_border,
            (false, false) => gpui::transparent_black(),
        };
        let body = match zone {
            true => h_flex()
                .h(px(ROW_HEIGHT))
                .w_full()
                .items_center()
                .justify_center()
                .rounded(crate::ui::rounding::CARD_RADIUS)
                .border_1()
                .border_color(ink)
                .when(lit, |d| d.bg(cx.theme().drag_border.opacity(0.15)))
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(t(L10nKey::SidebarDropToPin))
                .into_any_element(),
            false => div()
                .w_full()
                .h(px(if lit { 2. } else { 1. }))
                .bg(ink)
                .into_any_element(),
        };
        v_flex()
            .id("sidebar-divider")
            .relative()
            .w_full()
            .px_2()
            .map(|d| match zone {
                true => d.pt(px(4.)).pb(px(2.)),
                // The rule takes up the gap between two groups instead of
                // adding one of its own: as a child of the list it would
                // otherwise sit between two `GROUP_GAP`s, and kept groups
                // stood more than twice as far from the rest as groups stand
                // from each other.
                false => d.h(px(GROUP_GAP)).my(px(-GROUP_GAP)).justify_center(),
            })
            .child(
                canvas(move |b, _window, _cx| bounds.set(Some(b)), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .child(body)
            .into_any_element()
    }

    /// The buttons a header shows on hover, laid over its right end: pin for
    /// an auto group, and "+" to open a tab in the group. `None` for
    /// Ungrouped, which has neither.
    ///
    /// Laid over the branch rather than beside it, the way a row's close
    /// button covers its badge, so a header does not give up width it would
    /// only use while the pointer is on it. Acted on at the press, as a row's
    /// diff counts are: the header folds on click and picks itself up on a
    /// drag, and swallowing the press is what keeps both from happening too.
    fn header_actions(
        &self,
        group_ix: usize,
        key: Option<GroupKey>,
        hover: SharedString,
        // The rail's own fill, so the buttons cover what they sit over
        // without a patch of another grey around them.
        backing: gpui::Hsla,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = key?;
        let mut fade = backing;
        fade.a = 0.;
        let muted = cx.theme().muted_foreground;
        // The glyph stays the 12px it was; only the box around it grows to
        // the 24px floor, so the pair looks the same and stops being a 16px
        // target sitting in a 22px line.
        let button = |id: &'static str, glyph: Icon, tip: L10nKey| {
            crate::ui::tab_strip::hit_target(
                Button::new((id, group_ix))
                    .icon(glyph)
                    .ghost()
                    .xsmall()
                    .text_color(muted)
                    .tooltip(t(tip)),
            )
            .when(cfg!(test), |b| {
                b.debug_selector(move || format!("{id}-{group_ix}"))
            })
        };
        let mut buttons = h_flex().items_center().bg(backing);
        if let Some(auto) = key.auto().cloned() {
            buttons = buttons.child(
                button(
                    "sidebar-group-pin",
                    // The mark the group will carry once kept, the size of
                    // the icon beside it so the two buttons line up.
                    Icon::empty().path(PIN_MARK),
                    L10nKey::SidebarPinGroup,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        this.pin_auto_group(auto.clone(), cx);
                    }),
                ),
            );
        }
        if !matches!(key, GroupKey::Auto(AutoKey::SshHost(_))) {
            buttons = buttons.child(
                button(
                    "sidebar-group-add",
                    Icon::empty().path("icons/plus.svg"),
                    L10nKey::SidebarGroupNewTab,
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.new_tab_in_group(key.clone(), window, cx);
                    }),
                ),
            );
        }
        Some(
            h_flex()
                .absolute()
                .right(px(4.))
                // Centred on the heading's line. The targets are a pixel
                // taller than `HEADER_HEIGHT` on each side; laid over the
                // header, they spill into the gap around it rather than
                // making the row itself any taller.
                .top(px((HEADER_HEIGHT - crate::ui::tab_strip::MIN_TARGET) / 2.))
                // Faded, not hidden: an invisible element takes no clicks and
                // drops out of the accessibility tree, and a row's close
                // button is hidden the same way.
                .opacity(0.)
                .group_hover(hover, |s| s.opacity(1.))
                .child(div().w(px(10.)).h(px(crate::ui::tab_strip::MIN_TARGET)).bg(
                    linear_gradient(
                        90.,
                        linear_color_stop(fade, 0.),
                        linear_color_stop(backing, 1.),
                    ),
                ))
                .child(buttons)
                .into_any_element(),
        )
    }

    /// What the sidebar row hid: the full title, the full branch and diff
    /// counts, the working directory, and the remote host the avatar only
    /// dots. `None` when the row showed everything — a card would add noise,
    /// not information. The host is included even for an untruncated row,
    /// because the title strips the `user@host:` prefix the avatar cannot
    /// spell out.
    ///
    /// Every line is decided by comparing what the row rendered against the
    /// string it was elided from. Both come from the row itself: deriving
    /// them here a second time is how a renamed tab ended up with a name the
    /// row shortened and the card refused to expand.
    fn sidebar_info(
        &self,
        tab: &crate::ui::app::Tab,
        window: &mut Window,
        cx: &gpui::App,
        shown: &SidebarRowShown,
    ) -> Option<SidebarInfo> {
        let elided = |pair: &Option<(SharedString, SharedString)>| {
            pair.as_ref()
                .filter(|(shown, full)| shown != full)
                .map(|(_, full)| full.clone())
        };
        let mut info = SidebarInfo {
            title: elided(&shown.title),
            branch: shown
                .branch
                .as_ref()
                .filter(|(shown, full, _, _)| shown != full)
                .map(|(_, full, added, removed)| (full.clone(), *added, *removed)),
            // The cwd only earns a card line when it was rendered *and*
            // elided: a repo row already shows the full path as its title, so
            // repeating the cwd under it would be noise, not information.
            cwd: elided(&shown.cwd),
            host: None,
        };
        // The host is read off the same leaf the title and cwd came from; a
        // split tab whose panes sit on different machines would otherwise
        // name whichever one happens to be first.
        if let Some(target) = tab.pane.focused_or_first(window, cx).and_then(|leaf| {
            leaf.read(cx)
                .remote_context()
                .map(|r| SharedString::from(r.target.clone()))
        }) {
            info.host = Some(target);
        }
        (info.title.is_some() || info.branch.is_some() || info.cwd.is_some() || info.host.is_some())
            .then_some(info)
    }

    /// Where a tab being dragged in the sidebar would land if let go now,
    /// when that is somewhere other than a new place in its own group.
    ///
    /// Over a pinned group it did not come from, into that group; anywhere
    /// below the divider, back to auto grouping — but only for a tab that is
    /// in a pinned group, since one that is not already is auto grouped and
    /// a drag that would change nothing offers nothing, falling back to plain
    /// reordering.
    ///
    /// No auto group is a target. Its membership is decided by its tabs'
    /// cwds, so "put this tab in tty7" is a request the sidebar has no honest
    /// way to honour; the only thing a drop below the divider can mean is
    /// "stop keeping this tab by hand".
    fn sidebar_regroup_target(&self, window: &Window) -> Option<reorder::Regroup> {
        let dragged = crate::ui::reorder::dragged_sidebar_tab(&self.reorder)?;
        let here = self
            .tabs
            .iter()
            .find(|t| t.tree_id.get() == dragged)
            .and_then(|t| t.group.get())
            .filter(|g| self.sidebar_groups.contains(*g));
        let pointer = window.mouse_position();
        if let Some((id, _)) = self
            .sidebar_group_slots
            .borrow()
            .iter()
            .find(|(_, bounds)| bounds.contains(&pointer))
        {
            return (Some(*id) != here).then_some(reorder::Regroup::Into(*id));
        }
        let below = self
            .sidebar_divider
            .get()
            .is_some_and(|d| pointer.y >= d.origin.y);
        (below && here.is_some()).then_some(reorder::Regroup::ToAuto)
    }

    /// The pinned groups there are, in sidebar order, with the name each
    /// header reads — for menus that offer them.
    pub(crate) fn pinned_group_names(&self) -> Vec<(GroupId, String)> {
        let names = pinned_names(&self.sidebar_groups.pinned);
        self.sidebar_groups
            .pinned
            .iter()
            .map(|g| g.id)
            .zip(names)
            .collect()
    }

    /// Change this workspace's groups, and send the change to the machine so
    /// every other window onto the workspace draws it too.
    pub(crate) fn edit_groups(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut WorkspaceGroups),
    ) {
        edit(&mut self.sidebar_groups);
        // Up as one `WorkspaceSetGroups`, queued ahead of any `TabSetGroup`
        // the same edit made — which the save below sends.
        crate::ui::tree_sync::push_groups(cx, self.workspace, self.sidebar_groups.clone());
        self.save_session(cx);
        cx.notify();
    }

    /// Take the workspace's groups as another window, or the machine, has them.
    ///
    /// Every tab's [`EntryWatch`](crate::core::group_key::EntryWatch) starts
    /// over from where it is. A folder that arrives from elsewhere is not one
    /// this window's tabs walked into — and in particular, a window that drew
    /// a frame before its copy of the groups landed saw no folders at all, so
    /// without this every tab sitting in a pinned folder at launch would read
    /// the groups landing as an entry, and a tab dragged out of its folder
    /// group would be pulled back in on every start. The window that pinned
    /// the folder gathers the tabs itself and says so tab by tab.
    pub(crate) fn adopt_sidebar_groups(&mut self, groups: WorkspaceGroups, cx: &mut Context<Self>) {
        if self.sidebar_groups == groups {
            return;
        }
        self.sidebar_groups = groups;
        for tab in &self.tabs {
            tab.folder_watch.borrow_mut().folders_replaced();
        }
        cx.notify();
    }

    /// Put the dragged tab where it was dropped.
    ///
    /// By id rather than index: a drag is several frames long, and a tab
    /// closing anywhere else in that time would shift every index after it.
    pub(crate) fn regroup_tab(
        &mut self,
        tab: tty7_core::core::machine::TabId,
        target: reorder::Regroup,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tabs.iter().position(|t| t.tree_id.get() == tab) else {
            return;
        };
        let group = match target {
            reorder::Regroup::Into(id) => Some(id),
            reorder::Regroup::ToAuto => None,
        };
        self.set_tab_group(index, group, cx);
    }

    /// Put tab `index` in pinned group `group`, or hand it back to auto
    /// grouping when `group` is `None`. A group deleted while a menu named it,
    /// or a drag was over it, takes no tab.
    pub(crate) fn set_tab_group(
        &mut self,
        index: usize,
        group: Option<GroupId>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if group.is_some_and(|id| !self.sidebar_groups.contains(id)) {
            return;
        }
        place_by_hand(tab, group, cx);
        // Carries the move to the daemon as a `TabSetGroup`, so another
        // window on the same workspace sees it too.
        self.save_session(cx);
        cx.notify();
    }

    /// Put tab `index` in group `key`. An auto group's members are decided by
    /// their cwds, so a tab goes into one by pinning the group, as its
    /// header's pin does — the tab joins in the same edit.
    pub(crate) fn move_tab_to(&mut self, index: usize, key: GroupKey, cx: &mut Context<Self>) {
        match key {
            GroupKey::Pinned(id) => self.set_tab_group(index, Some(id), cx),
            GroupKey::Auto(auto) => self.pin_auto_group_with(auto, Some(index), cx),
        }
    }

    /// A name no pinned group is using yet, for a group about to be made.
    ///
    /// The placeholder only has to be unique — the rename box opens on it
    /// selected, so the first keystroke replaces it. Unique still matters:
    /// two headers reading the same name are two groups nobody can tell
    /// apart.
    fn fresh_group_name(&self) -> String {
        let taken: Vec<String> = self
            .pinned_group_names()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        let base = t(L10nKey::SidebarNewGroupName).to_string();
        (1..)
            .map(|n| match n {
                1 => base.clone(),
                n => format!("{base} {n}"),
            })
            .find(|candidate| !taken.contains(candidate))
            .expect("an unbounded range always reaches an untaken name")
    }

    /// Make a new label group, put tab `index` in it, and open its header for
    /// renaming.
    ///
    /// No dialog: the tab is in the group before a character is typed, so
    /// what the name is being given to is on screen while it is chosen.
    pub(crate) fn new_tab_group(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let group = PinnedGroup::label(self.fresh_group_name());
        let id = group.id;
        if let Some(tab) = self.tabs.get(index) {
            place_by_hand(tab, Some(id), cx);
        }
        self.edit_groups(cx, |groups| groups.pinned.push(group));
        self.start_group_rename(id, window, cx);
    }

    /// Make a new, empty label group and open its header for renaming — the
    /// palette's "New Group". It stays on screen empty until a tab is dragged
    /// into it or opened from its header.
    pub(crate) fn new_empty_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let group = PinnedGroup::label(self.fresh_group_name());
        let id = group.id;
        self.edit_groups(cx, |groups| groups.pinned.push(group));
        self.start_group_rename(id, window, cx);
    }

    /// Keep the auto group `key`: pin it, with the tabs in it now.
    ///
    /// A repo group becomes a folder group on the repo's home, so tabs that
    /// walk into the repo later join it too, and it reads the repo's name
    /// until renamed. A host group has no folder on this workspace's machine
    /// to keep, so it becomes a label group named after the host.
    ///
    /// The fold comes along: a group that was shut stays shut, rather than
    /// springing open in its new place.
    pub(crate) fn pin_auto_group(&mut self, key: AutoKey, cx: &mut Context<Self>) {
        self.pin_auto_group_with(key, None, cx);
    }

    /// [`pin_auto_group`](Self::pin_auto_group), taking tab `also` into the
    /// new group in the same edit.
    fn pin_auto_group_with(&mut self, key: AutoKey, also: Option<usize>, cx: &mut Context<Self>) {
        let mut group = match &key {
            AutoKey::Repo(root) => PinnedGroup::folder(root),
            AutoKey::SshHost(host) => PinnedGroup::label(host.clone()),
        };
        group.collapsed = self.sidebar_groups.auto_collapsed.contains(&key);
        // A repo whose folder is already kept — a tab dragged out of that
        // group while still in the repo is drawn under the repo again — joins
        // the kept group rather than making a second: two groups keeping one
        // folder split its tabs between them by nothing but list order.
        let kept = group.folder.as_deref().and_then(|folder| {
            self.sidebar_groups
                .pinned
                .iter()
                .find(|g| g.folder.as_deref() == Some(folder))
                .map(|g| g.id)
        });
        let id = kept.unwrap_or(group.id);
        let wanted = Some(GroupKey::Auto(key.clone()));
        for (i, (tab, place)) in self
            .tabs
            .iter()
            .zip(self.sidebar_group_keys(cx))
            .enumerate()
        {
            if place == wanted {
                tab.group.set(Some(id));
            } else if also == Some(i) {
                place_by_hand(tab, Some(id), cx);
            }
        }
        self.edit_groups(cx, |groups| {
            groups.auto_collapsed.retain(|k| *k != key);
            if kept.is_none() {
                groups.pinned.push(group);
            }
        });
    }

    /// Pin `folder` as a group of its own — a folder dropped from Finder, or
    /// "Pin as Group" in the file tree. Pinning one that is already pinned
    /// does nothing: two groups keeping one folder would split its tabs
    /// between them by nothing but list order.
    ///
    /// Tabs already sitting in the folder are gathered in on the next frame,
    /// the way a tab walking in would be: the folder is new, so each of them
    /// has just "entered" it as far as [`EntryWatch`](crate::core::group_key::EntryWatch) can tell.
    pub(crate) fn pin_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) -> GroupId {
        let spelled = folder.to_string_lossy();
        if let Some(kept) = self
            .sidebar_groups
            .pinned
            .iter()
            .find(|g| g.folder.as_deref() == Some(&*spelled))
        {
            return kept.id;
        }
        let group = PinnedGroup::folder(&folder);
        let id = group.id;
        self.edit_groups(cx, |groups| groups.pinned.push(group));
        id
    }

    /// The palette's "Open Folder as Group…": pick a folder on this computer,
    /// pin it, and open a tab in it — "open" is the promise, and an empty group
    /// with nothing in it would not keep it.
    pub(crate) fn open_folder_as_group(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = own_window::update(&this, cx, |this, window, cx| {
                    let id = this.pin_folder(path, cx);
                    this.new_tab_in_group(GroupKey::Pinned(id), window, cx);
                });
            }
        })
        .detach();
    }

    /// Folders dropped on the sidebar from Finder or Explorer, pinned as
    /// groups. Anything that is not a directory is let fall: a file names no
    /// group, and guessing its parent would pin something nobody pointed at.
    ///
    /// Only on a workspace on this computer. A dropped path is this
    /// machine's, and a folder group keeps a directory on the workspace's
    /// host — on a remote one the same spelling names something else, or
    /// nothing at all.
    pub(crate) fn pin_dropped_folders(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if crate::core::session::WorkspaceStore::all(cx)
            .get(self.workspace)
            .is_some_and(|w| w.is_remote())
        {
            return;
        }
        for path in paths.iter().filter(|p| p.is_dir()) {
            self.pin_folder(path.clone(), cx);
        }
    }

    /// Delete pinned group `id`. Its tabs are not closed — they go back to
    /// auto grouping, which is where a tab nobody filed by hand belongs.
    ///
    /// Unpinning a folder group is the same act: the group stops being kept,
    /// and its tabs fall back to the auto groups their cwds resolve to.
    pub(crate) fn delete_group(&mut self, id: GroupId, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if tab.group.get() == Some(id) {
                place_by_hand(tab, None, cx);
            }
        }
        if self.group_rename.as_ref().is_some_and(|r| r.group == id) {
            self.group_rename = None;
        }
        self.edit_groups(cx, |groups| groups.pinned.retain(|g| g.id != id));
    }

    /// Point pinned group `id` at `folder`, or make it a label group when
    /// `folder` is `None`.
    ///
    /// A folder group nobody renamed reads its folder's name, and would read
    /// nothing once the folder is gone — so clearing the folder keeps the
    /// name it was showing.
    pub(crate) fn set_group_folder(
        &mut self,
        id: GroupId,
        folder: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let shown = self
            .pinned_group_names()
            .into_iter()
            .find(|(g, _)| *g == id)
            .map(|(_, n)| n);
        self.edit_groups(cx, |groups| {
            let Some(group) = groups.get_mut(id) else {
                return;
            };
            if folder.is_none() && group.given_name().is_none() {
                group.name = shown;
            }
            group.folder = folder.map(|f| f.to_string_lossy().into_owned());
        });
    }

    /// Ask for a folder for pinned group `id` with the system picker. Only
    /// for a workspace on this machine: the picker browses this computer, and
    /// a path picked here means nothing to a remote one.
    pub(crate) fn pick_group_folder(&mut self, id: GroupId, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.set_group_folder(id, Some(path), cx));
            }
        })
        .detach();
    }

    /// The directory the active tab is working in, on the workspace's host —
    /// what "Use Current Tab's Folder" pins a group to.
    pub(crate) fn active_tab_folder(&self, window: &Window, cx: &gpui::App) -> Option<PathBuf> {
        let leaf = self
            .tabs
            .get(self.active)?
            .pane
            .focused_or_first(window, cx)?;
        leaf.read(cx).effective_host_cwd()
    }

    /// Open a tab in the group drawn under `key` — a header's "+" and its
    /// menu's "New Tab".
    ///
    /// A folder group opens in its folder, a repo group in its repo; a label
    /// group has no directory of its own and opens where ⌘T would. The tab
    /// joins a pinned group outright rather than waiting for its cwd to walk
    /// in: a label group has nothing to walk into, and "new tab here" should
    /// not depend on a probe.
    pub(crate) fn new_tab_in_group(
        &mut self,
        key: GroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.tabs.len();
        let folder = match &key {
            GroupKey::Pinned(id) => self
                .sidebar_groups
                .get(*id)
                .and_then(|g| g.folder_path().map(Path::to_path_buf)),
            GroupKey::Auto(AutoKey::Repo(root)) => Some(root.clone()),
            GroupKey::Auto(AutoKey::SshHost(_)) => None,
        };
        match folder {
            Some(folder) => self.new_tab_at(folder, window, cx),
            None => self.new_tab(window, cx),
        }
        if self.tabs.len() == before {
            return;
        }
        if let GroupKey::Pinned(id) = key
            && let Some(tab) = self.tabs.get(self.active)
        {
            tab.group.set(Some(id));
            self.save_session(cx);
        }
    }

    pub(crate) fn listed_tabs(&self) -> reorder::Listed {
        reorder::Listed::Tabs(self.tabs.iter().map(|t| t.tree_id.get()).collect())
    }

    pub(crate) fn listed_groups(&self) -> reorder::Listed {
        reorder::Listed::PinnedGroups(self.sidebar_groups.pinned.iter().map(|g| g.id).collect())
    }

    /// Put the pinned groups in `order` — indices into the list as it stands.
    pub(crate) fn apply_pinned_order(&mut self, order: &[usize], cx: &mut Context<Self>) {
        let pinned = &self.sidebar_groups.pinned;
        if order.len() != pinned.len() || order.iter().enumerate().all(|(i, &o)| i == o) {
            return;
        }
        let reordered: Vec<PinnedGroup> = order
            .iter()
            .filter_map(|&i| pinned.get(i).cloned())
            .collect();
        if reordered.len() != pinned.len() {
            return;
        }
        self.edit_groups(cx, |groups| groups.pinned = reordered);
    }

    /// Open the header of pinned group `id` for renaming.
    pub(crate) fn start_group_rename(
        &mut self,
        id: GroupId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .pinned_group_names()
            .into_iter()
            .find(|(g, _)| *g == id)
            .map(|(_, n)| n)
        else {
            return;
        };
        let input = Self::rename_box(current, window, cx);
        let subs = vec![own_window::subscribe(
            &input,
            cx,
            |this, _input, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_group_rename(window, cx)
                }
                _ => {}
            },
        )];
        self.group_rename = Some(crate::ui::app::GroupRename {
            group: id,
            input,
            _subs: subs,
        });
        cx.notify();
    }

    /// Write the typed name onto the group being renamed.
    pub(crate) fn commit_group_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.group_rename.take() else {
            return;
        };
        let value = rename.input.read(cx).value().trim().to_string();
        self.edit_groups(cx, |groups| {
            let Some(group) = groups.get_mut(rename.group) else {
                return;
            };
            match (value.is_empty(), group.folder.is_some()) {
                // A folder group handed a blank name goes back to reading
                // its folder's — which is how a rename is undone.
                (true, true) => group.name = None,
                // A label group has nothing to fall back on: a blank name
                // would draw an unlabelled header, so it keeps the one it had.
                (true, false) => {}
                (false, _) => group.name = Some(value),
            }
        });
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Fold the group drawn under `key` (`None`: Ungrouped), or unfold it if
    /// it is already shut. Stored with the workspace: a group folded away is a
    /// statement about work you are done with for now, and every window onto
    /// the workspace — and the next launch — should still show it shut.
    pub(crate) fn toggle_sidebar_group(&mut self, key: Option<&GroupKey>, cx: &mut Context<Self>) {
        self.edit_groups(cx, |groups| groups.toggle_folded(key));
    }

    /// Fold or unfold the virtual-session subtree under a parent tab or row.
    pub(crate) fn toggle_virtual_row_collapsed(
        &mut self,
        key: VirtualCollapseKey,
        cx: &mut Context<Self>,
    ) {
        let mut collapsed = self.sidebar_virtual_collapsed.borrow_mut();
        if !collapsed.insert(key) {
            collapsed.remove(&key);
        }
        drop(collapsed);
        cx.notify();
    }

    fn virtual_collapse_button(
        &self,
        id: impl Into<gpui::ElementId>,
        selector: SharedString,
        collapsed: bool,
        key: VirtualCollapseKey,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(id)
            .debug_selector(move || selector.to_string())
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.))
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().muted))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _window, cx| {
                cx.stop_propagation();
                this.toggle_virtual_row_collapsed(key, cx);
            }))
            .child(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(px(10.)),
            )
            .into_any_element()
    }

    fn parent_tab_virtual_badge(
        &self,
        index: usize,
        badge: TabVirtualBadge,
        waiting_target: Option<AgentSessionId>,
        collapse: Option<(bool, VirtualCollapseKey)>,
        selected: bool,
        reserve_close: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted;
        let foreground = cx.theme().foreground;
        let muted_foreground = cx.theme().muted_foreground;
        let text = if badge.count > 9 {
            "9+".to_string()
        } else {
            badge.count.to_string()
        };
        let mut count = div()
            .id(("sidebar-agent-badge", index))
            .debug_selector(move || {
                if badge.waiting {
                    format!("sidebar-agent-waiting-badge-{index}")
                } else {
                    format!("sidebar-agent-count-badge-{index}")
                }
            })
            .flex_shrink_0()
            .h(px(17.))
            .min_w(px(12.))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(9.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if selected {
                foreground
            } else {
                muted_foreground
            })
            .child(text);
        if badge.waiting
            && let Some(target) = waiting_target
        {
            count = count
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _window, cx| {
                    cx.stop_propagation();
                    let _ = this.select_agent_session(target, cx);
                }));
        }
        let mut pill = h_flex()
            .flex_shrink_0()
            .h(px(17.))
            .rounded_full()
            .bg(muted)
            .items_center()
            .gap(px(1.))
            .pl(px(2.))
            .pr(px(5.));
        if let Some((collapsed, key)) = collapse {
            pill = pill.child(
                div()
                    .id(("sidebar-agent-toggle", index))
                    .debug_selector(move || format!("sidebar-agent-toggle-{index}"))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(14.))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|s| s.bg(cx.theme().muted_foreground.opacity(0.12)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        cx.stop_propagation();
                        this.toggle_virtual_row_collapsed(key, cx);
                    }))
                    .child(
                        Icon::new(if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(px(9.)),
                    ),
            );
        }
        if badge.count > 0 {
            pill = pill.child(count);
        }
        if reserve_close {
            // Without a status dot after it, this pill is the last child of
            // the row. Keep it left of the hover close button's hit box.
            pill = pill.mr(px(crate::ui::tab_strip::MIN_TARGET + 12.));
        }
        pill.into_any_element()
    }

    fn virtual_session_status_dot(
        &self,
        status: VirtualSessionStatus,
        surface: gpui::Hsla,
        cx: &gpui::App,
    ) -> AnyElement {
        let _ = cx;
        let ink: gpui::Hsla = gpui::rgb(status.dot_rgb()).into();
        let faded = status == VirtualSessionStatus::Running && !self.working_dot_on;
        let fill = if faded {
            surface.blend(ink.opacity(0.4))
        } else {
            ink
        };
        let hollow = status.hollow();
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .min_w(px(row_metrics::STATUS))
            .child(
                div()
                    .size(px(ROW_STATUS_DOT))
                    .rounded_full()
                    .when(!hollow, |d| d.bg(fill))
                    .when(hollow, |d| d.border_1().border_color(fill)),
            )
            .into_any_element()
    }

    /// The standing bots of the workspace's machine, above all else: they are
    /// few, and one that has a question is not to be scrolled for. `None` with
    /// nothing to show.
    fn bot_group(&self, query: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let now_ms = crate::ui::bots::now_ms();
        let rows: Vec<AnyElement> = self
            .bots_here(cx)
            .iter()
            .filter_map(|bot| {
                let line = bot.line(now_ms);
                bot.matches(query, &line.text)
                    .then(|| self.bot_row(bot, line, cx))
            })
            .collect();
        if rows.is_empty() {
            return None;
        }
        let group = v_flex()
            .id("sidebar-bots")
            .debug_selector(|| "sidebar-bots".into())
            .w_full()
            .flex_shrink_0()
            .gap(px(ROW_GAP))
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .px_2()
                    .h(px(HEADER_HEIGHT))
                    .text_size(rems(META_REM))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().muted_foreground)
                    .child(t(L10nKey::BotsHeading)),
            )
            .children(rows);
        Some(group.into_any_element())
    }

    fn bot_row(&self, bot: &ShownBot, line: BotLine, cx: &mut Context<Self>) -> AnyElement {
        let it = bot.it;
        let sf = cx.global::<crate::ui::presets::Surfaces>().rail;
        let is_selected = self.main_selection == MainSelection::Bot(it);
        let muted = cx.theme().muted_foreground;
        let name = bot.name().to_string();
        let selector = format!("sidebar-bot-{}", bot.id);
        let mark = match line.open {
            0 => line.unread.then(|| {
                div()
                    .size(px(ROW_STATUS_DOT))
                    .rounded_full()
                    .bg(cx.theme().info)
                    .into_any_element()
            }),
            open => Some(
                div()
                    .h(px(15.))
                    .min_w(px(15.))
                    .px(px(4.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(line.tone.ink(muted, cx).opacity(0.18))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(line.tone.ink(muted, cx))
                    .child(match open {
                        ..=9 => open.to_string(),
                        _ => "9+".to_string(),
                    })
                    .into_any_element(),
            ),
        };
        h_flex()
            .id(SharedString::from(format!("sidebar-bot-{}", it.index())))
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Button)
            .aria_label(SharedString::from(format!("{name} — {}", line.text)))
            .aria_selected(is_selected)
            .cursor_pointer()
            .w_full()
            .h(px(ROW_HEIGHT_TWO_LINE))
            .flex_shrink_0()
            .items_center()
            .gap(px(row_metrics::GAP))
            .px(px(row_metrics::ROW_PAD))
            .rounded(crate::ui::rounding::ROW_RADIUS)
            .when(is_selected, |s| {
                s.bg(gpui::rgb(sf.selected))
                    .text_color(gpui::rgb(sf.text_selected))
            })
            .when(!is_selected, |s| {
                s.text_color(gpui::rgb(sf.text_resting))
                    .hover(|s| s.bg(gpui::rgb(sf.hover)))
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.select_bot(it, window, cx);
            }))
            .child(crate::ui::bot_page::bot_avatar(
                &name,
                row_metrics::AVATAR,
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_sm()
                            .when(is_selected, |d| d.font_weight(FontWeight::MEDIUM))
                            .child(name),
                    )
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(rems(META_REM))
                            .text_color(line.tone.ink(muted, cx))
                            .font_features(tabular())
                            .child(line.text),
                    ),
            )
            .children(mark.map(|mark| {
                div()
                    .flex_shrink_0()
                    .min_w(px(row_metrics::STATUS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(mark)
            }))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn virtual_session_row(
        &self,
        summary: &AgentSessionSummary,
        depth: usize,
        has_children: bool,
        collapsed: bool,
        badge: Option<TabVirtualBadge>,
        availability: AgentSessionLogAvailability,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = summary.id;
        let sf = cx.global::<crate::ui::presets::Surfaces>().rail;
        let is_selected = self.main_selection == MainSelection::AgentSession(id);
        let ended = virtual_session_dimmed(summary);
        let status = virtual_session_status(summary);
        let avatar_agent = virtual_session_agent(summary);
        let avatar_status = if ended { None } else { Some(summary.status) };
        let title = clip_single_line(&summary.title, 120);
        let elapsed = virtual_session_elapsed_text(summary, now_ms);
        let waiting = virtual_session_is_waiting(summary);
        let selector = virtual_row_selector(summary);
        let aria = SharedString::from(format!(
            "{} {} — {}",
            summary.agent,
            title,
            virtual_session_status_label(status)
        ));
        let row_surface: gpui::Hsla = if is_selected {
            gpui::rgb(sf.selected).into()
        } else {
            gpui::rgb(sf.base).into()
        };
        // Standalone rows align with tab rows; each nested level indents the
        // whole row (its hover/selected background included) by 16px.
        let indent = depth as f32 * 16.;
        let menu_summary = summary.clone();
        let menu_app = cx.entity().downgrade();
        let key = VirtualCollapseKey::Session(id);

        let title_line = h_flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1p5()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .when(is_selected, |d| d.font_weight(FontWeight::MEDIUM))
                    .child(title),
            )
            .when(waiting, |line| {
                line.child(
                    div()
                        .id(SharedString::from(format!("agent-session-waiting-{id}")))
                        .debug_selector(move || format!("agent-session-waiting-{id}"))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().muted_foreground)
                        .child(t(L10nKey::AgentSessionWaiting)),
                )
            })
            .when_some(badge.filter(|b| b.count > 0), |line, b| {
                line.child(self.parent_tab_virtual_badge(
                    usize::MAX,
                    b,
                    Some(id),
                    None,
                    is_selected,
                    false,
                    cx,
                ))
            })
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(META_REM * 16.))
                    .text_color(cx.theme().muted_foreground)
                    .font_features(tabular())
                    .child(elapsed),
            );

        let row = h_flex()
            .id(SharedString::from(format!("agent-session-row-{id}")))
            .debug_selector(move || selector.clone())
            .role(gpui::Role::Button)
            .aria_label(aria)
            .aria_selected(is_selected)
            .cursor_pointer()
            .w_full()
            .h(px(ROW_HEIGHT))
            .flex_shrink_0()
            .items_center()
            .gap(px(row_metrics::GAP))
            .px(px(8.))
            .rounded(crate::ui::rounding::ROW_RADIUS)
            .when(is_selected, |s| {
                s.bg(gpui::rgb(sf.selected))
                    .text_color(gpui::rgb(sf.text_selected))
            })
            .when(!is_selected, |s| {
                s.text_color(gpui::rgb(sf.text_resting))
                    .hover(|s| s.bg(gpui::rgb(sf.hover)))
            })
            .when(ended, |s| s.opacity(0.55))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _window, cx| {
                cx.stop_propagation();
                let _ = this.select_agent_session(id, cx);
            }))
            .child(self.tab_avatar_plain(
                SharedString::from(format!("agent-session-avatar-{id}")),
                avatar_agent,
                avatar_status,
                None,
                row_metrics::AVATAR,
                cx,
            ))
            .child(title_line)
            .when(has_children, |row| {
                row.child(self.virtual_collapse_button(
                    SharedString::from(format!("agent-session-toggle-{id}")),
                    SharedString::from(format!("agent-session-toggle-{id}")),
                    collapsed,
                    key,
                    cx,
                ))
            })
            .child(self.virtual_session_status_dot(status, row_surface, cx));

        let row = row.context_menu(move |menu, _window, cx| {
            virtual_session_context_menu(menu, menu_summary.clone(), availability, &menu_app, cx)
        });
        div()
            .w_full()
            .when(indent > 0., |d| d.pl(px(indent)))
            .child(row)
            .into_any_element()
    }

    /// Rule 2: a tab whose cwd walks into a pinned folder joins that group,
    /// and one whose cwd walks out of its group's folder leaves it.
    ///
    /// Run once per frame, before anything asks where a tab is drawn. Every
    /// tab's [`EntryWatch`](crate::core::group_key::EntryWatch) is fed whether or not the tab is in a pinned group
    /// — that is what lets a tab dragged out of a folder group while it is
    /// still inside the folder stay out: the watch already knows it is
    /// inside, so staying there is no entry. A tab put in its group by hand,
    /// or never seen in its group's folder, is left where it is.
    ///
    /// A tab is only looked at once its repo probe has answered. Before that
    /// the question "is it inside" has half an answer — the cwd without the
    /// repo home a worktree is matched by — and recording that half as where
    /// the tab *was* would read the other half landing a frame later as an
    /// entry, pulling every restored worktree tab into its group at launch.
    ///
    /// SSH panes are never looked at: their cwd is on another machine, and a
    /// folder pinned in this workspace names a directory on this one.
    ///
    /// Also where a tab's auto-group hint is refreshed from the live answer
    /// and, when that answer moved, sent up with the tab — so the next launch
    /// draws the tab where it last was instead of in Ungrouped.
    pub(crate) fn settle_sidebar_groups(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for tab in &self.tabs {
            let before = tab.auto_group.borrow().clone();
            changed |= self.tab_auto_group(tab, cx) != before;
        }
        let Some(cache) = cx.try_global::<GitStatusCache>() else {
            if changed {
                self.save_session(cx);
            }
            return;
        };
        let mut moved = changed;
        for tab in &self.tabs {
            let Some(leaf) = tab.pane.first_leaf() else {
                continue;
            };
            let Some(view) = leaf.terminal() else {
                continue;
            };
            let view = view.read(cx);
            if view.remote_context().is_some() {
                continue;
            }
            let Some(cwd) = view.git_status_cwd() else {
                continue;
            };
            let Some(home) = cache.known_repo_for(view.host_id(), cwd) else {
                continue;
            };
            let kept = tab.group.get().filter(|g| self.sidebar_groups.contains(*g));
            let next = tab.folder_watch.borrow_mut().follow(
                &self.sidebar_groups.pinned,
                kept,
                kept.is_some_and(|group| was_placed_by_hand(tab, group, cx)),
                cwd,
                home.as_deref(),
            );
            if next != kept {
                tab.group.set(next);
                moved = true;
            }
        }
        if moved {
            self.save_session(cx);
        }
    }

    /// The auto group tab `tab` resolves to (rule 3): the host for an SSH
    /// pane, otherwise the repo its cwd is in, otherwise none (Ungrouped).
    ///
    /// Remembered on the tab, and the memory is what answers while there is
    /// nothing to go on — a probe in flight, or a pane (a WSL one, say) whose
    /// paths no probe reaches — so a tab does not bounce through Ungrouped
    /// between one answer and the next.
    fn tab_auto_group(&self, tab: &Tab, cx: &gpui::App) -> Option<AutoKey> {
        let resolved = tab.pane.first_leaf().and_then(|leaf| {
            let view = leaf.terminal()?.read(cx);
            let host = ssh_host(view.remote_context().as_ref());
            let known = view.git_status_cwd().and_then(|cwd| {
                cx.try_global::<GitStatusCache>()?
                    .known_repo_for(view.host_id(), cwd)
            });
            auto_key(host.as_deref(), known)
        });
        if let Some(key) = resolved {
            *tab.auto_group.borrow_mut() = key;
        }
        tab.auto_group.borrow().clone()
    }

    /// Where each tab is drawn, in `self.tabs` order: its pinned group, its
    /// auto group, or `None` for Ungrouped (or for the flat list below the
    /// pinned groups, with auto grouping off).
    pub(crate) fn sidebar_group_keys(&self, cx: &gpui::App) -> Vec<Option<GroupKey>> {
        let auto_grouping = cx.global::<Config>().sidebar_auto_grouping;
        self.tabs
            .iter()
            .map(|tab| {
                // Resolved even with auto grouping off, so the remembered
                // answer is warm the moment it is turned back on.
                let auto = self.tab_auto_group(tab, cx);
                place(tab.group.get(), &self.sidebar_groups, auto_grouping, auto)
            })
            .collect()
    }

    pub(crate) fn visual_tab_order(&self, cx: &gpui::App) -> Vec<usize> {
        if cx.global::<Config>().tab_bar_position != crate::core::config::TabBarPosition::Left {
            return (0..self.tabs.len()).collect();
        }
        let keys = self.sidebar_group_keys(cx);
        sidebar_sections(&keys, &self.sidebar_groups)
            .into_iter()
            .flat_map(|s| s.tabs)
            .collect()
    }

    /// The tabs drawn in the same run as `index`, in `self.tabs` order: its
    /// sidebar section on a left tab bar, every tab on a top one. Empty when
    /// no run holds `index`.
    pub(crate) fn tab_run(&self, index: usize, cx: &gpui::App) -> Vec<usize> {
        if cx.global::<Config>().tab_bar_position != crate::core::config::TabBarPosition::Left {
            return (0..self.tabs.len()).collect();
        }
        let keys = self.sidebar_group_keys(cx);
        sidebar_sections(&keys, &self.sidebar_groups)
            .into_iter()
            .map(|s| s.tabs)
            .find(|tabs| tabs.contains(&index))
            .unwrap_or_default()
    }

    pub(crate) fn activate_visual(
        &mut self,
        n: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(&i) = self.visual_tab_order(cx).get(n) {
            self.activate(i, window, cx);
        }
    }

    /// Where a tab about to be spawned in `cwd` goes.
    ///
    /// A tab spawned from one kept in a pinned group joins it, before the cwd
    /// is consulted at all — the cwd says nothing about a group the user
    /// stated by hand. Every caller here spawns from the active tab (the ones
    /// that start from a named tab activate it first), so that is the one to
    /// inherit from. Without this, ⌘T inside a folded group would draw
    /// nothing but the header's count going up by one.
    ///
    /// Otherwise a cwd inside a pinned folder joins that folder's group, and
    /// the auto group is seeded from the repo cache when its probe for that
    /// directory has already landed. A tab's auto group otherwise starts
    /// empty and only fills in once its shell has reported a cwd, which parks
    /// every new tab in Ungrouped at the bottom of the sidebar until then; a
    /// tab spawned from one already in a repo inherits a warm cache, so this
    /// lands it in its group on the first frame.
    pub(crate) fn spawn_group(&self, cwd: Option<&Path>, cx: &gpui::App) -> SpawnPlace {
        let kept = self
            .tabs
            .get(self.active)
            .and_then(|t| t.group.get())
            .filter(|g| self.sidebar_groups.contains(*g));
        let known = cwd.and_then(|cwd| {
            let host = self
                .window_workspace(cx)
                .as_ref()
                .map_or(crate::ui::host_ops::HostId::LOCAL, |ws| ws.target.host_id());
            cx.try_global::<GitStatusCache>()?.known_repo_for(host, cwd)
        });
        let entered = cwd.and_then(|cwd| {
            let home = known.clone().flatten();
            self.sidebar_groups.folder_for(Some(cwd), home.as_deref())
        });
        SpawnPlace {
            group: kept.or(entered),
            auto: auto_key(None, known),
        }
    }
}

/// A header that can be picked up, and which of the two orders it belongs to.
#[derive(Clone, Copy)]
enum HeaderSlot {
    /// Slot `n` among the pinned headers, above the divider.
    Pinned(usize),
    /// Slot `n` among the auto headers, below it.
    Auto(usize),
}

/// Stable test selector for a rendered virtual-session row, including whether
/// it is dimmed as ended/lost.
pub(crate) fn virtual_row_selector(summary: &AgentSessionSummary) -> String {
    format!(
        "agent-session-row-{}-{}",
        summary.id,
        if virtual_session_dimmed(summary) {
            "ended"
        } else {
            "active"
        }
    )
}

fn virtual_session_context_menu(
    menu: gpui_component::menu::PopupMenu,
    summary: AgentSessionSummary,
    availability: AgentSessionLogAvailability,
    app: &gpui::WeakEntity<Tty7App>,
    _cx: &gpui::App,
) -> gpui_component::menu::PopupMenu {
    let dismiss = virtual_dismiss_state(&summary, availability);
    let dismiss_label = match dismiss {
        VirtualDismissState::Enabled => L10nKey::Dismiss,
        VirtualDismissState::Active => L10nKey::AgentSessionDismissActive,
        VirtualDismissState::Offline => L10nKey::AgentSessionDismissOffline,
        VirtualDismissState::Unsupported => L10nKey::AgentSessionDismissUnsupported,
    };
    let copy_id = summary.id.to_string();
    let app = app.clone();
    let id = summary.id;
    menu.min_w(px(200.))
        .item(
            PopupMenuItem::new(t(L10nKey::AppMenuCopySessionId)).on_click(move |_, _window, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_id.clone()));
            }),
        )
        .separator()
        .item(
            PopupMenuItem::new(t(dismiss_label))
                .disabled(dismiss != VirtualDismissState::Enabled)
                .on_click(move |_, _window, cx| {
                    let _ = app.update(cx, |this, cx| this.dismiss_agent_session(id, cx));
                }),
        )
}

/// One item of a group header's menu, acting on the app when it is chosen.
fn menu_item(
    label: L10nKey,
    app: &gpui::WeakEntity<Tty7App>,
    act: impl Fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>) + 'static,
) -> PopupMenuItem {
    let app = app.clone();
    PopupMenuItem::new(t(label)).on_click(move |_, window, cx| {
        let _ = app.update(cx, |this, cx| act(this, window, cx));
    })
}

/// A pinned group's header menu. Everything about a kept group is the
/// user's to change: its name, the folder it keeps, and whether it is kept at
/// all. Deleting closes nothing — its tabs go back to auto grouping.
///
/// "Set Folder…" asks the system picker, which browses this computer, so it
/// is only offered for a workspace on it; "Use Current Tab's Folder" works
/// anywhere, since the tab's cwd is on the workspace's own host.
fn pinned_header_menu(
    menu: gpui_component::menu::PopupMenu,
    id: GroupId,
    has_folder: bool,
    local: bool,
    app: &gpui::WeakEntity<Tty7App>,
    window: &Window,
    cx: &gpui::App,
) -> gpui_component::menu::PopupMenu {
    let current = app
        .upgrade()
        .and_then(|a| a.read(cx).active_tab_folder(window, cx));
    let mut menu = menu.min_w(px(200.)).item(menu_item(
        L10nKey::SidebarRenameGroup,
        app,
        move |this, w, cx| this.start_group_rename(id, w, cx),
    ));
    if local {
        menu = menu.item(menu_item(
            L10nKey::SidebarSetGroupFolder,
            app,
            move |this, _, cx| this.pick_group_folder(id, cx),
        ));
    }
    menu = menu.item(
        menu_item(
            L10nKey::SidebarUseCurrentTabFolder,
            app,
            move |this, w, cx| {
                if let Some(folder) = this.active_tab_folder(w, cx) {
                    this.set_group_folder(id, Some(folder), cx);
                }
            },
        )
        .disabled(current.is_none()),
    );
    if has_folder {
        menu = menu.item(menu_item(
            L10nKey::SidebarClearGroupFolder,
            app,
            move |this, _, cx| this.set_group_folder(id, None, cx),
        ));
    }
    menu = menu
        .separator()
        .item(menu_item(
            L10nKey::SidebarGroupNewTab,
            app,
            move |this, w, cx| this.new_tab_in_group(GroupKey::Pinned(id), w, cx),
        ))
        .separator();
    if has_folder {
        menu = menu.item(menu_item(
            L10nKey::SidebarUnpinGroup,
            app,
            move |this, _, cx| this.delete_group(id, cx),
        ));
    }
    menu.item(menu_item(
        L10nKey::SidebarDeleteGroup,
        app,
        move |this, _, cx| this.delete_group(id, cx),
    ))
}

/// An auto group's header menu: pin it, or open a tab in it. Nothing else —
/// an auto group is derived, so there is nothing about it to edit until it
/// is pinned, and pinning is always an explicit act.
fn auto_header_menu(
    menu: gpui_component::menu::PopupMenu,
    key: AutoKey,
    app: &gpui::WeakEntity<Tty7App>,
) -> gpui_component::menu::PopupMenu {
    let pin = key.clone();
    let mut menu = menu.min_w(px(200.)).item(menu_item(
        L10nKey::SidebarPinGroup,
        app,
        move |this, _, cx| this.pin_auto_group(pin.clone(), cx),
    ));
    // A host group has no directory to open a tab in, and no way to open a
    // shell on the host that would not guess at how the others got there.
    if let AutoKey::Repo(_) = &key {
        menu = menu.item(menu_item(
            L10nKey::SidebarGroupNewTab,
            app,
            move |this, w, cx| this.new_tab_in_group(GroupKey::Auto(key.clone()), w, cx),
        ));
    }
    menu
}

/// The tabs that someone put in the pinned group they are in, rather than
/// their directories, and which group that was. They do not leave it by where
/// they go.
///
/// Kept for as long as the app runs and by tab, so that it outlives the window's
/// own list of tabs, which is built anew when the window comes back to a
/// workspace or its machine does. The machine is not told: after a restart, a
/// tab sitting in its group's folder is one of the folder's own.
#[derive(Default)]
struct PlacedByHand(std::collections::HashMap<tty7_core::core::machine::TabId, GroupId>);

impl gpui::Global for PlacedByHand {}

/// Put `tab` in pinned group `group` on someone's say, or take it out of the
/// one it is in. Saying what is already so — a row dropped back in its own
/// group — says nothing new.
fn place_by_hand(tab: &Tab, group: Option<GroupId>, cx: &mut gpui::App) {
    if tab.group.replace(group) == group {
        return;
    }
    let placed = &mut cx.default_global::<PlacedByHand>().0;
    match group {
        Some(group) => placed.insert(tab.tree_id.get(), group),
        None => placed.remove(&tab.tree_id.get()),
    };
}

/// `tab` was closed and is open again. The machine can give it back under the
/// id it had, but it is a new tab, as one that comes back under another is.
pub(crate) fn forget_placed_by_hand(tab: &Tab, cx: &mut gpui::App) {
    cx.default_global::<PlacedByHand>()
        .0
        .remove(&tab.tree_id.get());
}

pub(crate) fn was_placed_by_hand(tab: &Tab, group: GroupId, cx: &gpui::App) -> bool {
    cx.try_global::<PlacedByHand>()
        .is_some_and(|placed| placed.0.get(&tab.tree_id.get()) == Some(&group))
}

/// Where a tab about to be spawned goes, worked out before it exists — see
/// [`Tty7App::spawn_group`].
pub(crate) struct SpawnPlace {
    group: Option<GroupId>,
    auto: Option<Option<AutoKey>>,
}

impl SpawnPlace {
    /// Seed the auto group with SSH host `host`, for a tab dialling a machine
    /// whose pane has not reported its remote context yet.
    pub(crate) fn on_host(mut self, host: Option<String>) -> Self {
        if let Some(auto) = auto_key(host.as_deref(), None) {
            self.auto = Some(auto);
        }
        self
    }

    /// Put `tab` where this says.
    pub(crate) fn seat(&self, tab: &Tab) {
        if let Some(id) = self.group {
            tab.group.set(Some(id));
        }
        if let Some(auto) = &self.auto {
            *tab.auto_group.borrow_mut() = auto.clone();
        }
    }
}

/// The host an SSH pane is on, when it is one.
///
/// A native SSH pane and a shell that has ssh'd onward from a local prompt
/// are grouped alike, by the target they name: in neither case does a `Host`
/// of ours reach the far side, so neither has a repo to probe — the first
/// reports a remote cwd that names nothing here, the second only the local
/// directory the `ssh` was typed in, which says nothing about where its shell
/// now is. The host is the one thing about either that is certain. A WSL pane
/// is not an SSH one: its distro is on this machine, and it keeps the group it
/// had.
fn ssh_host(remote: Option<&crate::daemon::protocol::RemoteContext>) -> Option<String> {
    use crate::daemon::protocol::RemoteKind;
    remote
        .filter(|r| matches!(r.kind, RemoteKind::Ssh | RemoteKind::NativeSsh))
        .map(|r| r.target.clone())
}

#[derive(Debug, PartialEq)]
struct Section {
    key: Option<GroupKey>,
    name: Option<String>,
    tabs: Vec<usize>,
}

impl Section {
    fn pinned(&self) -> Option<GroupId> {
        self.key.as_ref().and_then(GroupKey::pinned)
    }
}

/// How far to move the sidebar's scroll offset so a newly active row shows.
/// A row with any part in view stays put — clicking a row must not move the
/// list under the pointer; one out of view comes in at the nearest edge.
/// `lead` is what sits on top of the row and belongs with it — its group's
/// header, for the first row — so a row coming in from above brings the
/// name of the group it is in, not just itself.
fn reveal_shift(row: (Pixels, Pixels), lead: Pixels, view: (Pixels, Pixels)) -> Pixels {
    let ((top, bottom), (view_top, view_bottom)) = (row, view);
    if bottom <= view_top {
        view_top - (top - lead)
    } else if top >= view_bottom {
        view_bottom - bottom
    } else {
        px(0.)
    }
}

/// The sidebar's sections, top to bottom: every pinned group in the user's
/// order — an empty one too, since a kept group stays until it is deleted —
/// then the auto groups in the order their first tab appears, then
/// Ungrouped.
///
/// Ungrouped only draws a header beside other groups below the divider. With
/// no auto group to set it apart from — grouping off, or nothing resolved
/// yet — it is just the list, and a header over the whole of it would be a
/// label on nothing. The same goes for a sidebar with no groups at all, which
/// comes out as one headerless section holding every tab.
fn sidebar_sections(keys: &[Option<GroupKey>], groups: &WorkspaceGroups) -> Vec<Section> {
    sidebar_sections_with_virtual(keys, groups, &[])
}

/// Tab sections plus any group that exists only because virtual sessions
/// resolve to it. Tab membership, ordering, and numbering are unchanged.
fn sidebar_sections_with_virtual(
    keys: &[Option<GroupKey>],
    groups: &WorkspaceGroups,
    virtual_keys: &[Option<GroupKey>],
) -> Vec<Section> {
    let members = |key: &GroupKey| -> Vec<usize> {
        (0..keys.len())
            .filter(|&i| keys[i].as_ref() == Some(key))
            .collect()
    };
    let mut auto_order: Vec<&AutoKey> = Vec::new();
    for k in keys
        .iter()
        .chain(virtual_keys.iter())
        .flatten()
        .filter_map(GroupKey::auto)
    {
        if !auto_order.contains(&k) {
            auto_order.push(k);
        }
    }
    let rest: Vec<usize> = (0..keys.len()).filter(|&i| keys[i].is_none()).collect();
    let has_virtual_rest = virtual_keys.iter().any(Option::is_none);
    if groups.pinned.is_empty() && auto_order.is_empty() {
        return vec![Section {
            key: None,
            name: None,
            tabs: rest,
        }];
    }
    let pinned = pinned_names(&groups.pinned);
    let auto = auto_names(&auto_order);
    let mut sections: Vec<Section> = groups
        .pinned
        .iter()
        .zip(pinned)
        .map(|(g, name)| {
            let key = GroupKey::Pinned(g.id);
            Section {
                tabs: members(&key),
                key: Some(key),
                name: Some(name),
            }
        })
        .collect();
    sections.extend(auto_order.iter().zip(auto).map(|(k, name)| {
        let key = GroupKey::Auto((*k).clone());
        Section {
            tabs: members(&key),
            key: Some(key),
            name: Some(name),
        }
    }));
    if !rest.is_empty() || has_virtual_rest {
        sections.push(Section {
            key: None,
            name: (!auto_order.is_empty()).then(|| t(L10nKey::SidebarUngroupedGroup).to_string()),
            tabs: rest,
        });
    }
    sections
}

/// A row of the tab menu's "Move to Group".
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MoveTarget {
    pub key: GroupKey,
    pub name: String,
    pub checked: bool,
}

/// Every group the sidebar draws, in its order — pinned and auto alike —
/// with the one tab `index` is in checked.
pub(crate) fn move_targets(
    keys: &[Option<GroupKey>],
    groups: &WorkspaceGroups,
    index: usize,
) -> Vec<MoveTarget> {
    let here = keys.get(index).cloned().flatten();
    sidebar_sections(keys, groups)
        .into_iter()
        .filter_map(|s| {
            let key = s.key?;
            Some(MoveTarget {
                checked: here.as_ref() == Some(&key),
                name: s.name.expect("a section with a key has a header"),
                key,
            })
        })
        .collect()
}

fn reordered_rows(
    keys: &[Option<GroupKey>],
    groups: &WorkspaceGroups,
    group: &Option<GroupKey>,
    visible: &[usize],
    from: usize,
    to: usize,
) -> Option<Vec<usize>> {
    let (&moved, &anchor) = (visible.get(from)?, visible.get(to)?);
    if moved == anchor {
        return None;
    }
    let mut members: Vec<usize> = (0..keys.len()).filter(|&i| keys[i] == *group).collect();
    members.retain(|&i| i != moved);
    let at = members.iter().position(|&i| i == anchor)? + usize::from(to > from);
    members.insert(at, moved);

    let mut out: Vec<usize> = Vec::with_capacity(keys.len());
    for g in sidebar_sections(keys, groups).iter().map(|s| &s.key) {
        if g == group {
            out.extend_from_slice(&members);
        } else {
            out.extend((0..keys.len()).filter(|&i| keys[i] == *g));
        }
    }
    Some(out)
}

/// The tab order that moves auto group `from` to where auto group `to` is.
///
/// Auto groups are ordered by where their first tab sits, so moving one is
/// moving its tabs. Pinned groups keep an order of their own and take no part:
/// their tabs follow the auto groups' here, where they draw no differently.
fn regrouped_order(keys: &[Option<GroupKey>], from: &AutoKey, to: &AutoKey) -> Option<Vec<usize>> {
    if from == to {
        return None;
    }
    let mut order: Vec<&AutoKey> = Vec::new();
    for k in keys.iter().flatten().filter_map(GroupKey::auto) {
        if !order.contains(&k) {
            order.push(k);
        }
    }
    let fi = order.iter().position(|g| *g == from)?;
    let ti = order.iter().position(|g| *g == to)?;
    let moved = order.remove(fi);
    order.insert(ti, moved);

    let auto_of = |i: usize| keys[i].as_ref().and_then(GroupKey::auto);
    let mut out: Vec<usize> = Vec::with_capacity(keys.len());
    for g in &order {
        out.extend((0..keys.len()).filter(|&i| auto_of(i) == Some(*g)));
    }
    out.extend((0..keys.len()).filter(|&i| auto_of(i).is_none()));
    Some(out)
}

/// The order of all pinned groups after the header in visible slot `from` is
/// dropped on slot `to`, as indices into `all`. `shown` is the pinned groups
/// on screen, in order — a search can hide some, and those keep their places.
fn reordered_pinned(
    all: &[GroupId],
    shown: &[GroupId],
    from: usize,
    to: usize,
) -> Option<Vec<usize>> {
    let (&moved, &anchor) = (shown.get(from)?, shown.get(to)?);
    if moved == anchor {
        return None;
    }
    let mut order: Vec<GroupId> = all.to_vec();
    order.retain(|g| *g != moved);
    let at = order.iter().position(|g| *g == anchor)? + usize::from(to > from);
    order.insert(at, moved);
    order
        .iter()
        .map(|g| all.iter().position(|a| a == g))
        .collect()
}

/// Where a click on a tab's diff counts opens the overlay: the focused pane's
/// repo.
fn git_click(
    tab: &Tab,
    window: &Window,
    cx: &gpui::App,
) -> Option<(crate::ui::host_ops::HostId, PathBuf)> {
    tab.pane.focused_or_first(window, cx).and_then(|leaf| {
        let view = leaf.read(cx);
        let cwd = view.git_status_cwd()?.to_path_buf();
        Some((view.host_id(), cwd))
    })
}

#[cfg(test)]
mod virtual_session_tests {
    use super::*;
    use crate::core::session::WorkspaceId;
    #[cfg(unix)]
    use crate::ui::app::test_window::harness_with_tabs;
    #[cfg(unix)]
    use crate::ui::host_ops::HostId;
    #[cfg(unix)]
    use crate::ui::local_link::LocalLink;
    #[cfg(unix)]
    use crate::ui::machine_mirror::MachineMirrors;
    #[cfg(unix)]
    use gpui::TestAppContext;
    use tty7_core::core::agent_session::{
        ReportedBy, SessionCapabilities, WaitingKind, WaitingSummary,
    };
    use tty7_core::core::cli_agent::{AgentStatus, CLIAgent};
    #[cfg(unix)]
    use tty7_core::core::machine::{Machine, Workspace};

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn repo(s: &str) -> Option<GroupKey> {
        Some(GroupKey::Auto(AutoKey::Repo(p(s))))
    }

    fn sid(n: u128) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{n:012x}").parse().unwrap()
    }

    fn summary(ws: WorkspaceId, n: u128) -> AgentSessionSummary {
        AgentSessionSummary {
            id: sid(n),
            workspace: ws,
            parent: None,
            agent: "claude".into(),
            title: format!("session {n}"),
            cwd: None,
            project_root: None,
            group: None,
            phase: SessionPhase::Running,
            status: AgentStatus::Working,
            outcome: None,
            current: None,
            waiting: None,
            created_at: 1_000 + n as u64,
            started_at: None,
            last_activity_at: 1_000 + n as u64,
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

    fn placement<'a>(
        placed: &'a [PlacedVirtualSession],
        id: AgentSessionId,
    ) -> &'a PlacedVirtualSession {
        placed
            .iter()
            .find(|p| p.id == id)
            .expect("session placed once")
    }

    #[test]
    fn pane_children_nest_only_when_they_resolve_to_the_parent_tab_group() {
        let ws = WorkspaceId::new();
        let keys = vec![repo("/w/a"), repo("/w/b"), None];
        let pane_tab = HashMap::from([(1, 0), (2, 1), (3, 2)]);
        let groups = WorkspaceGroups::default();
        let inherited = AgentSessionSummary {
            parent: Some(ParentRef::Pane { pane: 1 }),
            ..summary(ws, 1)
        };
        let cross = AgentSessionSummary {
            id: sid(2),
            parent: Some(ParentRef::Pane { pane: 1 }),
            project_root: Some("/w/b".into()),
            group: Some(SessionGroup::Repo {
                root: "/w/b".into(),
            }),
            ..summary(ws, 2)
        };
        let root = AgentSessionSummary {
            id: sid(3),
            project_root: Some("/w/a".into()),
            ..summary(ws, 3)
        };
        let explicit_same = AgentSessionSummary {
            id: sid(4),
            parent: Some(ParentRef::Pane { pane: 2 }),
            project_root: Some("/w/b".into()),
            ..summary(ws, 4)
        };
        let closed_parent = AgentSessionSummary {
            id: sid(5),
            parent: Some(ParentRef::Pane { pane: 4 }),
            project_root: Some("/w/a".into()),
            ..summary(ws, 5)
        };
        let summaries = vec![inherited, cross, root, explicit_same, closed_parent];
        let placed = place_virtual_sessions(&summaries, &keys, &pane_tab, &groups, true);

        assert_eq!(
            placement(&placed, sid(1)).group.as_ref(),
            repo("/w/a").as_ref(),
            "no explicit project/group inherits the parent tab's group"
        );
        assert_eq!(placement(&placed, sid(1)).parent, VirtualRowParent::Tab(0));
        assert_eq!(
            placement(&placed, sid(2)).group.as_ref(),
            repo("/w/b").as_ref(),
            "an explicit project resolves its own group"
        );
        assert_eq!(
            placement(&placed, sid(2)).parent,
            VirtualRowParent::Root,
            "a different group stands alone"
        );
        assert_eq!(
            placement(&placed, sid(3)).group.as_ref(),
            repo("/w/a").as_ref()
        );
        assert_eq!(placement(&placed, sid(3)).parent, VirtualRowParent::Root);
        assert_eq!(
            placement(&placed, sid(4)).group.as_ref(),
            repo("/w/b").as_ref()
        );
        assert_eq!(
            placement(&placed, sid(4)).parent,
            VirtualRowParent::Tab(1),
            "a matching explicit group still nests under its parent tab"
        );
        assert_eq!(
            placement(&placed, sid(5)).group.as_ref(),
            repo("/w/a").as_ref()
        );
        assert_eq!(
            placement(&placed, sid(5)).parent,
            VirtualRowParent::Root,
            "a closed parent tab leaves a standalone project row"
        );
    }

    #[test]
    fn virtual_children_nest_recursively_and_cross_group_or_cycles_stand_alone() {
        let ws = WorkspaceId::new();
        let keys = vec![repo("/w/a")];
        let pane_tab = HashMap::from([(1, 0)]);
        let groups = WorkspaceGroups::default();
        let root = AgentSessionSummary {
            id: sid(1),
            parent: Some(ParentRef::Pane { pane: 1 }),
            ..summary(ws, 1)
        };
        let child = AgentSessionSummary {
            id: sid(2),
            parent: Some(ParentRef::Session { id: root.id }),
            ..summary(ws, 2)
        };
        let grandchild = AgentSessionSummary {
            id: sid(3),
            parent: Some(ParentRef::Session { id: child.id }),
            ..summary(ws, 3)
        };
        let other_group = AgentSessionSummary {
            id: sid(4),
            parent: Some(ParentRef::Session { id: root.id }),
            project_root: Some("/w/b".into()),
            group: Some(SessionGroup::Repo {
                root: "/w/b".into(),
            }),
            ..summary(ws, 4)
        };
        let missing_parent = AgentSessionSummary {
            id: sid(5),
            parent: Some(ParentRef::Session { id: sid(99) }),
            ..summary(ws, 5)
        };
        let cycle_a = AgentSessionSummary {
            id: sid(6),
            parent: Some(ParentRef::Session { id: sid(7) }),
            group: Some(SessionGroup::Repo {
                root: "/w/a".into(),
            }),
            ..summary(ws, 6)
        };
        let cycle_b = AgentSessionSummary {
            id: sid(7),
            parent: Some(ParentRef::Session { id: sid(6) }),
            group: Some(SessionGroup::Repo {
                root: "/w/a".into(),
            }),
            ..summary(ws, 7)
        };
        let summaries = vec![
            root,
            child,
            grandchild,
            other_group,
            missing_parent,
            cycle_a,
            cycle_b,
        ];
        let placed = place_virtual_sessions(&summaries, &keys, &pane_tab, &groups, true);

        assert_eq!(placement(&placed, sid(1)).parent, VirtualRowParent::Tab(0));
        assert_eq!(
            placement(&placed, sid(2)).parent,
            VirtualRowParent::Session(sid(1))
        );
        assert_eq!(
            placement(&placed, sid(3)).parent,
            VirtualRowParent::Session(sid(2))
        );
        assert_eq!(
            placement(&placed, sid(4)).parent,
            VirtualRowParent::Root,
            "a child in another group is not nested under a virtual parent"
        );
        assert_eq!(
            placement(&placed, sid(4)).group.as_ref(),
            repo("/w/b").as_ref()
        );
        assert_eq!(
            placement(&placed, sid(5)).parent,
            VirtualRowParent::Root,
            "a missing virtual parent falls back to a standalone row"
        );
        assert_eq!(placement(&placed, sid(6)).parent, VirtualRowParent::Root);
        assert_eq!(
            placement(&placed, sid(7)).parent,
            VirtualRowParent::Root,
            "cyclic parents never nest under each other"
        );
    }

    #[test]
    fn pinned_folder_and_snapshot_group_rules_follow_the_shared_placement() {
        let ws = WorkspaceId::new();
        let kept = PinnedGroup::folder(Path::new("/w/project"));
        let kept_id = kept.id;
        let mut groups = WorkspaceGroups::default();
        groups.pinned.push(kept);
        let keys = vec![Some(GroupKey::Pinned(kept_id))];
        let pane_tab = HashMap::from([(1, 0)]);
        let explicit_pinned = AgentSessionSummary {
            id: sid(1),
            parent: Some(ParentRef::Pane { pane: 1 }),
            project_root: Some("/w/project".into()),
            cwd: Some("/w/project/sub".into()),
            group: Some(SessionGroup::Pinned { id: kept_id }),
            ..summary(ws, 1)
        };
        let stale_pinned = AgentSessionSummary {
            id: sid(2),
            project_root: Some("/w/project".into()),
            group: Some(SessionGroup::Pinned { id: GroupId::new() }),
            ..summary(ws, 2)
        };
        let computed_from_folder = AgentSessionSummary {
            id: sid(3),
            project_root: Some("/w/project".into()),
            cwd: Some("/w/project/sub".into()),
            ..summary(ws, 3)
        };
        let ssh = AgentSessionSummary {
            id: sid(4),
            group: Some(SessionGroup::SshHost {
                host: "me@box".into(),
            }),
            ..summary(ws, 4)
        };
        let summaries = vec![explicit_pinned, stale_pinned, computed_from_folder, ssh];
        let placed = place_virtual_sessions(&summaries, &keys, &pane_tab, &groups, true);

        assert_eq!(
            placement(&placed, sid(1)).group,
            Some(GroupKey::Pinned(kept_id))
        );
        assert_eq!(
            placement(&placed, sid(1)).parent,
            VirtualRowParent::Tab(0),
            "the resolved pinned group matches the parent tab"
        );
        assert_eq!(
            placement(&placed, sid(2)).group.as_ref(),
            repo("/w/project").as_ref(),
            "a deleted pinned id falls back to the auto repo group"
        );
        assert_eq!(
            placement(&placed, sid(3)).group,
            Some(GroupKey::Pinned(kept_id)),
            "the pinned folder outranks the auto repo group"
        );
        assert_eq!(
            placement(&placed, sid(4)).group,
            Some(GroupKey::Auto(AutoKey::SshHost("me@box".into())))
        );

        let placed_no_auto = place_virtual_sessions(&summaries, &keys, &pane_tab, &groups, false);
        assert_eq!(
            placement(&placed_no_auto, sid(1)).group,
            Some(GroupKey::Pinned(kept_id))
        );
        assert_eq!(placement(&placed_no_auto, sid(2)).group, None);
        assert_eq!(placement(&placed_no_auto, sid(4)).group, None);
    }

    #[test]
    fn virtual_only_groups_extend_the_sections_without_touching_tab_membership() {
        let keys = vec![repo("/w/a"), repo("/w/a")];
        let groups = WorkspaceGroups::default();
        let virtual_keys = vec![repo("/w/b"), None];
        let sections = sidebar_sections_with_virtual(&keys, &groups, &virtual_keys);
        let shape: Vec<(Option<GroupKey>, Vec<usize>)> =
            sections.into_iter().map(|s| (s.key, s.tabs)).collect();
        assert_eq!(
            shape,
            vec![
                (repo("/w/a"), vec![0, 1]),
                (repo("/w/b"), vec![]),
                (None, vec![]),
            ],
            "the virtual-only group appends after existing groups; tab membership and order stay put"
        );
    }

    #[test]
    fn tab_badges_count_nested_descendants_and_carry_waiting_state() {
        let ws = WorkspaceId::new();
        let pane_tab = HashMap::from([(1, 0), (2, 1)]);
        let root = AgentSessionSummary {
            id: sid(1),
            parent: Some(ParentRef::Pane { pane: 1 }),
            ..summary(ws, 1)
        };
        let waiting_child = AgentSessionSummary {
            id: sid(2),
            parent: Some(ParentRef::Session { id: root.id }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Permission,
                summary: Some("run command?".into()),
                request_id: None,
                since_ms: 5,
            }),
            ..summary(ws, 2)
        };
        let other_tab = AgentSessionSummary {
            id: sid(3),
            parent: Some(ParentRef::Pane { pane: 2 }),
            ..summary(ws, 3)
        };
        let badges = tab_virtual_badges(&[root, waiting_child, other_tab], &pane_tab);
        assert_eq!(
            badges.get(&0),
            Some(&TabVirtualBadge {
                count: 2,
                waiting: true
            })
        );
        assert_eq!(
            badges.get(&1),
            Some(&TabVirtualBadge {
                count: 1,
                waiting: false
            })
        );
    }

    #[test]
    fn tab_waiting_target_picks_the_longest_waiting_descendant() {
        let ws = WorkspaceId::new();
        let pane_tab = HashMap::from([(1, 0), (2, 1)]);
        let waiting_a = AgentSessionSummary {
            id: sid(1),
            parent: Some(ParentRef::Pane { pane: 1 }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Permission,
                summary: Some("newer".into()),
                request_id: None,
                since_ms: 50,
            }),
            ..summary(ws, 1)
        };
        let nested_oldest = AgentSessionSummary {
            id: sid(2),
            parent: Some(ParentRef::Session { id: waiting_a.id }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Question,
                summary: Some("oldest".into()),
                request_id: None,
                since_ms: 20,
            }),
            ..summary(ws, 2)
        };
        let working = summary(ws, 3);
        let other_tab = AgentSessionSummary {
            id: sid(4),
            parent: Some(ParentRef::Pane { pane: 2 }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Input,
                summary: Some("other".into()),
                request_id: None,
                since_ms: 5,
            }),
            ..summary(ws, 4)
        };
        let summaries = [waiting_a, nested_oldest, working, other_tab];
        assert_eq!(tab_waiting_target(&summaries, &pane_tab, 0), Some(sid(2)));
        assert_eq!(tab_waiting_target(&summaries, &pane_tab, 1), Some(sid(4)));
        let targets = tab_virtual_waiting_targets(&summaries, &pane_tab);
        assert_eq!(targets.get(&0), Some(&sid(2)));
        assert_eq!(targets.get(&1), Some(&sid(4)));
    }

    #[test]
    fn row_status_elapsed_and_dismiss_follow_the_contract() {
        let ws = WorkspaceId::new();
        let mut running = summary(ws, 1);
        running.status = AgentStatus::Working;
        running.started_at = Some(1_000);
        running.current = Some("cargo test\nnext line".into());
        assert_eq!(
            virtual_session_status(&running),
            VirtualSessionStatus::Running
        );
        assert!(!virtual_session_dimmed(&running));
        assert_eq!(virtual_session_elapsed_text(&running, 66_000), "1m 5s");
        assert_eq!(
            virtual_dismiss_state(&running, AgentSessionLogAvailability::Supported),
            VirtualDismissState::Active
        );

        let mut waiting = summary(ws, 2);
        waiting.status = AgentStatus::Waiting;
        waiting.waiting = Some(WaitingSummary {
            kind: WaitingKind::Question,
            summary: Some("Which branch?".into()),
            request_id: Some("req".into()),
            since_ms: 9,
        });
        assert_eq!(
            virtual_session_status(&waiting),
            VirtualSessionStatus::Waiting
        );
        assert!(virtual_session_is_waiting(&waiting));
        assert_eq!(
            virtual_dismiss_state(&waiting, AgentSessionLogAvailability::Supported),
            VirtualDismissState::Active
        );

        let mut ended = summary(ws, 3);
        ended.phase = SessionPhase::Ended;
        ended.status = AgentStatus::Done;
        ended.outcome = Some(SessionOutcome::Failed);
        ended.current = Some("stale action".into());
        ended.started_at = Some(1_000);
        ended.ended_at = Some(61_000);
        assert_eq!(virtual_session_status(&ended), VirtualSessionStatus::Error);
        assert!(virtual_session_dimmed(&ended));
        assert_eq!(virtual_session_elapsed_text(&ended, 999_999), "1m");
        assert_eq!(
            virtual_dismiss_state(&ended, AgentSessionLogAvailability::Supported),
            VirtualDismissState::Enabled
        );
        assert_eq!(
            virtual_dismiss_state(&ended, AgentSessionLogAvailability::Offline),
            VirtualDismissState::Offline
        );
        assert_eq!(
            virtual_dismiss_state(&ended, AgentSessionLogAvailability::Unsupported),
            VirtualDismissState::Unsupported
        );

        let mut lost = summary(ws, 4);
        lost.phase = SessionPhase::Lost;
        lost.status = AgentStatus::Idle;
        lost.started_at = Some(20_000);
        lost.lost_at = Some(50_000);
        assert_eq!(virtual_session_status(&lost), VirtualSessionStatus::Lost);
        assert!(virtual_session_dimmed(&lost));
        assert_eq!(virtual_session_elapsed_text(&lost, 99_000), "30s");
        assert_eq!(
            virtual_dismiss_state(&lost, AgentSessionLogAvailability::Supported),
            VirtualDismissState::Enabled
        );

        let mut succeeded = summary(ws, 5);
        succeeded.phase = SessionPhase::Ended;
        succeeded.outcome = Some(SessionOutcome::Succeeded);
        assert_eq!(
            virtual_session_status(&succeeded),
            VirtualSessionStatus::Done
        );
        let mut cancelled = summary(ws, 6);
        cancelled.phase = SessionPhase::Ended;
        cancelled.outcome = Some(SessionOutcome::Cancelled);
        assert_eq!(
            virtual_session_status(&cancelled),
            VirtualSessionStatus::Ended
        );

        assert_eq!(clip_single_line("a\nb\tc", 64), "a b c");
        assert_eq!(clip_single_line("abcdef", 3), "abc…");
        assert_eq!(
            virtual_session_agent(&running),
            CLIAgent::from_slug("claude")
        );
    }

    #[test]
    fn collapsed_parents_hide_their_virtual_descendants() {
        let parent = sid(1);
        let child = sid(2);
        let grandchild = sid(3);
        let roots = vec![parent];
        let children = HashMap::from([(parent, vec![child]), (child, vec![grandchild])]);
        let include = |_id| true;
        assert_eq!(
            flatten_virtual_rows(&roots, 0, &children, &HashSet::new(), &include),
            vec![(parent, 0), (child, 1), (grandchild, 2)]
        );
        let collapsed = HashSet::from([VirtualCollapseKey::Session(parent)]);
        assert_eq!(
            flatten_virtual_rows(&roots, 0, &children, &collapsed, &include),
            vec![(parent, 0)]
        );
        let collapsed_child = HashSet::from([VirtualCollapseKey::Session(child)]);
        assert_eq!(
            flatten_virtual_rows(&roots, 0, &children, &collapsed_child, &include),
            vec![(parent, 0), (child, 1)]
        );
    }

    #[cfg(unix)]
    fn install_sessions(cx: &mut gpui::App, ws: WorkspaceId, sessions: Vec<AgentSessionSummary>) {
        MachineMirrors::install(
            cx,
            HostId::LOCAL,
            Machine {
                workspaces: vec![Workspace {
                    id: ws,
                    agent_sessions: sessions,
                    ..Workspace::default()
                }],
                panes: Vec::new(),
            },
        );
    }

    #[cfg(unix)]
    fn bounds(vcx: &mut gpui::VisualTestContext, selector: &str) -> Option<gpui::Bounds<Pixels>> {
        vcx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
    }

    #[cfg(unix)]
    fn harness_with_virtuals(
        cx: &mut TestAppContext,
    ) -> (
        gpui::Entity<Tty7App>,
        gpui::VisualTestContext,
        Vec<crate::daemon::transport::Stream>,
        tempfile::TempDir,
    ) {
        let (app, mut vcx, streams) = harness_with_tabs(cx, 2);
        let dir = vcx.update(|_, cx| LocalLink::install_test_agent_sessions_link(cx));
        (app, vcx, streams, dir)
    }

    #[cfg(unix)]
    #[gpui::test]
    fn virtual_rows_render_nested_under_their_tab_click_selects_and_collapse_works(
        cx: &mut TestAppContext,
    ) {
        let (app, mut vcx, _streams, _dir) = harness_with_virtuals(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        let parent = AgentSessionSummary {
            id: sid(1),
            parent: Some(ParentRef::Pane { pane: 1 }),
            title: "fix sidebar".into(),
            current: Some("cargo test".into()),
            created_at: 10,
            last_activity_at: 10,
            ..summary(ws, 1)
        };
        let child = AgentSessionSummary {
            id: sid(2),
            parent: Some(ParentRef::Session { id: parent.id }),
            title: "review tests".into(),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Permission,
                summary: Some("run cargo test?".into()),
                request_id: Some("req-1".into()),
                since_ms: 30,
            }),
            created_at: 20,
            last_activity_at: 20,
            ..summary(ws, 2)
        };
        let ended = AgentSessionSummary {
            id: sid(3),
            parent: Some(ParentRef::Pane { pane: 1 }),
            title: "old run".into(),
            phase: SessionPhase::Ended,
            status: AgentStatus::Done,
            outcome: Some(SessionOutcome::Succeeded),
            created_at: 30,
            last_activity_at: 30,
            ended_at: Some(40),
            ..summary(ws, 3)
        };
        let all = vec![parent.clone(), child.clone(), ended.clone()];
        vcx.update(|_, cx| install_sessions(cx, ws, all.clone()));
        let focus = app.read_with(&vcx, |app, cx| match app.tabs[0].pane.leaves()[0].clone() {
            crate::ui::pane::PaneSlot::Ready(view) => view.read(cx).focus_handle.clone(),
            _ => panic!("test pane is ready"),
        });
        app.update_in(&mut vcx, |_, window, cx| focus.focus(window, cx));
        vcx.background_executor.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let parent_sel = virtual_row_selector(&parent);
        let child_sel = virtual_row_selector(&child);
        let ended_sel = virtual_row_selector(&ended);
        let parent_bounds = bounds(&mut vcx, &parent_sel)
            .unwrap_or_else(|| panic!("parent virtual row is drawn: {parent_sel}"));
        let child_bounds = bounds(&mut vcx, &child_sel)
            .unwrap_or_else(|| panic!("child virtual row is drawn: {child_sel}"));
        let ended_bounds = bounds(&mut vcx, &ended_sel)
            .unwrap_or_else(|| panic!("ended row is drawn dimmed: {ended_sel}"));
        let tab_bounds = app.read_with(&vcx, |app, _| app.sidebar_slots.borrow()[0]);
        assert!(
            tab_bounds.size.height > px(0.),
            "the parent tab's own row is still drawn"
        );
        assert!(
            tab_bounds.origin.y < parent_bounds.origin.y,
            "virtual children draw under their parent tab row"
        );
        assert!(parent_bounds.origin.y < child_bounds.origin.y);
        assert!(child_bounds.origin.y < ended_bounds.origin.y);
        assert!(
            bounds(&mut vcx, &format!("agent-session-waiting-{}", child.id)).is_some(),
            "the waiting child shows its Waiting label"
        );
        // Virtual rows are one-line, indent the whole row (background included),
        // and keep the same right edge as their parent tab row.
        assert_eq!(parent_bounds.size.height, px(ROW_HEIGHT));
        assert_eq!(child_bounds.size.height, px(ROW_HEIGHT));
        assert_eq!(ended_bounds.size.height, px(ROW_HEIGHT));
        assert_eq!(
            parent_bounds.origin.x - tab_bounds.origin.x,
            px(16.),
            "a virtual child indents the whole row 16px under its tab"
        );
        assert_eq!(
            child_bounds.origin.x - parent_bounds.origin.x,
            px(16.),
            "each further nesting level indents the whole row 16px"
        );
        let parent_right = parent_bounds.origin.x + parent_bounds.size.width;
        let child_right = child_bounds.origin.x + child_bounds.size.width;
        let tab_right = tab_bounds.origin.x + tab_bounds.size.width;
        assert_eq!(parent_right, tab_right);
        assert_eq!(child_right, tab_right);
        assert!(
            vcx.debug_bounds("sidebar-agent-waiting-badge-0").is_some(),
            "the parent tab carries a waiting child badge"
        );
        assert!(
            bounds(&mut vcx, &format!("agent-session-toggle-{}", parent.id)).is_some(),
            "a virtual parent with children is collapsible"
        );

        // Folding the parent tab hides every nested virtual row.
        let toggle = vcx
            .debug_bounds("sidebar-agent-toggle-0")
            .expect("parent tab has a virtual child toggle");
        assert!(
            toggle.origin.x > tab_bounds.origin.x + tab_bounds.size.width / 2.,
            "the parent tab's collapse control sits in the trailing badge, not before its avatar"
        );
        vcx.simulate_click(toggle.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(bounds(&mut vcx, &parent_sel).is_none());
        assert!(bounds(&mut vcx, &child_sel).is_none());
        assert!(bounds(&mut vcx, &ended_sel).is_none());
        assert!(
            vcx.debug_bounds("sidebar-agent-toggle-0").is_some(),
            "the tab row itself stays on screen"
        );
        let toggle = vcx.debug_bounds("sidebar-agent-toggle-0").unwrap();
        vcx.simulate_click(toggle.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(bounds(&mut vcx, &parent_sel).is_some());

        // A virtual parent row folds its own subtree without hiding siblings
        // or the parent tab row.
        let session_toggle = bounds(&mut vcx, &format!("agent-session-toggle-{}", parent.id))
            .expect("virtual parent toggle is drawn");
        vcx.simulate_click(session_toggle.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(bounds(&mut vcx, &parent_sel).is_some());
        assert!(bounds(&mut vcx, &child_sel).is_none());
        assert!(bounds(&mut vcx, &ended_sel).is_some());
        let session_toggle = bounds(&mut vcx, &format!("agent-session-toggle-{}", parent.id))
            .expect("virtual parent toggle stays drawn");
        vcx.simulate_click(session_toggle.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(bounds(&mut vcx, &child_sel).is_some());
        let parent_bounds = bounds(&mut vcx, &parent_sel).expect("row is back");

        // Clicking a virtual row selects only that session: no tab change, no
        // focus theft, and the tab array stays exactly as it was.
        let tab_ids: Vec<_> = app.read_with(&vcx, |app, _| {
            app.tabs.iter().map(|tab| tab.tree_id.get()).collect()
        });
        vcx.simulate_click(parent_bounds.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        app.update_in(&mut vcx, |app, window, cx| {
            assert_eq!(app.main_selection(), MainSelection::AgentSession(parent.id));
            assert_eq!(app.selected_agent_session(), Some(parent.id));
            assert_eq!(app.active, 0);
            assert_eq!(app.tabs.len(), 2);
            assert_eq!(
                app.tabs
                    .iter()
                    .map(|tab| tab.tree_id.get())
                    .collect::<Vec<_>>(),
                tab_ids
            );
            assert!(
                focus.is_focused(window),
                "clicking a virtual row keeps focus"
            );
            app.reset_agent_session_state(cx);
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn parent_tab_waiting_badge_click_jumps_to_the_longest_waiting_child(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams, _dir) = harness_with_virtuals(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        let younger = AgentSessionSummary {
            id: sid(11),
            parent: Some(ParentRef::Pane { pane: 1 }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Question,
                summary: Some("newer question".into()),
                request_id: Some("r-new".into()),
                since_ms: 200,
            }),
            created_at: 200,
            last_activity_at: 200,
            ..summary(ws, 11)
        };
        let oldest = AgentSessionSummary {
            id: sid(12),
            parent: Some(ParentRef::Pane { pane: 1 }),
            status: AgentStatus::Waiting,
            waiting: Some(WaitingSummary {
                kind: WaitingKind::Permission,
                summary: Some("older question".into()),
                request_id: Some("r-old".into()),
                since_ms: 100,
            }),
            created_at: 100,
            last_activity_at: 100,
            ..summary(ws, 12)
        };
        vcx.update(|_, cx| install_sessions(cx, ws, vec![younger, oldest.clone()]));
        let focus = app.read_with(&vcx, |app, cx| match app.tabs[0].pane.leaves()[0].clone() {
            crate::ui::pane::PaneSlot::Ready(view) => view.read(cx).focus_handle.clone(),
            _ => panic!("test pane is ready"),
        });
        app.update_in(&mut vcx, |_, window, cx| focus.focus(window, cx));
        vcx.background_executor.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let badge = vcx
            .debug_bounds("sidebar-agent-waiting-badge-0")
            .expect("waiting parent tab badge is drawn");
        let tab_ids: Vec<_> = app.read_with(&vcx, |app, _| {
            app.tabs.iter().map(|tab| tab.tree_id.get()).collect()
        });
        vcx.simulate_click(badge.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        app.update_in(&mut vcx, |app, window, cx| {
            assert_eq!(app.main_selection(), MainSelection::AgentSession(oldest.id));
            assert_eq!(app.selected_agent_session(), Some(oldest.id));
            assert_eq!(app.active, 0);
            assert_eq!(app.tabs.len(), 2);
            assert_eq!(
                app.tabs
                    .iter()
                    .map(|tab| tab.tree_id.get())
                    .collect::<Vec<_>>(),
                tab_ids
            );
            assert!(focus.is_focused(window), "badge click keeps terminal focus");
            app.reset_agent_session_state(cx);
        });
    }

    /// An agent whose `cd` ended in `.git` keeps its place in the project, and
    /// the sessions it started keep theirs under it.
    #[cfg(unix)]
    #[gpui::test]
    fn an_agent_in_a_git_dir_keeps_its_children_under_it(cx: &mut TestAppContext) {
        use crate::terminal::git_status::GitStatusCache;

        let (app, mut vcx, _streams, _dir) = harness_with_virtuals(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        let child = AgentSessionSummary {
            parent: Some(ParentRef::Pane { pane: 1 }),
            project_root: Some("/w/a".into()),
            group: Some(SessionGroup::Repo {
                root: "/w/a".into(),
            }),
            ..summary(ws, 1)
        };
        vcx.update(|_, cx| install_sessions(cx, ws, vec![child.clone()]));
        app.update_in(&mut vcx, |app, window, cx| {
            let cwd = PathBuf::from("/w/a/.git/rr-cache");
            let leaf = app.tabs[0].pane.first_leaf().expect("test tab has a pane");
            leaf.terminal()
                .expect("test pane is a terminal")
                .update(cx, |view, _| {
                    view.set_git_status_cwd_for_test(Some(cwd.clone()))
                });
            cx.update_global::<GitStatusCache, _>(|cache, _| {
                cache.finish_git_dir(HostId::LOCAL, &cwd, Path::new("/w/a"))
            });
            assert_eq!(app.sidebar_group_keys(cx)[0], repo("/w/a"));
            assert!(
                !app.tab_is_in_repo(0, window, cx),
                "nor is it offered a worktree, which git would refuse to make"
            );
            cx.notify();
        });
        vcx.background_executor.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let row = bounds(&mut vcx, &virtual_row_selector(&child)).expect("the child is drawn");
        let tab = app.read_with(&vcx, |app, _| app.sidebar_slots.borrow()[0]);
        assert_eq!(row.origin.x - tab.origin.x, px(16.), "nested under its tab");
        assert!(row.origin.y > tab.origin.y);
    }

    #[cfg(unix)]
    #[gpui::test]
    fn a_virtual_only_workspace_opens_the_sidebar_without_tabs(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams, _dir) = harness_with_virtuals(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        app.update(&mut vcx, |app, cx| {
            app.tabs.clear();
            app.active = 0;
            cx.notify();
        });
        let root = AgentSessionSummary {
            id: sid(8),
            project_root: Some("/w/only-virtual".into()),
            title: "no tab work".into(),
            ..summary(ws, 8)
        };
        vcx.update(|_, cx| install_sessions(cx, ws, vec![root.clone()]));
        vcx.background_executor.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(app.read_with(&vcx, |app, cx| app.sidebar_open(cx)));
        let row = bounds(&mut vcx, &virtual_row_selector(&root))
            .expect("a workspace with only virtual sessions still draws its sidebar row");
        vcx.simulate_click(row.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        app.update_in(&mut vcx, |app, _window, cx| {
            assert_eq!(app.main_selection(), MainSelection::AgentSession(root.id));
            assert_eq!(app.selected_agent_session(), Some(root.id));
            assert!(app.tabs.is_empty());
            app.reset_agent_session_state(cx);
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn a_virtual_only_project_group_renders_without_changing_tab_rows(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams, _dir) = harness_with_virtuals(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        let root = AgentSessionSummary {
            id: sid(9),
            project_root: Some("/w/only-virtual".into()),
            title: "standalone work".into(),
            ..summary(ws, 9)
        };
        vcx.update(|_, cx| install_sessions(cx, ws, vec![root.clone()]));
        vcx.background_executor.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            bounds(&mut vcx, &virtual_row_selector(&root)).is_some(),
            "a project group with no tabs still draws its virtual row"
        );
        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs.len(), 2);
            assert!(
                app.sidebar_slots.borrow()[0].size.height > px(0.),
                "the unrelated tab rows remain drawn"
            );
        });
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;
    use gpui::TestAppContext;

    /// Bounds a row registered for itself while it was on screen. A folded
    /// row leaves the default rectangle behind, and that is what stops a pane
    /// being dropped into a group that is shut.
    fn drawn(app: &Tty7App, i: usize) -> bool {
        app.sidebar_slots.borrow()[i].size.height > px(0.)
    }

    /// Put tab `i` in a directory and tell the cache that directory is in the
    /// repo `root`, whose home is `home` — the same as `root` unless the
    /// checkout is a linked worktree. Both halves are needed: the sidebar
    /// reads the tab's cwd and looks it up in the cache, and either one
    /// missing makes it return "no decision", which would leave every group
    /// below untouched and every assertion about moving vacuous.
    fn plant(app: &Tty7App, i: usize, cwd: &str, root: &str, home: &str, cx: &mut gpui::App) {
        use crate::terminal::git_status::{GitStatusCache, RepoSnapshot};
        use crate::ui::host_ops::HostId;

        let cwd = PathBuf::from(cwd);
        let leaf = app.tabs[i].pane.first_leaf().expect("test tab has a pane");
        leaf.terminal()
            .expect("test pane is a terminal")
            .update(cx, |view, _| {
                view.set_git_status_cwd_for_test(Some(cwd.clone()))
            });
        cx.update_global::<GitStatusCache, _>(|cache, _| {
            cache.finish_probe(
                HostId::LOCAL,
                &cwd,
                Some(RepoSnapshot {
                    root: PathBuf::from(root),
                    home: PathBuf::from(home),
                    branch: "main".into(),
                    counts: Some((0, 0)),
                }),
            );
        });
    }

    fn plant_repo(app: &Tty7App, i: usize, cwd: &str, root: &str, cx: &mut gpui::App) {
        plant(app, i, cwd, root, root, cx);
    }

    /// Put tab `i` somewhere the cache knows is in no repo at all.
    fn plant_plain(app: &Tty7App, i: usize, cwd: &str, cx: &mut gpui::App) {
        use crate::terminal::git_status::GitStatusCache;
        use crate::ui::host_ops::HostId;

        let cwd = PathBuf::from(cwd);
        let leaf = app.tabs[i].pane.first_leaf().expect("test tab has a pane");
        leaf.terminal()
            .expect("test pane is a terminal")
            .update(cx, |view, _| {
                view.set_git_status_cwd_for_test(Some(cwd.clone()))
            });
        cx.update_global::<GitStatusCache, _>(|cache, _| {
            cache.finish_probe(HostId::LOCAL, &cwd, None);
        });
    }

    fn repo(s: &str) -> Option<GroupKey> {
        Some(GroupKey::Auto(AutoKey::Repo(PathBuf::from(s))))
    }

    /// Pin a label group called `name`, answering its id.
    fn label(app: &mut Tty7App, name: &str, cx: &mut Context<Tty7App>) -> GroupId {
        let group = PinnedGroup::label(name);
        let id = group.id;
        app.edit_groups(cx, |groups| groups.pinned.push(group));
        id
    }

    /// Pin `folder`, answering the group's id.
    fn folder(app: &mut Tty7App, folder: &str, cx: &mut Context<Tty7App>) -> GroupId {
        app.pin_folder(PathBuf::from(folder), cx);
        app.sidebar_groups
            .pinned
            .iter()
            .find(|g| g.folder.as_deref() == Some(folder))
            .expect("just pinned")
            .id
    }

    /// Rule 1. A tab kept in a pinned group is not the probe's to move:
    /// without this the cwd would drag a hand-placed tab back into its repo
    /// on the very next frame, and no amount of clicking would keep it where
    /// it was put.
    ///
    /// Tab 1 is the control. It is kept nowhere, so the same probe that must
    /// leave tab 0 alone has to file tab 1 — otherwise this test would pass
    /// just as well with the probe switched off entirely.
    #[gpui::test]
    fn a_probe_files_an_auto_tab_and_never_a_pinned_one(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let work = app.update(&mut vcx, |app, cx| {
            let work = label(app, "work", cx);
            app.set_tab_group(0, Some(work), cx);
            for i in 0..2 {
                plant_repo(app, i, "/w/probed/sub", "/w/probed", cx);
            }
            cx.notify();
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let keys = app.sidebar_group_keys(cx);
            assert_eq!(
                keys[0],
                Some(GroupKey::Pinned(work)),
                "the pinned group survived a probe that had a real answer"
            );
            assert_eq!(
                keys[1],
                repo("/w/probed"),
                "and that same probe did file the tab that was kept nowhere"
            );
        });
    }

    /// Dropping a tab below the divider is the way out of a pinned group: the
    /// cwd decides again.
    #[gpui::test]
    fn a_tab_handed_back_to_auto_follows_its_cwd_again(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let (work, dragged) = app.update(&mut vcx, |app, cx| {
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            let work = label(app, "work", cx);
            app.set_tab_group(0, Some(work), cx);
            (work, app.tabs[0].tree_id.get())
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.sidebar_group_keys(cx)[0], Some(GroupKey::Pinned(work)));
        });

        app.update(&mut vcx, |app, cx| {
            app.regroup_tab(dragged, reorder::Regroup::ToAuto, cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            assert_eq!(
                app.sidebar_group_keys(cx)[0],
                repo("/w/probed"),
                "dropped below the divider, so the probe takes the tab back"
            );
        });
    }

    /// A drag is several frames long, so the tab it is carrying is named by
    /// id. Were it an index, any tab closing before the drop — in another
    /// window on the same workspace, or by a shell exiting — would shift it,
    /// and the drop would land on whichever tab slid into that slot.
    #[gpui::test]
    fn a_drop_finds_its_tab_after_the_indexes_shift(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);

        let dragged = app.update(&mut vcx, |app, _| app.tabs[2].tree_id.get());
        let work = app.update_in(&mut vcx, |app, window, cx| {
            let work = label(app, "work", cx);
            app.close_tab(0, window, cx);
            app.regroup_tab(dragged, reorder::Regroup::Into(work), cx);
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let moved = app
                .tabs
                .iter()
                .find(|t| t.tree_id.get() == dragged)
                .expect("the dragged tab is still open");
            assert_eq!(
                moved.group.get(),
                Some(work),
                "the tab that was picked up is the tab that moved"
            );
            assert!(
                app.tabs
                    .iter()
                    .filter(|t| t.tree_id.get() != dragged)
                    .all(|t| t.group.get().is_none()),
                "and no bystander was regrouped in its place"
            );
        });
    }

    /// ⌘T inside a pinned group has to land in it. Otherwise the new tab
    /// goes wherever its cwd says, and if the group it was opened from is
    /// folded, the only thing that happens on screen is the header's count
    /// going up by one — the symptom #804 fixed for repo groups.
    #[gpui::test]
    fn a_tab_spawned_inside_a_pinned_group_joins_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let work = app.update(&mut vcx, |app, cx| {
            // A probe that would send the tab somewhere else if it were
            // consulted, so this cannot pass by there being no answer.
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            let work = label(app, "work", cx);
            app.set_tab_group(0, Some(work), cx);
            app.active = 0;
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let place = app.spawn_group(Some(&PathBuf::from("/w/probed/sub")), cx);
            assert_eq!(
                place.group,
                Some(work),
                "the pinned group is inherited ahead of anything the cwd says"
            );
        });

        app.update(&mut vcx, |app, cx| app.set_tab_group(0, None, cx));
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let place = app.spawn_group(Some(&PathBuf::from("/w/probed/sub")), cx);
            assert_eq!(place.group, None, "with nothing kept, nothing inherited");
            assert_eq!(
                place.auto,
                Some(Some(AutoKey::Repo(PathBuf::from("/w/probed")))),
                "and the cwd seeds the auto group from the warm cache"
            );
        });
    }

    /// ⌘T from an SSH tab dials the same host, and the new tab is filed
    /// under that host before its pane has reported where it is — not in
    /// Ungrouped, which is where the local shell it used to open landed.
    #[gpui::test]
    fn a_tab_dialling_a_host_is_filed_under_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            let place = app.spawn_group(None, cx).on_host(Some("hermes_ali".into()));
            assert_eq!(
                place.auto,
                Some(Some(AutoKey::SshHost("hermes_ali".into())))
            );
            let place = app.spawn_group(None, cx).on_host(None);
            assert_eq!(place.auto, None, "no host, no opinion");
        });
    }

    /// A tab opened in a pinned folder is filed there before its shell has
    /// said a word — from the cwd it was opened in.
    #[gpui::test]
    fn a_tab_spawned_in_a_pinned_folder_joins_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            let tty7 = folder(app, "/w/tty7", cx);
            let place = app.spawn_group(Some(&PathBuf::from("/w/tty7/src")), cx);
            assert_eq!(place.group, Some(tty7));
            let place = app.spawn_group(Some(&PathBuf::from("/w/else")), cx);
            assert_eq!(place.group, None);
        });
    }

    /// A rename lands on the group itself: its tabs point at it by id, so
    /// nothing about them has to change.
    #[gpui::test]
    fn renaming_a_group_keeps_its_tabs_in_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let work = app.update_in(&mut vcx, |app, window, cx| {
            let work = label(app, "work", cx);
            app.set_tab_group(0, Some(work), cx);
            app.set_tab_group(1, Some(work), cx);
            app.start_group_rename(work, window, cx);
            app.group_rename
                .as_ref()
                .expect("the box is up")
                .input
                .update(cx, |state, cx| state.set_value("urgent", window, cx));
            app.commit_group_rename(window, cx);
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert_eq!(app.pinned_group_names(), vec![(work, "urgent".to_string())]);
            assert!(app.tabs.iter().all(|t| t.group.get() == Some(work)));
        });
    }

    /// Clearing the box and dismissing it must not leave a label group with
    /// no name to draw; a folder group, which has its folder's name to fall
    /// back on, goes back to reading it.
    #[gpui::test]
    fn a_blank_rename_keeps_a_label_and_resets_a_folder(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            let work = label(app, "work", cx);
            let tty7 = folder(app, "/w/tty7", cx);
            app.edit_groups(cx, |groups| {
                groups.get_mut(tty7).expect("pinned").name = Some("mine".into())
            });
            for id in [work, tty7] {
                app.start_group_rename(id, window, cx);
                app.group_rename
                    .as_ref()
                    .expect("the box is up")
                    .input
                    .update(cx, |state, cx| state.set_value("   ", window, cx));
                app.commit_group_rename(window, cx);
            }
            assert_eq!(
                app.pinned_group_names(),
                vec![(work, "work".to_string()), (tty7, "tty7".to_string())],
                "the label kept its name; the folder went back to its own"
            );
        });
    }

    /// The placeholder only has to be unique — the box opens selected, so
    /// the first keystroke replaces it. But two headers with one name are two
    /// groups nobody can tell apart.
    #[gpui::test]
    fn a_second_new_group_does_not_land_on_the_first(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        app.update_in(&mut vcx, |app, window, cx| {
            app.new_tab_group(0, window, cx);
            app.commit_group_rename(window, cx);
            app.new_tab_group(1, window, cx);
            app.commit_group_rename(window, cx);
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let names = app.pinned_group_names();
            assert_eq!(names.len(), 2, "two groups, not one shared by both tabs");
            assert_ne!(names[0].1, names[1].1);
            assert_ne!(app.tabs[0].group.get(), app.tabs[1].group.get());
        });
    }

    /// "Auto grouping off" hides the groups the sidebar works out, and
    /// Ungrouped's header with them — but a pinned group is the user's, and
    /// still stands.
    #[gpui::test]
    fn auto_grouping_off_hides_auto_groups_and_keeps_pinned_ones(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);

        let work = app.update(&mut vcx, |app, cx| {
            let work = label(app, "work", cx);
            app.set_tab_group(0, Some(work), cx);
            plant_repo(app, 1, "/w/alpha", "/w/alpha", cx);
            plant_plain(app, 2, "/tmp", cx);
            let mut cfg = cx.global::<Config>().clone();
            cfg.sidebar_auto_grouping = false;
            cx.set_global(cfg);
            cx.notify();
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let keys = app.sidebar_group_keys(cx);
            assert_eq!(keys, vec![Some(GroupKey::Pinned(work)), None, None]);
            let sections = sidebar_sections(&keys, &app.sidebar_groups);
            assert_eq!(
                sections.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                vec![Some("work".into()), None],
                "the pinned header, then a flat list with no header over it"
            );
        });

        app.update(&mut vcx, |_, cx| {
            let mut cfg = cx.global::<Config>().clone();
            cfg.sidebar_auto_grouping = true;
            cx.set_global(cfg);
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let keys = app.sidebar_group_keys(cx);
            assert_eq!(
                keys,
                vec![Some(GroupKey::Pinned(work)), repo("/w/alpha"), None]
            );
            let sections = sidebar_sections(&keys, &app.sidebar_groups);
            assert_eq!(
                sections.last().and_then(|s| s.name.clone()),
                Some("Ungrouped".into()),
                "beside an auto group, the rest is Ungrouped again"
            );
        });
    }

    /// Rule 2: a tab walking into a pinned folder joins it.
    #[gpui::test]
    fn a_tab_walking_into_a_pinned_folder_joins_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let probed = app.update(&mut vcx, |app, cx| {
            plant_plain(app, 0, "/w/elsewhere", cx);
            plant_plain(app, 1, "/w/elsewhere", cx);
            let probed = folder(app, "/w/probed", cx);
            cx.notify();
            probed
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.tabs[0].group.get(), Some(probed), "walked in: joined");
            assert_eq!(app.tabs[1].group.get(), None, "stayed out: did not");
            assert_eq!(
                app.sidebar_group_keys(cx)[0],
                Some(GroupKey::Pinned(probed)),
                "and the pinned folder beats the repo root it sits in"
            );
        });
    }

    /// Nested folders: the deepest one a tab is inside wins, so pinning a
    /// monorepo and a package in it files the package's tabs under the
    /// package.
    #[gpui::test]
    fn nested_pinned_folders_file_a_tab_under_the_deepest(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let (mono, pkg) = app.update(&mut vcx, |app, cx| {
            let mono = folder(app, "/w/mono", cx);
            let pkg = folder(app, "/w/mono/pkg", cx);
            plant_repo(app, 0, "/w/mono/pkg/src", "/w/mono", cx);
            plant_repo(app, 1, "/w/mono/docs", "/w/mono", cx);
            cx.notify();
            (mono, pkg)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs[0].group.get(), Some(pkg));
            assert_eq!(app.tabs[1].group.get(), Some(mono));
        });
    }

    /// A linked worktree lives outside its main checkout, but its repo home
    /// is that checkout — so pinning the repo keeps its worktrees too.
    #[gpui::test]
    fn a_worktree_joins_the_folder_its_repo_home_is_pinned_as(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let tty7 = app.update(&mut vcx, |app, cx| {
            let tty7 = folder(app, "/w/tty7", cx);
            plant(
                app,
                0,
                "/tmp/wt/feature/src",
                "/tmp/wt/feature",
                "/w/tty7",
                cx,
            );
            cx.notify();
            tty7
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs[0].group.get(), Some(tty7));
        });
    }

    /// The edge the whole rule turns on. A tab dragged out of a folder group
    /// while it is still in the folder has been told where to go; it must not
    /// be pulled straight back, and only walking out and in again rejoins it.
    #[gpui::test]
    fn a_tab_dragged_out_is_not_pulled_back_until_it_re_enters(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let probed = app.update(&mut vcx, |app, cx| {
            let probed = folder(app, "/w/probed", cx);
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
            probed
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            assert_eq!(
                app.tabs[0].group.get(),
                Some(probed),
                "joined on the way in"
            );
            app.set_tab_group(0, None, cx);
        });
        for _ in 0..3 {
            app.update(&mut vcx, |_, cx| cx.notify());
            vcx.run_until_parked();
        }
        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.tabs[0].group.get(), None, "still inside: stays out");
            plant_plain(app, 0, "/w/elsewhere", cx);
            cx.notify();
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.tabs[0].group.get(), None, "left: nothing to join");
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs[0].group.get(), Some(probed), "re-entered: joined");
        });
    }

    /// ⌘T in a folder group, then `cd` to another project: the tab goes with
    /// its directory, to the auto group of the repo it is in now.
    #[gpui::test]
    fn a_tab_walking_out_of_a_pinned_folder_leaves_its_group(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);

        let (probed, work) = app.update(&mut vcx, |app, cx| {
            let probed = folder(app, "/w/probed", cx);
            let work = label(app, "work", cx);
            // Opened in the group, put there by hand, and in a group no
            // directory decides.
            app.tabs[0].group.set(Some(probed));
            app.set_tab_group(1, Some(probed), cx);
            app.set_tab_group(2, Some(work), cx);
            for i in 0..3 {
                plant_repo(app, i, "/w/probed/sub", "/w/probed", cx);
            }
            cx.notify();
            (probed, work)
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.tabs[0].group.get(), Some(probed), "inside: stays");
            // Another window folds a group in the same moment.
            let mut folded = app.sidebar_groups.clone();
            folded.ungrouped_collapsed = !folded.ungrouped_collapsed;
            app.adopt_sidebar_groups(folded, cx);
            for i in 0..3 {
                plant_repo(app, i, "/w/other", "/w/other", cx);
            }
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let keys = app.sidebar_group_keys(cx);
            assert_eq!(keys[0], repo("/w/other"), "walked out: left");
            assert_eq!(
                keys[1],
                Some(GroupKey::Pinned(probed)),
                "put there by hand: stays"
            );
            assert_eq!(keys[2], Some(GroupKey::Pinned(work)), "a label: stays");
        });
    }

    /// Pointing a folder group at another folder moves the group, not its
    /// tabs: none of them walked anywhere.
    #[gpui::test]
    fn a_group_given_another_folder_keeps_its_tabs(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let probed = app.update(&mut vcx, |app, cx| {
            let probed = folder(app, "/w/probed", cx);
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
            probed
        });
        vcx.run_until_parked();
        for to in [Some("/w/moved"), None] {
            app.update(&mut vcx, |app, cx| {
                app.set_group_folder(probed, to.map(PathBuf::from), cx);
            });
            vcx.run_until_parked();
            app.update(&mut vcx, |app, _| {
                assert_eq!(app.tabs[0].group.get(), Some(probed), "folder: {to:?}");
            });
        }
    }

    /// A tab restored from the machine tree was filed by whoever had it
    /// last. Sitting in a folder at launch is not walking into it.
    #[gpui::test]
    fn a_restored_tab_is_not_pulled_in_by_where_it_already_is(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            app.tabs[0]
                .folder_watch
                .replace(crate::core::group_key::EntryWatch::baseline());
            folder(app, "/w/probed", cx);
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs[0].group.get(), None);
        });
    }

    /// Deleting a group closes nothing: its tabs go back to auto grouping.
    #[gpui::test]
    fn deleting_a_group_returns_its_tabs_to_auto_grouping(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let work = app.update(&mut vcx, |app, cx| {
            let work = label(app, "work", cx);
            plant_repo(app, 0, "/w/alpha", "/w/alpha", cx);
            app.set_tab_group(0, Some(work), cx);
            app.set_tab_group(1, Some(work), cx);
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| app.delete_group(work, cx));
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            assert_eq!(app.tabs.len(), 2, "no tab was closed");
            assert!(app.sidebar_groups.pinned.is_empty());
            assert!(app.tabs.iter().all(|t| t.group.get().is_none()));
            assert_eq!(app.sidebar_group_keys(cx)[0], repo("/w/alpha"));
        });
    }

    /// The pin on a folder group's header is a mark, not a button. It used to
    /// unpin on one click, with no undo, and it looks like status; a stray
    /// click scattered the folder's tabs back into auto groups. Unpinning
    /// lives in the header's menu now.
    #[gpui::test]
    fn clicking_a_folder_groups_pin_keeps_it_pinned(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let kept = app.update(&mut vcx, |app, cx| {
            let kept = folder(app, "/w/kept", cx);
            app.set_tab_group(0, Some(kept), cx);
            cx.notify();
            kept
        });
        vcx.run_until_parked();

        let pin = vcx
            .debug_bounds("sidebar-group-pin-mark")
            .expect("a pinned group's header draws its pin");
        vcx.simulate_click(pin.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            assert!(
                app.sidebar_groups.pinned.iter().any(|g| g.id == kept),
                "a click on the pin did not unpin the group"
            );
            assert_eq!(
                app.tabs[0].group.get(),
                Some(kept),
                "and the tab is still kept"
            );
            assert_eq!(app.sidebar_group_keys(cx)[0], Some(GroupKey::Pinned(kept)));
        });
    }

    /// The same goes for a group picked up by its header, pinned or not: it is
    /// that group the drag moves, or none.
    #[gpui::test]
    fn a_drag_moves_no_other_group_once_its_own_has_moved(cx: &mut TestAppContext) {
        use crate::ui::app::test_window::drag;
        use tty7_core::core::machine::LayoutDelta;

        for pinned in [false, true] {
            for (moved_elsewhere, drawn) in [(false, true), (true, true), (true, false)] {
                let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
                app.update(&mut vcx, |app, cx| {
                    for (i, dir) in ["/w/a", "/w/b", "/w/c"].into_iter().enumerate() {
                        match pinned {
                            true => {
                                let group = folder(app, dir, cx);
                                app.set_tab_group(i, Some(group), cx);
                            }
                            false => plant_repo(app, i, dir, dir, cx),
                        }
                    }
                    cx.notify();
                });
                vcx.run_until_parked();

                let order = |app: &mut Tty7App| -> Vec<String> {
                    match pinned {
                        true => {
                            let pinned = app.sidebar_groups.pinned.iter();
                            pinned.map(|g| format!("{:?}", g.id)).collect()
                        }
                        false => {
                            let tabs = app.tabs.iter();
                            tabs.map(|t| format!("{:?}", t.tree_id.get())).collect()
                        }
                    }
                };
                let (was, from, to) = app.update(&mut vcx, |app, _| {
                    let slots = app.sidebar_slots.borrow().clone();
                    let header =
                        gpui::point(slots[0].center().x, slots[0].top() - px(HEADER_HEIGHT / 2.));
                    (order(app), header, slots[2].bottom_right())
                });
                drag(&mut vcx, from, to, drawn, |window, cx| {
                    app.update(cx, |app, cx| {
                        let delta = match pinned {
                            true => {
                                let mut groups = app.sidebar_groups.clone();
                                groups.pinned.swap(0, 1);
                                LayoutDelta::GroupsChanged { groups }
                            }
                            false => LayoutDelta::TabMoved {
                                tab: app.tabs[0].tree_id.get(),
                                to: 1,
                            },
                        };
                        if moved_elsewhere {
                            assert!(app.apply_layout_delta(&delta, window, cx));
                            cx.notify();
                        }
                    });
                });

                let now = match moved_elsewhere {
                    true => [1, 0, 2],
                    false => [1, 2, 0],
                };
                let now = now.map(|i: usize| was[i].clone());
                app.update(&mut vcx, |app, _| {
                    let case = format!("pinned {pinned}, {moved_elsewhere}, {drawn}");
                    assert_eq!(order(app), now, "{case}");
                });
            }
        }
    }

    /// The sidebar says in every frame of a drag where it would land, so it is
    /// drawn in each, also in one that only a printing pane asked for.
    #[gpui::test]
    fn a_drag_lands_while_a_pane_prints(cx: &mut TestAppContext) {
        use crate::ui::app::test_window::drag;

        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        let ids = app.update(&mut vcx, |app, cx| {
            let ids = ["/w/a", "/w/b", "/w/c"].map(|dir| folder(app, dir, cx));
            for (i, id) in ids.into_iter().enumerate() {
                app.set_tab_group(i, Some(id), cx);
            }
            cx.notify();
            ids
        });
        vcx.run_until_parked();
        let (from, to) = app.read_with(&vcx, |app, _| {
            let slots = app.sidebar_slots.borrow();
            let header = gpui::point(slots[0].center().x, slots[0].top() - px(HEADER_HEIGHT / 2.));
            (header, slots[2].bottom_right())
        });
        let pane = app.read_with(&vcx, |app, _| {
            app.tabs[0].pane.leaves()[0].terminal().unwrap().clone()
        });
        // Twice, since the first frame after a move has no panels to keep.
        drag(&mut vcx, from, to, true, |window, cx| {
            pane.update(cx, |v, cx| v.woken(cx));
            window.draw(cx).clear();
            cx.background_executor()
                .advance_clock(std::time::Duration::from_millis(17));
            pane.update(cx, |v, cx| v.woken(cx));
        });
        app.read_with(&vcx, |app, _| {
            let pinned: Vec<_> = app.sidebar_groups.pinned.iter().map(|g| g.id).collect();
            assert_eq!(pinned, [ids[1], ids[2], ids[0]]);
        });
    }

    /// A menu that names a group, or a drag over one, can outlive it.
    #[gpui::test]
    fn moving_a_tab_to_a_deleted_group_leaves_it_where_it_is(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            let kept = folder(app, "/w/kept", cx);
            let deleted = folder(app, "/w/deleted", cx);
            app.set_tab_group(0, Some(kept), cx);
            app.delete_group(deleted, cx);

            app.move_tab_to(0, GroupKey::Pinned(deleted), cx);
            assert_eq!(app.tabs[0].group.get(), Some(kept), "from the menu");

            let tab = app.tabs[0].tree_id.get();
            app.regroup_tab(tab, reorder::Regroup::Into(deleted), cx);
            assert_eq!(app.tabs[0].group.get(), Some(kept), "dropped on it");
        });
    }

    /// Pinning an auto group keeps the tabs in it now, keeps its fold, and —
    /// for a repo — keeps its folder, so tabs walking in later join too.
    #[gpui::test]
    fn pinning_an_auto_group_keeps_its_tabs_and_its_folder(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);

        app.update(&mut vcx, |app, cx| {
            plant_repo(app, 0, "/w/alpha", "/w/alpha", cx);
            plant_repo(app, 1, "/w/alpha/src", "/w/alpha", cx);
            plant_repo(app, 2, "/w/beta", "/w/beta", cx);
            app.toggle_sidebar_group(repo("/w/alpha").as_ref(), cx);
            cx.notify();
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            app.pin_auto_group(AutoKey::Repo(PathBuf::from("/w/alpha")), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let group = app.sidebar_groups.pinned.first().expect("pinned");
            assert_eq!(group.folder.as_deref(), Some("/w/alpha"));
            assert!(group.collapsed, "the fold came along");
            assert!(app.sidebar_groups.auto_collapsed.is_empty());
            assert_eq!(app.tabs[0].group.get(), Some(group.id));
            assert_eq!(app.tabs[1].group.get(), Some(group.id));
            assert_eq!(app.tabs[2].group.get(), None, "beta stays auto");
        });
    }

    /// Moving a tab into an auto group pins that group, in one edit: the
    /// group's own tabs and the moved one end up in a single folder group.
    #[gpui::test]
    fn moving_a_tab_into_an_auto_group_pins_it_with_the_tab(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        let r = AutoKey::Repo(PathBuf::from("/w/r"));
        app.update(&mut vcx, |app, cx| {
            for i in 0..2 {
                *app.tabs[i].auto_group.borrow_mut() = Some(r.clone());
            }
            *app.tabs[2].auto_group.borrow_mut() = Some(AutoKey::Repo(PathBuf::from("/w/s")));
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            app.move_tab_to(2, GroupKey::Auto(r.clone()), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let [group] = app.sidebar_groups.pinned.as_slice() else {
                panic!("exactly one pinned group: {:?}", app.sidebar_groups.pinned);
            };
            assert_eq!(group.folder.as_deref(), Some("/w/r"));
            for i in 0..3 {
                assert_eq!(app.tabs[i].group.get(), Some(group.id), "tab {i}");
            }
            let keys = app.sidebar_group_keys(cx);
            assert!(
                !keys.contains(&Some(GroupKey::Auto(r.clone()))),
                "r is no longer an auto group"
            );
        });
    }

    /// A tab dragged out of a folder group while still in the repo is drawn
    /// under the repo's auto group, beside the folder group keeping the same
    /// directory. Moving a tab into that auto group joins the kept group
    /// rather than pinning the folder a second time.
    #[gpui::test]
    fn moving_into_an_auto_group_whose_folder_is_kept_joins_the_kept_group(
        cx: &mut TestAppContext,
    ) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        let r = AutoKey::Repo(PathBuf::from("/w/r"));
        let kept = PinnedGroup::folder(Path::new("/w/r"));
        let id = kept.id;
        app.update(&mut vcx, |app, cx| {
            app.sidebar_groups.pinned.push(kept);
            app.tabs[0].group.set(Some(id));
            for i in 0..2 {
                *app.tabs[i].auto_group.borrow_mut() = Some(r.clone());
            }
            *app.tabs[2].auto_group.borrow_mut() = Some(AutoKey::Repo(PathBuf::from("/w/s")));
            cx.notify();
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            assert!(
                app.sidebar_group_keys(cx)
                    .contains(&Some(GroupKey::Auto(r.clone()))),
                "tab 1 is drawn under the repo's auto group"
            );
            app.move_tab_to(2, GroupKey::Auto(r.clone()), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let [group] = app.sidebar_groups.pinned.as_slice() else {
                panic!("still one pinned group: {:?}", app.sidebar_groups.pinned);
            };
            assert_eq!(group.id, id);
            for i in 0..3 {
                assert_eq!(app.tabs[i].group.get(), Some(id), "tab {i}");
            }
        });
    }

    /// A pinned group with no tabs is still drawn — it is kept until it is
    /// deleted — while an auto group with none simply is not there.
    #[gpui::test]
    fn an_empty_pinned_group_still_has_a_section(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            let work = label(app, "work", cx);
            let keys = app.sidebar_group_keys(cx);
            let sections = sidebar_sections(&keys, &app.sidebar_groups);
            assert_eq!(sections[0].key, Some(GroupKey::Pinned(work)));
            assert!(sections[0].tabs.is_empty());
        });
    }

    #[gpui::test]
    fn folding_a_group_takes_its_rows_off_the_sidebar(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        let alpha = AutoKey::Repo(PathBuf::from("/w/alpha"));
        let beta = AutoKey::Repo(PathBuf::from("/w/beta"));

        app.update(&mut vcx, |app, cx| {
            for (i, root) in [(0, &alpha), (1, &alpha), (2, &beta)] {
                *app.tabs[i].auto_group.borrow_mut() = Some(root.clone());
            }
            app.active = 2;
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!(
                (0..3).all(|i| drawn(app, i)),
                "every row is on screen before anything is folded"
            );
        });

        let alpha_key = GroupKey::Auto(alpha.clone());
        app.update(&mut vcx, |app, cx| {
            app.toggle_sidebar_group(Some(&alpha_key), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!(
                !drawn(app, 0) && !drawn(app, 1),
                "the folded group's rows left no rectangle behind"
            );
            assert!(drawn(app, 2), "the group next to it is untouched");
            assert_eq!(
                app.sidebar_groups.auto_collapsed,
                vec![alpha.clone()],
                "the fold is kept with the workspace, where the next launch reads it"
            );
        });

        app.update(&mut vcx, |app, cx| {
            app.toggle_sidebar_group(Some(&alpha_key), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!((0..3).all(|i| drawn(app, i)), "unfolding brings them back");
            assert!(
                app.sidebar_groups.auto_collapsed.is_empty(),
                "and takes the entry back out rather than piling up"
            );
        });
    }

    /// A middle click closes the row under it, wherever on the row it lands,
    /// and leaves the others and the active tab alone.
    #[gpui::test]
    fn a_middle_click_closes_the_row_under_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        vcx.run_until_parked();

        let (row, kept) = app.update(&mut vcx, |app, _| {
            assert!(drawn(app, 1), "the row is on screen to be clicked");
            let kept = [app.tabs[0].tree_id.get(), app.tabs[2].tree_id.get()];
            (app.sidebar_slots.borrow()[1], kept)
        });
        vcx.simulate_mouse_down(row.center(), MouseButton::Middle, gpui::Modifiers::none());
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let left: Vec<_> = app.tabs.iter().map(|t| t.tree_id.get()).collect();
            assert_eq!(left, kept, "only the middle-clicked tab is gone");
            assert_eq!(app.active, 0, "the active tab stays active");
        });
    }

    #[gpui::test]
    fn a_search_outranks_a_fold(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        let alpha = AutoKey::Repo(PathBuf::from("/w/alpha"));

        app.update(&mut vcx, |app, cx| {
            for i in 0..2 {
                *app.tabs[i].auto_group.borrow_mut() = Some(alpha.clone());
            }
            app.toggle_sidebar_group(Some(&GroupKey::Auto(alpha.clone())), cx);
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, _| {
            assert!(!drawn(app, 1), "folded, so the row is not drawn");
        });

        // Whatever the row is actually showing — the label is derived from the
        // test process's cwd, and this has to be a query that matches it.
        app.update_in(&mut vcx, |app, window, cx| {
            let label = app.tab_label(&app.tabs[1], 1, Some(window), cx).to_string();
            app.sidebar_search.update(cx, |state, cx| {
                state.set_value(&label, window, cx);
            });
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!(
                drawn(app, 1),
                "a row a query matches has to show, fold or no fold"
            );
        });
    }

    /// A fold hides every row the group has, the active one included. The
    /// alternative — leaving the active row on screen under a shut chevron,
    /// with the header counting rows that are not drawn — looks like a list
    /// that failed to load, which is what folding a group you are working in
    /// used to produce.
    #[gpui::test]
    fn a_fold_hides_the_active_row_too(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        let alpha = GroupKey::Auto(AutoKey::Repo(PathBuf::from("/w/alpha")));

        app.update(&mut vcx, |app, cx| {
            for i in 0..2 {
                *app.tabs[i].auto_group.borrow_mut() = alpha.auto().cloned();
            }
            app.active = 0;
            app.toggle_sidebar_group(Some(&alpha), cx);
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!(!drawn(app, 0), "the active row folds away with the rest");
            assert!(!drawn(app, 1), "and so does everything else in the group");
        });

        app.update(&mut vcx, |app, cx| {
            app.toggle_sidebar_group(Some(&alpha), cx)
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert!((0..2).all(|i| drawn(app, i)), "unfolding brings both back");
        });
    }
    /// The divider stands between kept and derived groups, so it is there
    /// exactly when something is kept — and it is recorded, because a tab
    /// dropped below it leaves its pinned group.
    #[gpui::test]
    fn the_divider_is_drawn_once_something_is_pinned(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        app.update(&mut vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        app.update(&mut vcx, |app, _| {
            assert!(app.sidebar_divider.get().is_none(), "nothing kept, no line");
        });

        app.update(&mut vcx, |app, cx| {
            label(app, "work", cx);
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, _| {
            assert!(app.sidebar_divider.get().is_some(), "kept, so a line");
        });
    }

    /// An empty pinned group stays on screen, and takes drops like any other:
    /// its block is recorded where a dragged tab looks for somewhere to land.
    #[gpui::test]
    fn an_empty_pinned_group_is_drawn_and_takes_drops(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let work = app.update(&mut vcx, |app, cx| label(app, "work", cx));
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            let landing = app.sidebar_group_slots.borrow();
            let block = landing
                .iter()
                .find(|(id, _)| *id == work)
                .expect("the empty group was drawn");
            assert!(block.1.size.height > px(0.));
        });
    }

    /// Pinned headers are ordered by hand; a drag lands as a new order for
    /// the list, not for the tabs.
    #[gpui::test]
    fn a_pinned_drag_reorders_the_groups_not_the_tabs(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        app.update(&mut vcx, |app, cx| {
            let (a, b, c) = (
                label(app, "a", cx),
                label(app, "b", cx),
                label(app, "c", cx),
            );
            app.set_tab_group(0, Some(a), cx);
            app.set_tab_group(1, Some(c), cx);
            let tabs: Vec<_> = app.tabs.iter().map(|t| t.tree_id.get()).collect();
            app.apply_pinned_order(&[2, 0, 1], cx);
            assert_eq!(
                app.pinned_group_names()
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>(),
                vec![c, a, b]
            );
            assert_eq!(
                app.tabs.iter().map(|t| t.tree_id.get()).collect::<Vec<_>>(),
                tabs,
                "the tabs stayed where they were"
            );
            // An order that is not a permutation of the list changes nothing.
            app.apply_pinned_order(&[0, 1], cx);
            assert_eq!(app.sidebar_groups.pinned.len(), 3);
        });
    }

    /// "New Tab" on a pinned group opens a tab in it — joining outright,
    /// without waiting for a cwd to walk in, since a label group has nothing
    /// to walk into.
    #[gpui::test]
    fn a_label_group_can_be_filled_from_its_header(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let before = app.update(&mut vcx, |app, _| app.tabs.len());
        let work = app.update_in(&mut vcx, |app, window, cx| {
            let work = label(app, "work", cx);
            app.new_tab_in_group(GroupKey::Pinned(work), window, cx);
            work
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            // A harness without a daemon may refuse to spawn; when it does
            // open one, it has to be in the group.
            if app.tabs.len() > before {
                assert_eq!(app.tabs[app.active].group.get(), Some(work));
            }
        });
    }

    /// Clearing a folder keeps the name the header was showing: a folder
    /// group nobody renamed reads its folder's name, and would read nothing
    /// once the folder is gone.
    #[gpui::test]
    fn clearing_a_folder_keeps_the_name_it_was_showing(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            let tty7 = folder(app, "/w/tty7", cx);
            app.set_group_folder(tty7, None, cx);
            let group = app.sidebar_groups.get(tty7).expect("still pinned");
            assert_eq!(group.folder, None);
            assert_eq!(group.given_name(), Some("tty7"));
            app.set_group_folder(tty7, Some(PathBuf::from("/w/else")), cx);
            let group = app.sidebar_groups.get(tty7).expect("still pinned");
            assert_eq!(group.folder.as_deref(), Some("/w/else"));
            assert_eq!(group.given_name(), Some("tty7"), "a set name stays");
        });
    }
    /// A folder dropped from Finder is pinned; a file is let fall, and a
    /// folder already pinned is not pinned twice.
    #[gpui::test]
    fn a_dropped_folder_is_pinned_and_a_dropped_file_is_not(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, "x").expect("write");

        app.update(&mut vcx, |app, cx| {
            let paths = [dir.path().to_path_buf(), file.clone()];
            app.pin_dropped_folders(&paths, cx);
            app.pin_dropped_folders(&paths, cx);
            let folders: Vec<_> = app
                .sidebar_groups
                .pinned
                .iter()
                .map(|g| g.folder.clone())
                .collect();
            assert_eq!(
                folders,
                vec![Some(dir.path().to_string_lossy().into_owned())]
            );
        });
    }

    /// The palette's "New Group" makes an empty pinned group and opens its
    /// name for typing.
    #[gpui::test]
    fn the_palette_makes_an_empty_group_ready_to_name(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            app.new_empty_group(window, cx);
            let id = app.sidebar_groups.pinned[0].id;
            assert_eq!(app.group_rename.as_ref().map(|r| r.group), Some(id));
            assert!(app.tabs.iter().all(|t| t.group.get().is_none()));
            let kinds: Vec<_> = app
                .search_actions(window, cx)
                .into_iter()
                .map(|c| c.kind)
                .collect();
            assert!(kinds.contains(&crate::ui::search::CommandKind::NewGroup));
            assert!(
                kinds.contains(&crate::ui::search::CommandKind::OpenFolderAsGroup),
                "a workspace on this computer can pick a folder"
            );
        });
    }

    /// Groups that arrive from another window, or from the machine at launch,
    /// are not folders this window's tabs walked into. A tab sitting in one —
    /// here, one that was dragged out of it — stays where it is.
    #[gpui::test]
    fn groups_arriving_from_elsewhere_pull_no_tab_in(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update(&mut vcx, |app, cx| {
            plant_repo(app, 0, "/w/probed/sub", "/w/probed", cx);
            cx.notify();
        });
        vcx.run_until_parked();
        app.update(&mut vcx, |app, cx| {
            let mut groups = WorkspaceGroups::default();
            groups
                .pinned
                .push(PinnedGroup::folder(Path::new("/w/probed")));
            app.adopt_sidebar_groups(groups, cx);
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, _| {
            assert_eq!(app.tabs[0].group.get(), None);
        });
    }

    /// A tab restored from the tree is drawn in the auto group it last had
    /// before any probe has answered — the launch no longer parks every tab
    /// in Ungrouped — and the live answer, once it lands, wins and becomes
    /// the new hint. A hint never outranks a pinned group.
    #[gpui::test]
    fn a_restored_tab_is_drawn_from_its_hint_until_a_probe_answers(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        app.update(&mut vcx, |app, cx| {
            for i in 0..2 {
                let pane = std::mem::replace(&mut app.tabs[i].pane, crate::ui::pane::Pane::Empty);
                let tree = tty7_core::core::machine::Tab {
                    id: app.tabs[i].tree_id.get(),
                    name: None,
                    group: None,
                    last_auto: Some(AutoKey::Repo(PathBuf::from("/w/alpha"))),
                    root: tty7_core::core::machine::PaneNode::Leaf { pane: 1 },
                    hibernated: false,
                };
                app.tabs[i] = crate::ui::app::Tab::from_tree(&tree, pane);
            }
            let work = label(app, "work", cx);
            app.tabs[1].group.set(Some(work));
            let keys = app.sidebar_group_keys(cx);
            assert_eq!(
                keys[0],
                repo("/w/alpha"),
                "drawn from the hint, no probe yet"
            );
            assert_eq!(
                keys[1],
                Some(GroupKey::Pinned(work)),
                "a pinned group outranks any hint"
            );
            plant_repo(app, 0, "/w/beta/src", "/w/beta", cx);
            cx.notify();
        });
        vcx.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            assert_eq!(
                app.sidebar_group_keys(cx)[0],
                repo("/w/beta"),
                "the probe wins"
            );
            let (desired, _, _) = crate::ui::tree_sync::desired_tabs(app, cx);
            assert_eq!(
                desired[0].last_auto,
                Some(AutoKey::Repo(PathBuf::from("/w/beta"))),
                "and is what goes up as the next launch's hint"
            );
        });
    }

    /// A header's pin and "+" are 24px targets though the header is 22px,
    /// and take a press while faded out: the pointer has not been over the
    /// header yet, so the buttons are at zero opacity when the click lands.
    #[gpui::test]
    fn header_buttons_are_full_size_targets_that_take_a_press(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        let alpha = AutoKey::Repo(PathBuf::from("/w/alpha"));
        app.update(&mut vcx, |app, cx| {
            for i in 0..2 {
                *app.tabs[i].auto_group.borrow_mut() = Some(alpha.clone());
            }
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let min = px(crate::ui::tab_strip::MIN_TARGET);
        let pin = vcx
            .debug_bounds("sidebar-group-pin-0")
            .expect("an auto group's header draws a pin button");
        let add = vcx
            .debug_bounds("sidebar-group-add-0")
            .expect("and a new-tab button");
        for (name, b) in [("pin", pin), ("+", add)] {
            assert!(
                b.size.width >= min && b.size.height >= min,
                "the {name} button is a {:?} target, under the 24px floor",
                b.size
            );
        }

        vcx.simulate_click(pin.center(), gpui::Modifiers::none());
        vcx.run_until_parked();
        app.update(&mut vcx, |app, _| {
            assert!(
                app.sidebar_groups
                    .pinned
                    .iter()
                    .any(|g| g.folder.as_deref() == Some("/w/alpha")),
                "a press on the faded pin keeps the group"
            );
        });
    }

    /// Double-clicking a row opens the same rename box the context menu does,
    /// on that row's tab. The box has to survive the click that opened it: a
    /// focus left behind on the terminal would blur it shut straight away.
    #[gpui::test]
    fn double_clicking_a_row_renames_its_tab(cx: &mut TestAppContext) {
        use crate::ui::app::test_window::double_click;
        use gpui::Focusable;

        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        vcx.simulate_resize(gpui::size(px(1200.), px(800.)));
        vcx.run_until_parked();

        let (row, id) = app.update(&mut vcx, |app, _| {
            assert!(drawn(app, 1), "the sidebar row is on screen to click");
            assert!(app.renaming.is_none());
            (app.sidebar_slots.borrow()[1], app.tabs[1].tree_id.get())
        });
        double_click(&mut vcx, row.center());

        app.update_in(&mut vcx, |app, window, cx| {
            assert_eq!(app.active, 1, "the first click put the tab on screen");
            let renaming = app.renaming.as_ref().expect("the second opened a rename");
            assert_eq!(renaming.tab, id, "on the row that was clicked");
            assert!(
                renaming.input.focus_handle(cx).is_focused(window),
                "with the box focused for typing"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_shift_moves_only_rows_out_of_view() {
        let view = (px(100.), px(400.));
        // On screen, or cut by an edge: a click there scrolls nothing.
        assert_eq!(reveal_shift((px(200.), px(230.)), px(0.), view), px(0.));
        assert_eq!(reveal_shift((px(90.), px(120.)), px(0.), view), px(0.));
        assert_eq!(reveal_shift((px(390.), px(420.)), px(0.), view), px(0.));
        // Above: its top lands on the top edge.
        assert_eq!(reveal_shift((px(10.), px(40.)), px(0.), view), px(90.));
        // Below: its bottom lands on the bottom edge.
        assert_eq!(reveal_shift((px(500.), px(530.)), px(0.), view), px(-130.));
    }

    #[test]
    fn a_first_row_revealed_from_above_brings_its_header() {
        let view = (px(100.), px(400.));
        // The header's top, not the row's, lands on the top edge.
        assert_eq!(reveal_shift((px(10.), px(40.)), px(23.), view), px(113.));
        // A header half under the top edge, row on screen: still nothing.
        assert_eq!(reveal_shift((px(110.), px(140.)), px(23.), view), px(0.));
        // Below: the header is already above the row, only the bottom counts.
        assert_eq!(reveal_shift((px(500.), px(530.)), px(23.), view), px(-130.));
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    /// The auto group keyed on repo root `s`.
    fn g(s: &str) -> GroupKey {
        GroupKey::Auto(AutoKey::Repo(p(s)))
    }

    fn host(s: &str) -> GroupKey {
        GroupKey::Auto(AutoKey::SshHost(s.into()))
    }

    fn none() -> WorkspaceGroups {
        WorkspaceGroups::default()
    }

    /// Two machines' `/home/ubuntu` are two directories: each host gets a
    /// group of its own, named for the host.
    #[test]
    fn ssh_tabs_on_two_hosts_land_in_two_groups() {
        let keys = [
            Some(host("ubuntu@alpha")),
            Some(host("ubuntu@beta")),
            Some(host("ubuntu@alpha")),
        ];
        let sections = sidebar_sections(&keys, &none());
        let shape: Vec<(Option<String>, Vec<usize>)> =
            sections.into_iter().map(|s| (s.name, s.tabs)).collect();
        assert_eq!(
            shape,
            vec![
                (Some("ubuntu@alpha".into()), vec![0, 2]),
                (Some("ubuntu@beta".into()), vec![1]),
            ]
        );
    }

    #[test]
    fn a_shell_that_sshd_onward_groups_by_host_and_wsl_does_not() {
        use crate::daemon::protocol::{RemoteContext, RemoteKind};
        let ctx = |kind| RemoteContext {
            kind,
            argv: vec![],
            target: "u@h".into(),
        };
        assert_eq!(
            ssh_host(Some(&ctx(RemoteKind::Ssh))).as_deref(),
            Some("u@h")
        );
        assert_eq!(
            ssh_host(Some(&ctx(RemoteKind::NativeSsh))).as_deref(),
            Some("u@h")
        );
        assert_eq!(ssh_host(Some(&ctx(RemoteKind::Wsl))), None);
        assert_eq!(ssh_host(None), None);
    }

    #[test]
    fn sections_order_groups_by_first_appearance_ungrouped_last() {
        let keys = vec![
            Some(g("/w/beta")),
            None,
            Some(g("/w/alpha")),
            Some(g("/w/beta")),
        ];
        let sections = sidebar_sections(&keys, &none());
        let shape: Vec<(Option<GroupKey>, Option<String>, Vec<usize>)> = sections
            .into_iter()
            .map(|s| (s.key, s.name, s.tabs))
            .collect();
        assert_eq!(
            shape,
            vec![
                (Some(g("/w/beta")), Some("beta".into()), vec![0, 3]),
                (Some(g("/w/alpha")), Some("alpha".into()), vec![2]),
                (None, Some("Ungrouped".into()), vec![1]),
            ]
        );

        let flat = sidebar_sections(&[None, None], &none());
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].name, None);
        assert_eq!(flat[0].tabs, vec![0, 1]);
    }

    /// Pinned groups come first, in the order the user gave them, whatever
    /// order their tabs are in — and an empty one keeps its place.
    #[test]
    fn pinned_groups_lead_in_their_own_order_empty_or_not() {
        let mut groups = none();
        let (a, b, c) = (
            PinnedGroup::label("a"),
            PinnedGroup::folder(Path::new("/w/b")),
            PinnedGroup::label("c"),
        );
        groups.pinned = vec![a.clone(), b.clone(), c.clone()];
        let keys = vec![
            Some(g("/w/r")),
            Some(GroupKey::Pinned(c.id)),
            Some(GroupKey::Pinned(a.id)),
            None,
        ];
        let sections = sidebar_sections(&keys, &groups);
        let shape: Vec<(Option<String>, Vec<usize>)> =
            sections.into_iter().map(|s| (s.name, s.tabs)).collect();
        assert_eq!(
            shape,
            vec![
                (Some("a".into()), vec![2]),
                (Some("b".into()), vec![]),
                (Some("c".into()), vec![1]),
                (Some("r".into()), vec![0]),
                (Some("Ungrouped".into()), vec![3]),
            ]
        );
    }

    /// "Move to Group" offers every group the sidebar draws — auto groups
    /// too, not just the pinned ones — in sidebar order.
    #[test]
    fn move_targets_list_every_sidebar_group_in_order() {
        let mut groups = none();
        let work = PinnedGroup::label("work");
        groups.pinned = vec![work.clone()];
        let keys = vec![
            Some(g("/w/r")),
            Some(GroupKey::Pinned(work.id)),
            Some(host("u@h")),
            None,
        ];
        let shape = |index| -> Vec<(GroupKey, String, bool)> {
            move_targets(&keys, &groups, index)
                .into_iter()
                .map(|m| (m.key, m.name, m.checked))
                .collect()
        };
        assert_eq!(
            shape(0),
            vec![
                (GroupKey::Pinned(work.id), "work".into(), false),
                (g("/w/r"), "r".into(), true),
                (host("u@h"), "u@h".into(), false),
            ]
        );
        let checked = |index| -> Vec<bool> { shape(index).into_iter().map(|m| m.2).collect() };
        assert_eq!(checked(1), vec![true, false, false]);
        assert_eq!(
            checked(3),
            vec![false, false, false],
            "an ungrouped tab is in none"
        );
        assert!(move_targets(&[None], &none(), 0).is_empty());
    }

    /// With pinned groups and nothing auto-grouped below them, the rest is
    /// just the list — a header reading "Ungrouped" over all of it would be a
    /// label on nothing.
    #[test]
    fn below_pinned_groups_the_rest_needs_no_header_on_its_own() {
        let mut groups = none();
        let work = PinnedGroup::label("work");
        groups.pinned = vec![work.clone()];
        let keys = vec![Some(GroupKey::Pinned(work.id)), None];
        let sections = sidebar_sections(&keys, &groups);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[1].name, None);
        assert_eq!(sections[1].tabs, vec![1]);
    }

    /// The badge on a row and the tab ⌘N opens are two readings of one order,
    /// taken in two places. Grouping makes them diverge from `self.tabs`
    /// order — tab 3 sits in the second row here — so if they are ever read
    /// off different things, the badge names a chord that opens another tab.
    #[test]
    fn a_row_badge_names_the_chord_that_opens_that_row() {
        let keys = vec![
            Some(g("/w/beta")),
            None,
            Some(g("/w/alpha")),
            Some(g("/w/beta")),
        ];
        // What `visual_tab_order` returns for a left tab bar.
        let order: Vec<usize> = sidebar_sections(&keys, &none())
            .into_iter()
            .flat_map(|s| s.tabs)
            .collect();
        assert_eq!(order, vec![0, 3, 2, 1]);

        let mut badge_pos = vec![0usize; keys.len()];
        for (n, i) in order.iter().copied().enumerate() {
            badge_pos[i] = n;
        }
        for (row, tab) in order.iter().copied().enumerate() {
            // ActivateTabN → activate_visual(N - 1) → order[N - 1].
            let chord = tab_badge_label(badge_pos[tab]);
            let opens = order[badge_pos[tab]];
            assert_eq!(
                opens, tab,
                "row {row} badges ⌘{chord}, which opens tab {opens}"
            );
        }
    }

    #[test]
    fn reordered_rows_moves_within_the_group_only() {
        let keys = vec![
            Some(g("/w/alpha")),
            Some(g("/w/beta")),
            Some(g("/w/alpha")),
            None,
        ];
        let alpha = Some(g("/w/alpha"));
        assert_eq!(
            reordered_rows(&keys, &none(), &alpha, &[0, 2], 0, 1),
            Some(vec![2, 0, 1, 3])
        );
        assert_eq!(
            reordered_rows(&keys, &none(), &alpha, &[0, 2], 1, 0),
            Some(vec![2, 0, 1, 3])
        );
        assert_eq!(reordered_rows(&keys, &none(), &alpha, &[0, 2], 1, 1), None);
    }

    #[test]
    fn reordered_rows_leaves_filtered_out_rows_alone() {
        let keys = vec![Some(g("/w/a")), Some(g("/w/a")), Some(g("/w/a"))];
        let a = Some(g("/w/a"));
        assert_eq!(
            reordered_rows(&keys, &none(), &a, &[0, 2], 0, 1),
            Some(vec![1, 2, 0])
        );
    }

    /// A pinned group is where a tab was put, and rows move within it the
    /// same way they move within a repo group.
    #[test]
    fn rows_reorder_inside_a_pinned_group_too() {
        let mut groups = none();
        let work = PinnedGroup::label("work");
        groups.pinned = vec![work.clone()];
        let w = Some(GroupKey::Pinned(work.id));
        let keys = vec![w.clone(), Some(g("/w/beta")), w.clone()];
        assert_eq!(
            reordered_rows(&keys, &groups, &w, &[0, 2], 0, 1),
            Some(vec![2, 0, 1])
        );
    }

    #[test]
    fn regrouped_order_moves_the_group_into_the_target_slot() {
        let keys = vec![
            Some(g("/w/alpha")),
            None,
            Some(g("/w/beta")),
            Some(g("/w/alpha")),
            Some(g("/w/gamma")),
        ];
        let r = |s: &str| AutoKey::Repo(p(s));
        assert_eq!(
            regrouped_order(&keys, &r("/w/gamma"), &r("/w/alpha")),
            Some(vec![4, 0, 3, 2, 1])
        );
        assert_eq!(
            regrouped_order(&keys, &r("/w/alpha"), &r("/w/gamma")),
            Some(vec![2, 4, 0, 3, 1])
        );
    }

    #[test]
    fn regrouped_order_ignores_self_and_unknown_roots() {
        let keys = vec![Some(g("/w/alpha")), Some(g("/w/beta"))];
        let r = |s: &str| AutoKey::Repo(p(s));
        assert_eq!(regrouped_order(&keys, &r("/w/alpha"), &r("/w/alpha")), None);
        assert_eq!(regrouped_order(&keys, &r("/w/gone"), &r("/w/beta")), None);
        assert_eq!(regrouped_order(&keys, &r("/w/alpha"), &r("/w/gone")), None);
    }

    #[test]
    fn reordered_pinned_moves_a_header_among_the_ones_shown() {
        let ids: Vec<GroupId> = (0..4).map(|_| GroupId::new()).collect();
        // All four shown: dragging the first onto the third.
        assert_eq!(reordered_pinned(&ids, &ids, 0, 2), Some(vec![1, 2, 0, 3]));
        assert_eq!(reordered_pinned(&ids, &ids, 3, 0), Some(vec![3, 0, 1, 2]));
        assert_eq!(reordered_pinned(&ids, &ids, 1, 1), None);
        // A search hides the second; it keeps its place.
        let shown = [ids[0], ids[2], ids[3]];
        assert_eq!(reordered_pinned(&ids, &shown, 2, 0), Some(vec![3, 0, 1, 2]));
    }

    /// A header with a long branch on it used to leave the heading as `DEL…`
    /// while the branch kept thirty characters. The name is the group; the
    /// branch is what it happens to be sitting on, and it may take at most
    /// half the line before the heading starts paying for it.
    #[test]
    fn a_long_branch_takes_half_the_header_and_no_more() {
        let avail = 200.;
        assert_eq!(header_name_avail(avail, Some(400.)), 100.);
        assert_eq!(header_name_avail(avail, Some(100.)), 100.);
    }

    #[test]
    fn a_short_branch_leaves_the_heading_the_rest_of_the_header() {
        assert_eq!(header_name_avail(200., Some(40.)), 160.);
        assert_eq!(header_name_avail(200., None), 200.);
    }

    /// Even a header narrow enough that the branch's half swallows the line
    /// keeps a readable stub of the name, rather than eliding it away.
    #[test]
    fn the_heading_keeps_a_floor_on_a_narrow_sidebar() {
        assert_eq!(header_name_avail(60., Some(400.)), HEADER_NAME_FLOOR);
    }
}
