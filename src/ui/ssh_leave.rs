//! The SSH tabs of a window on another machine's workspace, and what becomes
//! of them when the window lets go of its tabs.
//!
//! An SSH tab runs from this computer, whichever window it is in. On one of
//! this computer's workspaces the layout records it, and the next window finds
//! it there. Another machine's layout has no word for a pane of this one (see
//! `tree_sync`), so in that machine's window nothing but the window itself
//! knows of the tab. Once the window shows another workspace, closes or quits,
//! the session would run on with no tab to go back to it by, and nothing but
//! the switcher's list of panes that are in no workspace to end it from. So it
//! is ended then, and asked about first.
//!
//! Leaving starts over from where it was asked for after each answer and once
//! the sessions have ended, with what was agreed to so far ([`Agreed`]): the
//! other windows, and the sessions, went on meanwhile.

use std::collections::HashSet;

use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Context, EntityId, Global, PromptLevel, Task,
    WeakEntity, Window,
};

use crate::core::config::Config;
use crate::core::session::{Session, SessionPane, WorkspaceId, WorkspaceStore};
use crate::terminal::RemoteTerminal;
use crate::terminal::view::TerminalView;
use crate::ui::app::{Tab, Tty7App, leaf_shares_the_window_daemon};
use crate::ui::code_editor::AfterUnsaved;
use crate::ui::i18n::{L10nKey, t, t_fmt, t_plural};
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::windows::WindowRegistry;
use tty7_core::core::machine::TabId;

/// How many machines the question about them lists, and how many one that is
/// about something else as well: a card does not scroll.
const LISTED: usize = 8;
const LISTED_ALONG: usize = 3;

/// An SSH session that nothing but the window it is in shows.
#[derive(Clone, Debug)]
pub(crate) struct SshSession {
    view: WeakEntity<TerminalView>,
    pane: u64,
    /// Its machine, as a question names it.
    machine: String,
    /// Off for a saved host that says not to be asked about.
    asks: bool,
}

/// What the user has agreed to about the sessions, for the one time that a
/// window is left, or the app: it goes along with that, and is kept nowhere.
#[derive(Clone, Debug, Default)]
pub(crate) struct Agreed {
    /// Named by a question, so that they may be ended.
    to_end: Vec<SshSession>,
    /// The server did not say that these have ended, and they are to be left
    /// even so.
    given_up: Vec<SshSession>,
}

/// Which windows let go of their tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leaves {
    ThisWindow,
    /// All of them: the app quits.
    Every,
}

#[derive(Default)]
struct Endings {
    /// The windows that sessions are being ended for right now: every window
    /// there is when the app quits. It takes a few seconds at most, and if some
    /// may be left it lasts until that is asked about. None of the windows is
    /// left for anything else meanwhile, and none asks about files, for a
    /// second question would answer the first with nothing.
    under_way: HashSet<EntityId>,
    /// What waits until there are none.
    waiting: Vec<Box<dyn FnOnce(&mut App)>>,
}

impl Global for Endings {}

/// Leaves again, from the start. Given the app and not a window: the one it
/// began in can have been closed by force.
type Again = Box<dyn FnOnce(Agreed, &mut App)>;

impl Agreed {
    /// `then`, taking the consent of the question that stands before it along,
    /// for that question to say so.
    fn along(self, then: AfterUnsaved) -> AfterUnsaved {
        match self.to_end.is_empty() && self.given_up.is_empty() {
            true => then,
            false => AfterUnsaved::EndingSsh(self, Box::new(then)),
        }
    }

    fn covers(&self, session: &SshSession) -> bool {
        self.to_end.iter().any(|s| s.view == session.view)
    }

    fn gives_up(&self, session: &SshSession) -> bool {
        self.given_up.iter().any(|s| s.view == session.view)
    }

