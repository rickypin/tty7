//! The SSH tabs of a window on another machine's workspace, and what becomes
//! of them when the window lets go of its tabs.
//!
//! An SSH tab runs from this computer, whichever window it is in. On one of
//! this computer's workspaces the layout records it, and the next window finds
//! it there. Another machine's layout has no word for a pane of this one (see
//! `tree_sync`), so in that machine's window nothing but the window itself
//! knows of the tab. Once the window shows another workspace, closes or quits,
//! the session would run on with nothing to reach or end it by. So it is ended
//! then, and asked about first.

use std::collections::HashSet;

use gpui::{App, AppContext as _, Context, EntityId, Global, PromptLevel, Window};

use crate::core::config::Config;
use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::terminal::RemoteTerminal;
use crate::ui::app::{Tab, Tty7App, leaf_shares_the_window_daemon};
use crate::ui::code_editor::AfterUnsaved;
use crate::ui::i18n::{L10nKey, t, t_fmt, t_plural};
use crate::ui::pane::{Pane, PaneSlot};
use crate::ui::windows::WindowRegistry;

/// How many machines a question lists.
const LISTED: usize = 8;

/// An SSH session that nothing but the window it is in shows.
#[derive(Clone, Debug)]
pub(crate) struct SshSession {
    view: EntityId,
    pane: u64,
    /// Its machine, as a question names it.
    machine: String,
    /// Off for a saved host that says not to be asked about.
    asks: bool,
}

/// The sessions a question has named, and that the answer to it may end.
#[derive(Clone, Debug, Default)]
pub(crate) struct Agreed(Vec<SshSession>);

/// Which windows let go of their tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leaves {
    ThisWindow,
    /// All of them: the app quits.
    Every,
}

#[derive(Default)]
struct Endings {
    /// The views whose sessions were ended, or given up on: whatever their
    /// panes still say, there is nothing left to do about them.
    over: HashSet<EntityId>,
    /// The windows that sessions are being ended for right now.
    under_way: HashSet<EntityId>,
}

impl Global for Endings {}

type GoOn = Box<dyn FnOnce(&mut Tty7App, &mut Window, &mut Context<Tty7App>)>;

impl Agreed {
    /// `then`, taking the consent of the question that stands before it along,
    /// for that question to say so.
    fn along(self, then: AfterUnsaved) -> AfterUnsaved {
        match self.0.is_empty() {
            true => then,
            false => AfterUnsaved::EndingSsh(self, Box::new(then)),
        }
    }

    fn covers(&self, session: &SshSession) -> bool {
        self.0.iter().any(|s| s.view == session.view)
    }

    /// `body`, saying as well that going on ends these.
    pub(crate) fn noted_in(&self, body: Option<String>) -> Option<String> {
        if self.0.is_empty() {
            return body;
        }
        let machines = machines(&self.0);
        let note = t_plural(
            L10nKey::SshLeaveNote,
            self.0.len(),
            &[("machines", &machines)],
        );
        Some(match body {
            Some(body) => format!("{body}\n\n{note}"),
            None => note,
        })
    }
}

/// One line per machine, with the number of sessions on it past the first.
fn machines(sessions: &[SshSession]) -> String {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for session in sessions {
        match counted.iter_mut().find(|(m, _)| *m == session.machine) {
            Some((_, n)) => *n += 1,
            None => counted.push((&session.machine, 1)),
        }
    }
    let mut lines: Vec<String> = counted
        .iter()
        .take(LISTED)
        .map(|(machine, n)| match n {
            1 => machine.to_string(),
            n => format!("{machine} ×{n}"),
        })
        .collect();
    if counted.len() > LISTED {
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
    let agreed = Agreed(
        WindowRegistry::app_for(cx, workspace)
            .and_then(|app| app.upgrade())
            .map(|app| app.read(cx).ssh_only_here(cx))
            .unwrap_or_default(),
    );
    let detail = agreed.noted_in(Some(detail)).unwrap_or_default();
    (detail, agreed)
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
                app.ends_ssh_first(Leaves::ThisWindow, agreed, window, cx, move |_, _, cx| {
                    crate::ui::windows::end_workspace(cx, workspace, end)
                })
            })
        })
        .unwrap_or(false)
}

