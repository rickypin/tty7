use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, Context, EventEmitter, FocusHandle, Focusable, SharedString,
    Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use tty7_core::core::machine::PaneRecord;

use crate::daemon::protocol::ShellSpec;
use crate::terminal::PaneWorkspace;
use crate::ui::i18n::{L10nKey, t_fmt};
use crate::ui::remote_workspace::{RemoteLinks, RemoteStatus, pane_workspace_for};

#[derive(Clone)]
pub struct PendingSpawn {
    pub workspace: Option<PaneWorkspace>,
    pub working_directory: Option<std::path::PathBuf>,
    pub restore_pane: Option<u64>,
    /// Only `restore_pane` will do, and no shell may stand in for it: an SSH pane of
    /// the machine's own, which nothing here can start again, or a pane of this
    /// computer that may be an SSH pane (see [`Self::is_unknown`]).
    pub attach_only: bool,
    /// The host of an SSH pane this computer connects itself, whatever machine
    /// the window is on (`workspace` is none then). `restore_pane` is the pane it
    /// was, if the window's layout has it.
    pub ssh: Option<Box<crate::daemon::protocol::NativeSshSpec>>,
    pub shell: Option<ShellSpec>,
    pub agent: Option<crate::core::cli_agent::CLIAgent>,
    pub agent_session_id: Option<String>,
    pub agent_launch_argv: Option<Vec<String>>,
    /// A command line to type into the shell once the pane exists, for a pane
    /// opened to run something (a quick-launched agent). Typed only into this
    /// pane, and only when it is a fresh shell rather than a restored one.
    pub run_on_land: Option<String>,
    pub owner: Option<crate::core::session::WorkspaceId>,
    pub font_size: f32,
}

impl PendingSpawn {
    /// A pane of this computer that the window only has the id of. What becomes
    /// of it depends on whether it is a shell, so that is found out first.
    pub fn is_unknown(&self) -> bool {
        self.workspace.is_none() && self.attach_only
    }
}

pub enum PendingState {
    Connecting,
    Failed(SharedString),
    /// The machine answered that it does not run the pane, and nothing is to
    /// take its place. `ssh` when its records say it was an SSH pane.
    NotRunning {
        ssh: bool,
    },
    /// The user has disconnected from the machine. Nothing is asked of it until
    /// they connect again, and then the link supervisor starts the pane over.
    Disconnected,
}

pub struct RetryRequested;

/// Whether the pane a slot is reattaching to is to be ended when it comes up.
///
/// Closing the slot ends the pane by name, but over a link that may well be
/// down: that is what keeps a slot waiting. The reattach on its way is then
/// the one thing left that reaches the pane.
#[derive(Clone, Debug, Default)]
pub struct EndOnArrival(Rc<Cell<bool>>);

impl EndOnArrival {
    pub fn set(&self) {
        self.0.set(true);
    }

    pub fn is_set(&self) -> bool {
        self.0.get()
    }
}

pub struct PendingPane {
    pub focus_handle: FocusHandle,
    pub machine: SharedString,
    pub state: PendingState,
    pub spawn: PendingSpawn,
    pub end_on_arrival: EndOnArrival,
    /// Retries made without anyone pressing Try Again. See
    /// [`PendingPane::next_auto_retry`].
    auto_retries: u32,
    /// How many attempts have set out. One a disconnect overtook can come back
    /// after the next one has.
    attempts: u32,
    /// The pane to attach to is a shell started for this very slot, and what it
    /// was opened to run is still to be typed: see [`Self::keep_for_later`].
    pub unused: bool,
}

/// How many times a pane standing in for one that may still be running asks
/// again on its own before it leaves the question to Try Again.
const AUTO_RETRY_LIMIT: u32 = 5;

/// 2s, 4s, 8s, 16s, 16s — about three quarters of a minute in all, which
/// covers a reconnect without keeping a machine that is really gone busy.
fn auto_retry_delay(restores: bool, made: u32) -> Option<Duration> {
    (restores && made < AUTO_RETRY_LIMIT).then(|| Duration::from_secs(1 << (made + 1).min(4)))
}

impl EventEmitter<RetryRequested> for PendingPane {}