    /// That going on ends these as well, `None` when there are none.
    pub(crate) fn note(&self) -> Option<String> {
        let machines = machines(&self.to_end, LISTED_ALONG);
        (!self.to_end.is_empty()).then(|| {
            t_plural(
                L10nKey::SshLeaveNote,
                self.to_end.len(),
                &[("machines", &machines)],
            )
        })
    }

    /// `body`, with [`Self::note`] under it.
    fn noted_under(&self, body: &str) -> String {
        match self.note() {
            Some(note) => format!("{body}\n\n{note}"),
            None => body.to_string(),
        }
    }
}

/// One line per machine, with the number of sessions on it past the first.
fn machines(sessions: &[SshSession], listed: usize) -> String {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for session in sessions {
        match counted.iter_mut().find(|(m, _)| *m == session.machine) {
            Some((_, n)) => *n += 1,
            None => counted.push((&session.machine, 1)),
        }
    }
    let mut lines: Vec<String> = counted
        .iter()
        .take(listed)
        .map(|(machine, n)| match n {
            1 => machine.to_string(),
            n => format!("{machine} ×{n}"),
        })
        .collect();
    if counted.len() > listed {
        lines.push("…".into());
    }
    lines.join("\n")
}

/// The name a connection goes by, and its address where that says more.
fn machine_of(spec: &crate::daemon::protocol::NativeSshSpec) -> String {
    let address = tty7_core::core::ssh_profile::SshProfile {
        host: spec.host.clone(),
        user: spec.user.clone(),
        port: spec.port,
        ..Default::default()
    }
    .connect_string();
    match spec.display_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() && name != address => format!("{name} ({address})"),
        _ => address,
    }
}

/// Whether the host this was opened from says not to be asked about. The
/// setting for all hosts does not count here: it is off unless turned on, and
/// is about closing a tab, which ends just what one points at.
fn is_not_asked_about(spec: &crate::daemon::protocol::NativeSshSpec, cx: &App) -> bool {
    spec.profile_id
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .and_then(|id| {
            let hosts = &cx.global::<Config>().ssh_profiles;
            hosts.iter().find(|p| p.id == id)?.warn_on_close
        })
        == Some(false)
}

/// The sessions that end along with `workspace`, and `detail` naming them.
pub(crate) fn noted_for(cx: &mut App, workspace: WorkspaceId, detail: String) -> (String, Agreed) {
    let agreed = Agreed {
        to_end: WindowRegistry::app_for(cx, workspace)
            .and_then(|app| app.upgrade())
            .map(|app| app.read(cx).ssh_only_here(cx))
            .unwrap_or_default(),
        ..Agreed::default()
    };
    (agreed.noted_under(&detail), agreed)
}

/// End the sessions in `workspace`'s window before `end` closes it or gives it
/// another workspace, and carry `end` out after that. `false` when it has none.
pub(crate) fn ends_first_in(
    cx: &mut App,
    workspace: WorkspaceId,
    end: fn(&mut App, WorkspaceId),
    agreed: Agreed,
) -> bool {
    let window = WindowRegistry::window_for(cx, workspace);
    let app = WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade());
    let (Some(window), Some(app)) = (window, app) else {
        return false;
    };
    window
        .update(cx, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.ends_ssh_first(Leaves::ThisWindow, agreed, window, cx, move |agreed, cx| {
                    crate::ui::windows::end_workspace_agreed(cx, workspace, end, agreed)
                })
            })
        })
        .unwrap_or(false)
}

/// Whether sessions are being ended for some window. If so `then` runs once
/// they have been: for what is not the business of one window, which a quit
/// and the end of a workspace are not, and must not come to nothing.
pub(crate) fn waits_for_an_ending(cx: &mut App, then: impl FnOnce(&mut App) + 'static) -> bool {
    let endings = cx.default_global::<Endings>();
    let waits = !endings.under_way.is_empty();
    if waits {
        endings.waiting.push(Box::new(then));
    }
    waits
}