impl Tty7App {
    /// The SSH sessions that run on with nothing showing them once this window
    /// lets go of its tabs.
    ///
    /// None whose link is gone. Its session has ended, or another client has
    /// it, and after a restart of the server its number can be another pane's.
    pub(crate) fn ssh_only_here(&self, cx: &App) -> Vec<SshSession> {
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        if leaf_shares_the_window_daemon(remote, true) {
            return Vec::new();
        }
        let endings = cx.try_global::<Endings>();
        self.tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .filter(|view| !endings.is_some_and(|e| e.over.contains(&view.entity_id())))
            .filter_map(|view| {
                let leaf = view.read(cx);
                let spec = leaf.ssh_spec().filter(|_| !leaf.terminal.exited)?;
                Some(SshSession {
                    view: view.entity_id(),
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

    /// What the question about unsaved files stands before, when going on from
    /// it ends SSH sessions too: that question then asks about both.
    pub(crate) fn and_ending_ssh(
        &self,
        windows: Leaves,
        then: AfterUnsaved,
        cx: &mut Context<Self>,
    ) -> AfterUnsaved {
        Agreed(self.ssh_only_in(windows, cx)).along(then)
    }

    /// `body`, naming the sessions a stop of the server ends.
    pub(crate) fn noting_every_ssh(&self, body: &str, cx: &mut Context<Self>) -> String {
        Agreed(self.ssh_only_in(Leaves::Every, cx))
            .noted_in(Some(body.to_string()))
            .unwrap_or_default()
    }

    /// Whether SSH sessions have to end before `windows` let go of their tabs.
    /// If so the caller stops there, and `go_on` runs once they have; it is to
    /// start over, for what changed meanwhile.
    ///
    /// They are asked about first, all in one question and all by name, unless
    /// `agreed` names them already. Cancel ends none.
    pub(crate) fn ends_ssh_first(
        &mut self,
        windows: Leaves,
        agreed: Agreed,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> bool {
        let sessions = self.ssh_only_in(windows, cx);
        if sessions.is_empty() {
            return false;
        }
        let me = cx.entity_id();
        if cx.default_global::<Endings>().under_way.contains(&me) {
            return true;
        }
        if sessions.iter().all(|s| !s.asks || agreed.covers(s)) {
            self.end_ssh(sessions, window, cx, Box::new(go_on));
            return true;
        }
        cx.activate(true);
        window.activate_window();
        // As for a quit: a question that is up there goes first, and one
        // raised over it would answer it with nothing.
        if crate::ui::prompt::is_open_in(window, cx) {
            return true;
        }
        let title = t_plural(L10nKey::SshLeaveTitle, sessions.len(), &[]);
        let body = t_fmt(L10nKey::SshLeaveBody, &[("machines", &machines(&sessions))]);
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&body),
            &crate::ui::confirm_answers(t(L10nKey::SshLeaveGoOn), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn_in(window, async move |app, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            // In the window that asked: `app.update_in` is the one that drew
            // the app last, which can be the settings window.
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    // Not what was there when it was asked: a session started
                    // since is one nobody agreed to end, and is asked about.
                    if app.ssh_only_in(windows, cx).is_empty() {
                        go_on(app, window, cx);
                    } else {
                        app.ends_ssh_first(windows, Agreed(sessions), window, cx, go_on);
                    }
                })
            });
        })
        .detach();
        true
    }

    /// `go_on` with this window letting go of its tabs: at once, or when the
    /// SSH sessions that ends have been asked about and ended. For what does
    /// more than let go of them, and must do none of it if the answer is no.
    pub(crate) fn once_ssh_has_ended(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.ssh_only_here(cx).is_empty() {
            return go_on(self, window, cx);
        }
        self.ends_ssh_first(
            Leaves::ThisWindow,
            Agreed::default(),
            window,
            cx,
            move |app, window, cx| app.once_ssh_has_ended(window, cx, go_on),
        );
    }

    /// End `sessions`, and go on once the server has none of them left.
    fn end_ssh(
        &mut self,
        sessions: Vec<SshSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: GoOn,
    ) {
        let me = cx.entity_id();
        cx.default_global::<Endings>().under_way.insert(me);
        let panes: Vec<u64> = sessions.iter().map(|s| s.pane).collect();
        let ending = cx.background_spawn(async move { RemoteTerminal::end_local_panes(&panes) });
        cx.spawn_in(window, async move |app, cx| {
            let left = ending.await;
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    let (left, ended): (Vec<_>, Vec<_>) =
                        sessions.into_iter().partition(|s| left.contains(&s.pane));
                    let endings = cx.default_global::<Endings>();
                    endings.under_way.remove(&me);
                    endings.over.extend(ended.iter().map(|s| s.view));
                    match left.is_empty() {
                        true => go_on(app, window, cx),
                        false => app.ask_about_ssh_left(left, window, cx, go_on),
                    }
                })
            });
        })
        .detach();
    }

    /// The server did not say that these have ended. Whoever goes on anyway
    /// knows what may be left; whoever does not still has the tabs.
    fn ask_about_ssh_left(
        &mut self,
        left: Vec<SshSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
        go_on: GoOn,
    ) {
        let title = t_plural(L10nKey::SshLeaveLeftTitle, left.len(), &[]);
        let body = t_fmt(L10nKey::SshLeaveLeftBody, &[("machines", &machines(&left))]);
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&body),
            &crate::ui::confirm_answers(t(L10nKey::SshLeaveGoOnAnyway), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn_in(window, async move |app, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    let over = &mut cx.default_global::<Endings>().over;
                    over.extend(left.iter().map(|s| s.view));
                    go_on(app, window, cx)
                })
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
    pub(crate) fn take_ssh_tabs(&mut self, cx: &App) -> Vec<KeptTab> {
        let remote = WorkspaceStore::remote_ref(cx, self.workspace).is_some();
        let active = self.active;
        std::mem::take(&mut self.tabs)
            .into_iter()
            .enumerate()
            .filter_map(|(at, tab)| {
                let id = tab.tree_id.get();
                let (ssh, others) = ssh_panes_in(&tab.pane, remote, cx);
                let kept = KeptTab {
                    at,
                    in_front: at == active,
                    split_into: (others > 0).then_some(id),
                    tab: match others {
                        0 => tab,
                        _ => Tab::new(side_by_side(ssh.clone())?),
                    },
                };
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
                .iter_mut()
                .find(|t| Some(t.tree_id.get()) == split_into && !t.is_asleep());
            if let Some(rebuilt) = rebuilt {
                let pane = std::mem::replace(&mut rebuilt.pane, Pane::Empty);
                rebuilt.pane = Pane::split_node(gpui::Axis::Horizontal, 0.5, pane, tab.pane);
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
    split_into: Option<tty7_core::core::machine::TabId>,
    tab: Tab,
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