impl PendingPane {
    /// Whether the pane is one of this computer's daemon, and not of another
    /// machine the window is on.
    pub fn is_here(&self) -> bool {
        self.spawn.workspace.is_none()
    }

    /// What the machine has the pane down as, for one that
    /// [`is_unknown`](PendingSpawn::is_unknown).
    pub fn is_down_as(&mut self, record: PaneRecord) {
        self.spawn.attach_only = false;
        if let Some(spec) = record.ssh_spec {
            self.machine = crate::ui::ssh_leave::machine_of(&spec).into();
            self.spawn.working_directory = record.cwd.map(Into::into);
            self.spawn.ssh = Some(spec);
        }
    }

    pub fn new(
        machine: impl Into<SharedString>,
        spawn: PendingSpawn,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            machine: machine.into(),
            state: PendingState::Connecting,
            spawn,
            end_on_arrival: EndOnArrival::default(),
            auto_retries: 0,
            attempts: 0,
            unused: false,
        }
    }

    /// An attempt sets out, and gets the number it goes by when it is back.
    pub fn set_out(&mut self) -> u32 {
        self.attempts += 1;
        self.attempts
    }

    /// The number of the attempt that set out last.
    pub fn last_attempt(&self) -> u32 {
        self.attempts
    }

    /// How long to wait before asking again on its own, or `None` once it has
    /// asked enough. Only a pane that stands in for one already running on its
    /// machine retries by itself: the failure that leaves it here is the link,
    /// not the pane, and the link usually comes back within seconds — the
    /// pane behind it has been running the whole time. A brand-new pane that
    /// failed has nothing waiting for it; Try Again is the user's call.
    pub fn next_auto_retry(&mut self) -> Option<Duration> {
        let delay = auto_retry_delay(self.spawn.restore_pane.is_some(), self.auto_retries)?;
        self.auto_retries += 1;
        Some(delay)
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.state, PendingState::Failed(_))
    }

    pub fn fail(&mut self, reason: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.state = PendingState::Failed(reason.into());
        cx.notify();
    }

    pub fn not_running(&mut self, cx: &mut Context<Self>) {
        let ssh = self
            .spawn
            .workspace
            .as_ref()
            .zip(self.spawn.restore_pane)
            .and_then(|(ws, pane)| {
                crate::ui::machine_mirror::MachineMirrors::pane_is_ssh(
                    cx,
                    ws.target.host_id(),
                    pane,
                )
            })
            .unwrap_or(false);
        self.state = PendingState::NotRunning { ssh };
        cx.notify();
    }

    pub fn retrying(&mut self, cx: &mut Context<Self>) {
        self.state = PendingState::Connecting;
        // The way there, and what the server at the end of it can do, may have
        // changed since the slot was made.
        if let Some(on) = &mut self.spawn.workspace
            && let Some(now) = pane_workspace_for(cx, on.workspace)
        {
            *on = now;
        }
        cx.notify();
    }

    pub fn start_over(&mut self, cx: &mut Context<Self>) {
        self.retrying(cx);
        cx.emit(RetryRequested);
    }

    pub fn is_disconnected(&self) -> bool {
        matches!(self.state, PendingState::Disconnected)
    }

    /// The user has disconnected from the machine, which ends the attempt that
    /// was out or due. A pane it does not run is no concern of the link's.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, PendingState::NotRunning { .. }) {
            self.state = PendingState::Disconnected;
            self.auto_retries = 0;
            cx.notify();
        }
    }

    /// Attempt number `attempt` started the shell `pane`, and the user had
    /// disconnected by the time it was back. The slot attaches to that shell
    /// once they connect again, rather than start another beside it. False if
    /// another attempt has set out since.
    pub fn keep_for_later(&mut self, attempt: u32, pane: u64) -> bool {
        if self.attempts != attempt {
            return false;
        }
        self.spawn.restore_pane = Some(pane);
        self.unused = true;
        true
    }

    /// Undoes [`Self::keep_for_later`]: the slot starts a shell again.
    pub fn forget_kept_shell(&mut self) {
        if std::mem::take(&mut self.unused) {
            self.spawn.restore_pane = None;
        }
    }

    /// What a slot whose machine is not connected says and offers: the same as
    /// the strip over the window, which speaks for the panes that were up. None
    /// while there is nothing to do but wait. A server to be replaced is left to
    /// the strip, which asks before it does that.
    pub(crate) fn offline(&self, cx: &gpui::App) -> Option<(String, Option<&'static str>)> {
        if !self.is_disconnected() {
            return None;
        }
        let status = RemoteLinks::status_of(cx, self.spawn.workspace.as_ref()?.workspace)?;
        if status == RemoteStatus::Connecting {
            return None;
        }
        let said = status.strip_message(&self.machine)?;
        let offers = match status {
            RemoteStatus::ServerMismatch(_) => None,
            status => status.action_label(),
        };
        Some((said, offers))
    }

    /// The button of [`Self::offline`], which is the strip's as well.
    pub(crate) fn connect(&self, cx: &mut gpui::App) {
        if let Some(on) = &self.spawn.workspace {
            RemoteLinks::retry_now(cx, on.workspace);
        }
    }
}