/// Run what waited, if this was the last of the endings.
fn go_on_waiting(cx: &mut App) {
    let endings = cx.default_global::<Endings>();
    if endings.under_way.is_empty() {
        for then in std::mem::take(&mut endings.waiting) {
            then(cx);
        }
    }
}

/// `go_on` in this window, and nothing once it is gone.
pub(crate) fn in_this_window(
    window: &Window,
    cx: &Context<Tty7App>,
    go_on: impl FnOnce(&mut Tty7App, Agreed, &mut Window, &mut Context<Tty7App>) + 'static,
) -> impl FnOnce(Agreed, &mut App) + 'static {
    // Not `app.update_in`: that is the window that drew the app last, which
    // can be the settings window.
    let (window, app) = (window.window_handle(), cx.weak_entity());
    move |agreed, cx| {
        let _ = window.update(cx, |_, window, cx| {
            app.update(cx, |app, cx| go_on(app, agreed, window, cx))
        });
    }
}

/// Tell the user that the server did not say that `left` have ended. Whoever
/// goes on, which is answer 0, knows what may be left; whoever does not still
/// has the tabs. Returns once it is asked, with the answer that is to come, and
/// `None` when the window is gone: its tabs are too.
async fn ask_about_ssh_left(
    left: &[SshSession],
    window: AnyWindowHandle,
    cx: &mut AsyncApp,
) -> Option<Task<Option<usize>>> {
    // One raised meanwhile goes first: a second one would answer it with
    // nothing.
    while window
        .update(cx, |_, window, cx| {
            crate::ui::prompt::is_open_in(window, cx)
        })
        .ok()?
    {
        let a_moment = std::time::Duration::from_millis(100);
        cx.background_executor().timer(a_moment).await;
    }
    let title = t_plural(L10nKey::SshLeaveLeftTitle, left.len(), &[]);
    let body = t_fmt(
        L10nKey::SshLeaveLeftBody,
        &[("machines", &machines(left, LISTED))],
    );
    window
        .update(cx, |_, window, cx| {
            let answer = window.prompt(
                PromptLevel::Warning,
                &title,
                Some(&body),
                &crate::ui::confirm_answers(t(L10nKey::SshLeaveGoOnAnyway), t(L10nKey::Cancel)),
                cx,
            );
            cx.spawn(async move |_| answer.await.ok())
        })
        .ok()
}

impl Tty7App {
    /// The SSH sessions that run on with nothing showing them once this window
    /// lets go of its tabs.
    ///
    /// None whose link is gone. Its session has ended, or another client has
    /// it, and after a restart of the server its number can be another pane's.
    /// And none that a workspace of this computer holds: the CLI can put a pane
    /// that is in no workspace into one, whatever window shows it.
    pub(crate) fn ssh_only_here(&self, cx: &App) -> Vec<SshSession> {
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        if leaf_shares_the_window_daemon(remote, true) {
            return Vec::new();
        }
        let held = crate::ui::switcher::held_local_pane_ids(cx);
        self.tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .filter_map(|view| {
                let leaf = view.read(cx);
                let spec = leaf.ssh_spec().filter(|_| !leaf.terminal.exited)?;
                if held.contains(&leaf.pane_id) {
                    return None;
                }
                Some(SshSession {
                    view: view.downgrade(),
                    pane: leaf.pane_id,
                    machine: machine_of(&spec),
                    asks: !is_not_asked_about(&spec, cx),
                })
            })
            .collect()
    }

    fn ssh_only_in(&self, windows: Leaves, cx: &mut Context<Self>) -> Vec<SshSession> {
        let mut sessions = self.ssh_only_here(cx);
        if windows == Leaves::Every {
            let me = cx.entity_id();
            for (_, app) in WindowRegistry::open_windows(cx) {
                if let Some(app) = app.upgrade().filter(|app| app.entity_id() != me) {
                    sessions.extend(app.read(cx).ssh_only_here(cx));
                }
            }
        }
        sessions
    }