impl Focusable for PendingPane {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PendingPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, dim) = (theme.muted_foreground, theme.muted_foreground.opacity(0.75));

        let offline = self.offline(cx);

        let body = match &self.state {
            PendingState::Disconnected if let Some((said, offers)) = offline => v_flex()
                .items_center()
                .gap(px(10.))
                .max_w(px(420.))
                .text_center()
                .child(div().text_sm().text_color(theme.foreground).child(said))
                .children(offers.map(|label| {
                    Button::new("pending-pane-connect")
                        .label(label)
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _window, cx| this.connect(cx)))
                }))
                .into_any_element(),
            PendingState::Connecting | PendingState::Disconnected => v_flex()
                .items_center()
                .gap(px(10.))
                .child(
                    Icon::new(IconName::LoaderCircle)
                        .size(px(18.))
                        .text_color(dim)
                        .with_animation(
                            "pending-pane-spin",
                            Animation::new(Duration::from_millis(900)).repeat(),
                            |icon, delta| {
                                icon.transform(gpui::Transformation::rotate(gpui::percentage(
                                    delta,
                                )))
                            },
                        ),
                )
                .child(div().text_sm().text_color(muted).child(t_fmt(
                    L10nKey::PendingConnecting,
                    &[("machine", &self.machine)],
                )))
                .into_any_element(),
            PendingState::Failed(reason) => v_flex()
                .items_center()
                .gap(px(10.))
                .max_w(px(420.))
                .child(div().text_sm().text_color(theme.foreground).child(t_fmt(
                    L10nKey::PendingUnreachable,
                    &[("machine", &self.machine)],
                )))
                .child(
                    div()
                        .text_xs()
                        .text_center()
                        .text_color(muted)
                        .child(reason.clone()),
                )
                .child(
                    Button::new("pending-pane-retry")
                        .label(crate::ui::i18n::t(crate::ui::i18n::L10nKey::TryAgain))
                        .ghost()
                        .small()
                        .on_click(cx.listener(|this, _, _window, cx| this.start_over(cx))),
                )
                .into_any_element(),
            PendingState::NotRunning { ssh } => {
                let (what, why) = match ssh {
                    true => (
                        L10nKey::PendingSshNotRunning,
                        L10nKey::PendingSshNotRunningWhy,
                    ),
                    false => (L10nKey::PendingNotRunning, L10nKey::PendingNotRunningWhy),
                };
                let said = |key| t_fmt(key, &[("machine", &self.machine)]);
                v_flex()
                    .items_center()
                    .gap(px(10.))
                    .max_w(px(420.))
                    .text_center()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(said(what)),
                    )
                    .child(div().text_xs().text_color(muted).child(said(why)))
                    .into_any_element()
            }
        };

        h_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .items_center()
            .justify_center()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_pane_standing_in_for_a_running_one_retries_by_itself() {
        assert_eq!(
            auto_retry_delay(false, 0),
            None,
            "a new pane has nothing waiting"
        );
        let delays: Vec<u64> = (0..)
            .map_while(|made| auto_retry_delay(true, made))
            .map(|d| d.as_secs())
            .collect();
        assert_eq!(
            delays,
            vec![2, 4, 8, 16, 16],
            "then Try Again is the user's"
        );
    }
}