    /// The sessions that are to end before `windows` let go of their tabs.
    fn ssh_to_end(
        &self,
        windows: Leaves,
        agreed: &Agreed,
        cx: &mut Context<Self>,
    ) -> Vec<SshSession> {
        let mut sessions = self.ssh_only_in(windows, cx);
        sessions.retain(|s| !agreed.gives_up(s));
        sessions
    }

    /// Whether sessions are being ended for this window. What it is to be left
    /// for a second time can be asked for again in a moment.
    pub(crate) fn is_ending_ssh(&self, cx: &mut Context<Self>) -> bool {
        let me = cx.entity_id();
        cx.default_global::<Endings>().under_way.contains(&me)
    }

    /// What the question about unsaved files stands before, when going on from
    /// it ends SSH sessions too: that question then asks about both.
    pub(crate) fn and_ending_ssh(
        &self,
        windows: Leaves,
        agreed: Agreed,
        then: AfterUnsaved,
        cx: &mut Context<Self>,
    ) -> AfterUnsaved {
        Agreed {
            to_end: self.ssh_to_end(windows, &agreed, cx),
            ..agreed
        }
        .along(then)
    }

    /// `body`, naming the sessions a stop of the server ends.
    pub(crate) fn noting_every_ssh(&self, body: &str, cx: &mut Context<Self>) -> String {
        Agreed {
            to_end: self.ssh_only_in(Leaves::Every, cx),
            ..Agreed::default()
        }
        .noted_under(body)
    }

    /// Whether SSH sessions have to end before `windows` let go of their tabs.
    /// If so the caller stops there, and `again` starts it over: once they have
    /// been agreed to, for whatever else there is to ask to come before the
    /// first of them is ended, and once more when they have ended. Until then
    /// the caller is to do nothing; see [`Endings::under_way`].
    ///
    /// They are asked about all in one question and all by name, unless
    /// `agreed` names them already. Cancel ends none, and neither does a yes
    /// that a session started since is not part of: they are asked about again.
    pub(crate) fn ends_ssh_first(
        &mut self,
        windows: Leaves,
        agreed: Agreed,
        window: &mut Window,
        cx: &mut Context<Self>,
        again: impl FnOnce(Agreed, &mut App) + 'static,
    ) -> bool {
        let sessions = self.ssh_to_end(windows, &agreed, cx);
        if sessions.is_empty() {
            return false;
        }
        // As for a quit: a question that is up there goes first, and one
        // raised over it would answer it with nothing.
        if crate::ui::prompt::is_open_in(window, cx) {
            cx.activate(true);
            window.activate_window();
            return true;
        }
        if sessions.iter().all(|s| !s.asks || agreed.covers(s)) {
            self.end_ssh(windows, sessions, agreed, window, cx, Box::new(again));
            return true;
        }
        cx.activate(true);
        window.activate_window();
        let title = t_plural(L10nKey::SshLeaveTitle, sessions.len(), &[]);
        let body = t_fmt(
            L10nKey::SshLeaveBody,
            &[("machines", &machines(&sessions, LISTED))],
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&body),
            &crate::ui::confirm_answers(t(L10nKey::SshLeaveGoOn), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn(async move |_, cx| {
            if matches!(answer.await, Ok(0)) {
                let agreed = Agreed {
                    to_end: sessions,
                    ..agreed
                };
                cx.update(|cx| again(agreed, cx));
            }
        })
        .detach();
        true
    }

    /// `go_on` with this window letting go of its tabs: at once, or when the
    /// SSH sessions that ends have been asked about and ended.
    pub(crate) fn once_ssh_has_ended(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        self.once_ssh_has_ended_agreed(Agreed::default(), window, cx, go_on);
    }

    fn once_ssh_has_ended_agreed(
        &mut self,
        agreed: Agreed,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.is_ending_ssh(cx) {
            return;
        }
        if self.ssh_to_end(Leaves::ThisWindow, &agreed, cx).is_empty() {
            return go_on(self, window, cx);
        }
        let again = in_this_window(window, cx, |app, agreed, window, cx| {
            app.once_ssh_has_ended_agreed(agreed, window, cx, go_on)
        });
        self.ends_ssh_first(Leaves::ThisWindow, agreed, window, cx, again);
    }

    /// End `sessions`, and leave `again` once the server has none of them left.
    fn end_ssh(
        &mut self,
        windows: Leaves,
        sessions: Vec<SshSession>,
        mut agreed: Agreed,
        window: &mut Window,
        cx: &mut Context<Self>,
        again: Again,
    ) {
        let mut held: HashSet<EntityId> = HashSet::from([cx.entity_id()]);
        if windows == Leaves::Every {
            let open = WindowRegistry::open_windows(cx);
            held.extend(open.iter().map(|(_, app)| app.entity_id()));
        }
        let under_way = &mut cx.default_global::<Endings>().under_way;
        under_way.extend(held.iter().copied());
        let panes: Vec<u64> = sessions.iter().map(|s| s.pane).collect();
        let ending = cx.background_spawn(async move { RemoteTerminal::end_local_panes(&panes) });
        let window = window.window_handle();
        // The app's task and not the window's, which can be gone by then: the
        // others are not to be held up for good, and a quit goes on in one of
        // them.
        cx.spawn(async move |_, cx| {
            let left = ending.await;
            let (left, ended): (Vec<_>, Vec<_>) =
                sessions.into_iter().partition(|s| left.contains(&s.pane));
            for session in ended {
                let _ = session.view.update(cx, |view, cx| view.session_ended(cx));
            }
            let asked = match left.is_empty() {
                true => None,
                false => ask_about_ssh_left(&left, window, cx).await,
            };
            cx.update(|cx| {
                let under_way = &mut cx.default_global::<Endings>().under_way;
                under_way.retain(|window| !held.contains(window));
            });
            let goes_on = match asked {
                Some(answer) => match answer.await {
                    Some(answer) => {
                        agreed.given_up.extend(left);
                        answer == 0
                    }
                    // Not answered. That can be the window, gone after all.
                    None => window.update(cx, |_, _, _| ()).is_err(),
                },
                None => true,
            };
            cx.update(|cx| {
                if goes_on {
                    again(agreed, cx);
                }
                go_on_waiting(cx);
            });
        })
        .detach();
    }

    /// Carries on from a question about unsaved files that named the sessions
    /// in `agreed` too.
    pub(crate) fn go_on_ending_ssh(
        &mut self,
        agreed: Agreed,
        then: AfterUnsaved,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match then {
            AfterUnsaved::EndWorkspace(workspace, end) => {
                crate::ui::windows::end_workspace_agreed(cx, workspace, end, agreed)
            }
            AfterUnsaved::Quit(server) => {
                crate::ui::windows::quit_through_agreed(cx, self.workspace, server, agreed)
            }
            // The one other thing a question that names them stands before.
            _ => self.close_window_agreed(agreed, window, cx),
        }
    }

    /// The tabs to put back once this window's tabs are rebuilt from its
    /// machine, which knows nothing of the SSH panes in them. Each comes with
    /// its place, whether it was in front, and the tab its panes were split
    /// into when it was not theirs alone.
    ///
    /// None that is in `rebuilt`, the [`tabs_with_ssh`] of the rebuilt ones:
    /// its machine did record it, and it would be there twice.
    pub(crate) fn take_ssh_tabs(&mut self, rebuilt: &HashSet<TabId>, cx: &App) -> Vec<KeptTab> {
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let active = self.active;
        std::mem::take(&mut self.tabs)
            .into_iter()
            .enumerate()
            .filter_map(|(at, tab)| {
                let id = tab.tree_id.get();
                if rebuilt.contains(&id) {
                    return None;
                }
                let (ssh, others) = ssh_panes_in(&tab.pane, remote, cx);
                let focused = tab.last_focused;
                let focused = focused.filter(|id| ssh.iter().any(|s| s.entity_id() == *id));
                let mut kept = KeptTab {
                    at,
                    in_front: at == active,
                    split_into: (others > 0).then_some(id),
                    tab: match others {
                        0 => tab,
                        _ => Tab::new(side_by_side(ssh.clone())?),
                    },
                };
                kept.tab.last_focused = focused;
                (!ssh.is_empty()).then_some(kept)
            })
            .collect()
    }

    pub(crate) fn put_back_ssh_tabs(&mut self, kept: Vec<KeptTab>) {
        for KeptTab {
            at,
            in_front,
            split_into,
            tab,
        } in kept
        {
            let rebuilt = self
                .tabs
                .iter()
                .position(|t| Some(t.tree_id.get()) == split_into && !t.is_asleep());
            if let Some(at) = rebuilt {
                let rebuilt = &mut self.tabs[at];
                let pane = std::mem::replace(&mut rebuilt.pane, Pane::Empty);
                rebuilt.pane = Pane::split_node(gpui::Axis::Horizontal, 0.5, pane, tab.pane);
                rebuilt.last_focused = tab.last_focused;
                if in_front {
                    self.active = at;
                }
                continue;
            }
            let at = at.min(self.tabs.len());
            let shifts = !self.tabs.is_empty() && at <= self.active;
            self.tabs.insert(at, tab);
            if in_front {
                self.active = at;
            } else if shifts {
                self.active += 1;
            }
        }
    }

    /// The tab at `index` was closed on its machine, which ended the panes it
    /// has there. SSH panes split into it are this window's: they stay, in a
    /// tab of their own. `false` when there are none.
    pub(crate) fn keep_ssh_of_closed_tab(&mut self, index: usize, cx: &App) -> bool {
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let (ssh, _) = ssh_panes_in(&self.tabs[index].pane, remote, cx);
        let Some(pane) = side_by_side(ssh) else {
            return false;
        };
        self.tabs[index] = Tab::new(pane);
        true
    }
}

/// What [`Tty7App::take_ssh_tabs`] holds on to.
pub(crate) struct KeptTab {
    at: usize,
    in_front: bool,
    split_into: Option<TabId>,
    tab: Tab,
}

/// The tabs of `session` that have SSH panes, asleep or not.
pub(crate) fn tabs_with_ssh(session: &Session) -> HashSet<TabId> {
    fn has_ssh(layout: &SessionPane) -> bool {
        match layout {
            SessionPane::Leaf { ssh_spec, .. } => ssh_spec.is_some(),
            SessionPane::Split { a, b, .. } => has_ssh(a) || has_ssh(b),
        }
    }
    let tabs = session.tabs.iter().filter(|tab| has_ssh(&tab.pane));
    tabs.filter_map(|tab| tab.tree_id).collect()
}

/// The SSH panes among those of `pane` that its machine does not know of, and
/// how many others there are.
fn ssh_panes_in(pane: &Pane, remote: bool, cx: &App) -> (Vec<PaneSlot>, usize) {
    let (ssh, others): (Vec<_>, Vec<_>) = pane.leaves().into_iter().partition(|slot| {
        slot.terminal().is_some_and(|view| {
            !leaf_shares_the_window_daemon(remote, view.read(cx).ssh_spec().is_some())
        })
    });
    (ssh, others.len())
}

fn side_by_side(slots: Vec<PaneSlot>) -> Option<Pane> {
    slots
        .into_iter()
        .map(Pane::Leaf)
        .reduce(|a, b| Pane::split_node(gpui::Axis::Horizontal, 0.5, a, b))
}

#[cfg(test)]
mod tests;
