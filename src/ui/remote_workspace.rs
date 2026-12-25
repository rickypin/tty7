use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{Context, PromptLevel, Window};
use gpui_component::WindowExt as _;
use tty7_core::host::HostId;
use tty7_core::host::remote::RemoteHost;

use crate::core::session::{RemoteRef, RemoteTarget, WorkspaceId, WorkspaceStore};
use crate::daemon::control::{ControlEvent, ControlRequest, ReplyOk};
use crate::daemon::install::InstallDecision;
use crate::ui::app::Tty7App;
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;
use crate::ui::remote_connect::{self, HostChoice, RemoteWorkspaceRow};

pub enum ConnectFlow {
    Connecting { choice: HostChoice },
    Failed { choice: HostChoice, error: String },
}

impl ConnectFlow {
    pub fn choice(&self) -> Option<&HostChoice> {
        match self {
            ConnectFlow::Connecting { choice } | ConnectFlow::Failed { choice, .. } => Some(choice),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteStatus {
    Disconnected,
    Connecting,
    Attached,
    Reconnecting {
        attempt: u32,
        /// Why the previous attempt did not land. The pump overwrites the
        /// state back to `Reconnecting` a quarter of a second after an attempt
        /// fails, so without carrying the reason along the strip counts
        /// attempts at a user who was never told what is going wrong.
        last_error: Option<String>,
    },
    Preempted {
        by: String,
    },
    Failed(String),
    /// The machine answered, and answered as tty7 — with a server the other
    /// side of a control-dialect bump. Carries the refusal verbatim so it can
    /// be restated for a reader. Parked like `RouteLost`, because a retry is
    /// just as hopeless: nothing about either build changes between attempts.
    /// Unlike `RouteLost` there is something to do about it, so this one keeps
    /// a button — the one that updates the server over there.
    ServerMismatch(String),
    /// The route itself is gone — the profile was deleted or the alias left
    /// the ssh config — so no reconnect can ever succeed (#485). Parked: no
    /// retry button, just the truth plus the way back.
    RouteLost,
}

impl RemoteStatus {
    pub fn strip_message(&self, machine: &str) -> Option<String> {
        match self {
            RemoteStatus::Attached => None,
            RemoteStatus::Disconnected => Some(t_fmt(
                L10nKey::RemoteStripDisconnected,
                &[("machine", machine)],
            )),
            RemoteStatus::Connecting => Some(t_fmt(
                L10nKey::RemoteStripConnecting,
                &[("machine", machine)],
            )),
            RemoteStatus::Reconnecting {
                attempt,
                last_error,
            } => Some(match (*attempt, last_error.as_deref()) {
                (0, None) => t_fmt(L10nKey::RemoteStripReconnecting, &[("machine", machine)]),
                (0, Some(error)) => t_fmt(
                    L10nKey::RemoteStripReconnectingWhy,
                    &[("machine", machine), ("error", error)],
                ),
                (attempt, None) => t_fmt(
                    L10nKey::RemoteStripReconnectingAttempt,
                    &[("machine", machine), ("count", &(attempt + 1).to_string())],
                ),
                (attempt, Some(error)) => t_fmt(
                    L10nKey::RemoteStripReconnectingAttemptWhy,
                    &[
                        ("machine", machine),
                        ("count", &(attempt + 1).to_string()),
                        ("error", error),
                    ],
                ),
            }),
            RemoteStatus::Preempted { by } => {
                Some(t_fmt(L10nKey::RemoteStripPreempted, &[("by", by)]))
            }
            RemoteStatus::Failed(e) => Some(t_fmt(
                L10nKey::RemoteStripFailed,
                &[("machine", machine), ("error", e)],
            )),
            // The protocol layer's wording reads like the far end is not tty7
            // at all, and it is 20 words of dialect numbers. Say which side is
            // behind instead. Nothing becomes `ServerMismatch` unless the
            // refusal parsed — `is_dialect_refusal` is that same parse — so the
            // fallback is unreachable; it costs nothing and beats an empty
            // strip if that ever stops being true.
            RemoteStatus::ServerMismatch(e) => Some(
                remote_connect::dialect_complaint(e, machine).unwrap_or_else(|| {
                    t_fmt(
                        L10nKey::RemoteStripFailed,
                        &[("machine", machine), ("error", e)],
                    )
                }),
            ),
            RemoteStatus::RouteLost => Some(t_fmt(
                L10nKey::RemoteStripRouteLost,
                &[("machine", machine)],
            )),
        }
    }

    pub fn input_notice(&self) -> Option<&'static str> {
        match self {
            RemoteStatus::Attached => None,
            RemoteStatus::Preempted { .. } => Some(t(L10nKey::RemoteNoticePreempted)),
            _ => Some(t(L10nKey::RemoteNoticeDisconnected)),
        }
    }

    pub fn action_label(&self) -> Option<&'static str> {
        match self {
            RemoteStatus::Attached | RemoteStatus::Connecting => None,
            RemoteStatus::Reconnecting { .. } => Some(t(L10nKey::RemoteActionRetryNow)),
            RemoteStatus::Preempted { .. } => Some(t(L10nKey::RemoteActionTakeBack)),
            RemoteStatus::Disconnected => Some(t(L10nKey::RemoteActionConnect)),
            RemoteStatus::Failed(_) => Some(t(L10nKey::RemoteActionRetry)),
            // Not "retry" — retrying is what the strip used to offer here, and
            // it can only fail the same way. The only move that changes the
            // answer is installing a server tty7's server here speaks to.
            RemoteStatus::ServerMismatch(e) => Some(t(mismatch_action_key(e))),
            // A retry on a dead route fails deterministically; the switcher
            // row carries the honest actions (forget the entry, or dismiss).
            RemoteStatus::RouteLost => None,
        }
    }

    #[allow(
        dead_code,
        reason = "reached through `workspace_accepts_input`, whose callers are in terminal/view.rs"
    )]
    pub fn accepts_input(&self) -> bool {
        matches!(self, RemoteStatus::Attached)
    }
}

/// Which way the one button points.
///
/// Both directions do the same thing — have the local daemon put a server of
/// our dialect on that machine — and that is an update only while the machine
/// is behind. On one that is ahead it is a downgrade, and the copy beside the
/// button says so: updating tty7 here is the first suggestion, replacing the
/// server there the second. The button is the second one, so it should not
/// wear the first one's word.
pub(crate) fn mismatch_action_key(refusal: &str) -> L10nKey {
    match crate::daemon::control::parse_dialect_refusal(refusal) {
        Some(r) if r.peer > r.ours => L10nKey::RemoteMismatchDowngradeServer,
        _ => L10nKey::RemoteMismatchReplaceServer,
    }
}

/// What the palette's "Update tty7 server" asks before it ends every session
/// on `target`. The local daemon carries the update out
/// ([`crate::daemon::install`]), and the one that does is whichever runs when
/// the user confirms, which need not be the one running now, nor this app's
/// build. So no version is promised: the server is one for that machine, or
/// that distribution, that the daemon finds on this computer, and none is
/// downloaded (`install::server_source`). A daemon of another build, such as
/// upstream's, may still download one over SSH; the text does not cover it.
pub(crate) fn update_body(target: &RemoteTarget, label: &str) -> String {
    let key = match target {
        RemoteTarget::Wsl { .. } => L10nKey::RemoteUpdateBodyWsl,
        _ => L10nKey::RemoteUpdateBody,
    };
    t_fmt(key, &[("machine", label)])
}

/// One line for an install in flight — bytes moved, or the wait for the far end
/// to come back up. Shared by the switcher's progress bar and the strip's, so a
/// user watching both is not told two different things.
pub(crate) fn install_phase_caption(phase: crate::daemon::install::InstallPhase) -> String {
    use crate::daemon::install::InstallPhase;
    use crate::ui::remote_connect::human_bytes;
    match phase {
        InstallPhase::Restarting => t(L10nKey::SwitcherStartingServer).to_string(),
        InstallPhase::Downloading { done, total } => match total {
            Some(total) => t_fmt(
                L10nKey::SwitcherDownloadingServerWithTotal,
                &[("done", &human_bytes(done)), ("total", &human_bytes(total))],
            ),
            None => t_fmt(
                L10nKey::SwitcherDownloadingServerNoTotal,
                &[("done", &human_bytes(done))],
            ),
        },
        InstallPhase::Uploading { done, total } => t_fmt(
            L10nKey::SwitcherCopyingServer,
            &[("done", &human_bytes(done)), ("total", &human_bytes(total))],
        ),
    }
}

/// How tall the filled bar is, wherever it is drawn.
const PROGRESS_H: f32 = 3.0;

/// The thin filled bar under an install's caption. `Restarting` has no
/// fraction to show — the far end is either back or it is not — so it draws
/// empty, which is what the switcher has always done and is still better than
/// the bar vanishing for the last leg.
///
/// The switcher draws this one too. It used to build its own copy of exactly
/// this shape, which is one copy too many for a bar whose whole point is that
/// both places say the same thing.
pub(crate) fn install_progress_bar(
    phase: crate::daemon::install::InstallPhase,
    cx: &gpui::App,
) -> impl gpui::IntoElement + use<> {
    use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
    use gpui_component::ActiveTheme as _;
    let theme = cx.theme();
    gpui::div()
        .debug_selector(|| "remote-install-bar".into())
        .w_full()
        .h(gpui::px(PROGRESS_H))
        // The fill is a percentage of this track, and the track is rounded.
        // Clipping to it means no fraction and no rounding can put a pixel of
        // warning colour outside the groove it belongs in.
        .overflow_hidden()
        .rounded_full()
        .bg(theme.border)
        .child(
            gpui::div()
                .h_full()
                .w(gpui::relative(phase.fraction().unwrap_or(0.0)))
                .rounded_full()
                .bg(theme.warning),
        )
}

/// How wide a remote status card is when the window can spare the room.
const STATUS_CARD_W: f32 = 560.0;

/// How much of a narrow window a status card may take.
const STATUS_CARD_MAX: f32 = 0.92;

/// The frame both remote status strips share: home draws one under the logo, a
/// window with tabs floats one over its panes. Same machine, same sentence, and
/// — since a startup failure now carries the far end's own words — the same
/// need to survive a message that is a paragraph rather than a phrase.
///
/// A definite width is the whole of it. Sized by its content instead, the card
/// grew with the message: at 1440px, one startup failure laid it out 1978px
/// wide, so the far half of the sentence and the retry button were off the
/// screen. It also gives the progress bar's `w_full` something bounded to be a
/// percentage of, which is what #774's first screenshot doubts — though a bar
/// escaping its card never did reproduce here, before the change or after.
pub(crate) fn status_card(cx: &gpui::App) -> gpui::Div {
    use gpui::{InteractiveElement as _, Styled as _};
    use gpui_component::ActiveTheme as _;
    let theme = cx.theme();
    gpui_component::v_flex()
        .debug_selector(|| "remote-status-card".into())
        .w(gpui::px(STATUS_CARD_W))
        .max_w(gpui::relative(STATUS_CARD_MAX))
        .min_w_0()
        .gap(gpui::px(6.))
        .px(gpui::px(12.))
        .py(gpui::px(6.))
        .rounded(gpui::px(10.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
}

/// The row inside a status card: icon, message, and the one button. It wraps,
/// so a long message pushes the button to a second line instead of off the
/// window.
pub(crate) fn status_row() -> gpui::Div {
    use gpui::Styled as _;
    gpui_component::h_flex()
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_center()
        .gap_2()
}

/// The message half of that row. `flex_1` with `min_w_0` is what lets it be
/// narrower than its longest word, which is what makes wrapping possible at
/// all.
pub(crate) fn status_message(message: String) -> gpui::Div {
    use gpui::{InteractiveElement as _, ParentElement as _, Styled as _};
    gpui::div()
        .debug_selector(|| "remote-status-message".into())
        .flex_1()
        .min_w_0()
        .whitespace_normal()
        .child(message)
}

/// What the remote strip's button is for, once the status has been read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StripAction {
    /// Connect, reconnect, retry, take back — every move that amounts to
    /// "try the link again now".
    Retry,
    UpdateServer {
        target: RemoteTarget,
        label: String,
        /// The word for it, carried rather than recomputed: the confirmation
        /// this ends in must offer the same one the button did.
        action: L10nKey,
    },
}

pub const RECONNECT_FIRST: std::time::Duration = std::time::Duration::from_secs(1);
pub const RECONNECT_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a link parked on a dialect refusal waits before looking again.
///
/// Not a backoff — it never grows, and it is two orders of magnitude off the
/// reconnect clock on purpose. The refusal only stops being true when something
/// happens on the far end that nobody here is told about, so this is a slow
/// question about someone else's machine, not a retry of our own failure.
pub const PARKED_RECHECK: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    attempt: u32,
}

impl Backoff {
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn delay(&self) -> std::time::Duration {
        let secs = 1u64.checked_shl(self.attempt).unwrap_or(u64::MAX);
        RECONNECT_FIRST
            .saturating_mul(u32::try_from(secs).unwrap_or(u32::MAX))
            .min(RECONNECT_CAP)
    }

    pub fn advance(&mut self) -> std::time::Duration {
        let delay = self.delay();
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[derive(Default)]
#[allow(
    dead_code,
    reason = "the prompt relay that calls this is the other half of D7's start-up connect"
)]
pub struct AuthSheetQueue {
    holder: Option<HostId>,
    waiting: std::collections::VecDeque<HostId>,
}

#[allow(
    dead_code,
    reason = "the prompt relay that calls this is the other half of D7's start-up connect"
)]
impl AuthSheetQueue {
    pub fn request(&mut self, who: HostId) -> bool {
        match self.holder {
            Some(current) if current == who => true,
            Some(_) => {
                if !self.waiting.contains(&who) {
                    self.waiting.push_back(who);
                }
                false
            }
            None => {
                self.holder = Some(who);
                self.waiting.retain(|w| *w != who);
                true
            }
        }
    }

    pub fn release(&mut self, who: HostId) -> Option<HostId> {
        if self.holder != Some(who) {
            self.waiting.retain(|w| *w != who);
            return None;
        }
        self.holder = self.waiting.pop_front();
        self.holder
    }

    pub fn withdraw(&mut self, who: HostId) {
        self.waiting.retain(|w| *w != who);
    }

    /// Forgets the machines with nothing left to ask. A sheet can go without
    /// a word, with its window, and its turn would never end.
    pub fn retain(&mut self, asking: impl Fn(HostId) -> bool) {
        self.waiting.retain(|w| asking(*w));
        if self.holder.is_some_and(|holder| !asking(holder)) {
            self.holder = self.waiting.pop_front();
        }
    }

    pub fn holder(&self) -> Option<HostId> {
        self.holder
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }
}

impl Tty7App {
    pub(crate) fn spawn_host(&self, cx: &gpui::App) -> HostId {
        WorkspaceStore::host_of(cx, self.workspace)
    }

    pub(crate) fn can_spawn_locally(&self, cx: &gpui::App) -> bool {
        self.spawn_host(cx).is_local()
    }

    pub(crate) fn guard_local_spawn(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.can_spawn_locally(cx) {
            return true;
        }
        let ws = self.window_workspace(cx);
        if ws.as_ref().is_some_and(|ws| ws.route_header().is_ok()) {
            return true;
        }
        // The host to mend is then not the machine, which is still saved.
        if let Some(why) = ws.and_then(|ws| remote_connect::why_not_jumped(&ws.target, cx)) {
            let key = L10nKey::AppSshConnectionFailed;
            crate::ui::ssh_connect::report_refused(key, &why, window, cx);
            return false;
        }
        let machine = self.remote_machine_label(cx);
        window.push_notification(
            t_fmt(L10nKey::RemoteNoConnectionDetails, &[("machine", &machine)]),
            cx,
        );
        false
    }

    pub(crate) fn window_workspace(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::terminal::PaneWorkspace> {
        pane_workspace_for(cx, self.workspace)
    }

    pub(crate) fn remote_machine_label(&self, cx: &gpui::App) -> String {
        match WorkspaceStore::remote_ref(cx, self.workspace) {
            Some(host) => remote_connect::route_label(cx, &host),
            None => t(L10nKey::RemoteThisComputer).to_string(),
        }
    }

    /// The `user@host` that names this window's machine to `scp`, for the
    /// file tree's `host:path`. `None` on this computer and on machines not
    /// reached over SSH.
    pub(crate) fn remote_scp_login(&self, cx: &gpui::App) -> Option<String> {
        let host = WorkspaceStore::remote_ref(cx, self.workspace)?;
        crate::ui::sftp::scp_login_for_target(
            &host.target,
            &cx.global::<crate::core::config::Config>().ssh_profiles,
            host.via.as_ref(),
        )
    }

    pub(crate) fn rebind_host(&mut self, previous: HostId, cx: &gpui::App) {
        if crate::core::session::crosses_machines(previous, self.spawn_host(cx)) {
            self.closed.clear();
        }
    }

    pub(crate) fn default_shell_label(&self, _cx: &gpui::App) -> String {
        // ShellInventory maps configured programs to their displayed labels,
        // including friendly Windows names that differ from the executable.
        self.shells.default_name.clone()
    }

    pub(crate) fn refresh_shells(&mut self, cx: &mut Context<Self>) {
        let host_id = self.spawn_host(cx);
        self.shells_host = host_id;
        let Some(host) = crate::ui::host_registry::HostRegistry::get(cx, host_id) else {
            self.shells = Default::default();
            cx.notify();
            return;
        };
        crate::ui::host_ops::HostOps::run(
            host,
            cx,
            |h| h.shells(),
            move |app, out, cx| {
                if app.shells_host != host_id {
                    return;
                }
                app.shells = match out {
                    Ok(inventory) => inventory,
                    Err(e) => {
                        log::warn!("could not list the shells of this window's machine: {e}");
                        Default::default()
                    }
                };
                cx.notify();
            },
        );
    }

    pub(crate) fn panes(&self) -> Vec<gpui::Entity<crate::terminal::view::TerminalView>> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .collect()
    }

    /// [`Self::panes`] split for a relink: the panes of the most recently
    /// used tab that has any — the one on screen, unless that is a document
    /// — and then every other tab's, most recently used first.
    pub(crate) fn panes_front_first(&self) -> (Vec<TerminalViewEntity>, Vec<TerminalViewEntity>) {
        let mut front = Vec::new();
        let mut back = Vec::new();
        for i in self.tabs_by_mru() {
            let Some(tab) = self.tabs.get(i) else {
                continue;
            };
            let terminals = tab.pane.terminals();
            if front.is_empty() {
                front = terminals;
            } else {
                back.extend(terminals);
            }
        }
        (front, back)
    }

    pub(crate) fn remote_status(&self, cx: &gpui::App) -> Option<RemoteStatus> {
        // A workspace on this computer has no link of its own to report on,
        // only whether another client took it: the same strip, the same pill
        // and the same Take Back as a remote workspace that was taken over.
        let Some(own) = WorkspaceStore::remote_ref(cx, self.workspace) else {
            return crate::ui::local_link::LocalLink::status_of(cx, self.workspace);
        };
        let supervised = RemoteLinks::status_of(cx, self.workspace);
        let resolvable = remote_connect::route_resolvable(cx, &own.target);
        resolve_status(self.connect.as_ref(), &own.target, supervised, resolvable)
    }

    /// The strip's one button: its label, and what pressing it does.
    ///
    /// These used to be decided separately — `action_label` picked the word and
    /// the button always called `remote_retry` — which is exactly how the one
    /// state a retry cannot fix ended up wearing a Retry Now button and looping
    /// on it forever.
    pub(crate) fn remote_strip_action(
        &self,
        status: &RemoteStatus,
        cx: &gpui::App,
    ) -> Option<(&'static str, StripAction)> {
        let label = status.action_label()?;
        let RemoteStatus::ServerMismatch(refusal) = status else {
            return Some((label, StripAction::Retry));
        };
        // Only a machine whose server is ours to install can be updated from
        // here. Anything else — a `--stdio` program, a peer someone else runs —
        // keeps the explanation and loses the button, which is the truth.
        let own = WorkspaceStore::remote_ref(cx, self.workspace)?;
        own.target.hosts_our_server().then(|| {
            (
                label,
                StripAction::UpdateServer {
                    target: own.target.clone(),
                    label: self.remote_machine_label(cx),
                    action: mismatch_action_key(refusal),
                },
            )
        })
    }

    /// What the install running against *this* window's machine has reached, if
    /// one is running at all.
    ///
    /// The switcher has drawn this since installs got a progress bar, but the
    /// strip never did — so pressing Update Server on a parked workspace with
    /// no switcher open froze the screen for as long as the download took and
    /// then produced a modal, with nothing in between. Same source, so
    /// the two cannot disagree about how far along it is.
    pub(crate) fn remote_strip_progress(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::daemon::install::InstallPhase> {
        let own = WorkspaceStore::remote_ref(cx, self.workspace)?;
        remote_connect::install_progress_for(own.target.host_id())
    }

    pub(crate) fn run_strip_action(
        &mut self,
        action: StripAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            StripAction::Retry => self.remote_retry(cx),
            StripAction::UpdateServer {
                target,
                label,
                action,
            } => self.confirm_replace_remote_server(target, label, action, window, cx),
        }
    }

    pub(crate) fn remote_retry(&mut self, cx: &mut Context<Self>) {
        // The only button a local workspace's strip ever wears is Take Back.
        if WorkspaceStore::remote_ref(cx, self.workspace).is_none() {
            crate::ui::local_link::LocalLink::take_back(cx, self.workspace);
            cx.notify();
            return;
        }
        match &self.connect {
            Some(ConnectFlow::Failed { choice, .. }) => {
                let choice = choice.clone();
                self.connect_to_host(choice, cx);
            }
            _ => RemoteLinks::retry_now(cx, self.workspace),
        }
        cx.notify();
    }

    pub(crate) fn connect_to_host(&mut self, choice: HostChoice, cx: &mut Context<Self>) {
        remote_connect::register(cx);
        // Whatever went wrong last time is about to be answered by this attempt.
        self.remote_host_errors.remove(&choice.target.to_string());
        let header = match remote_connect::control_route(&choice.target, cx) {
            Ok(header) => header,
            Err(e) => {
                self.connect = Some(ConnectFlow::Failed { choice, error: e });
                cx.notify();
                return;
            }
        };
        let target = choice.target.clone();
        let label = choice.label.clone();
        cx.default_global::<RemoteLinks>()
            .suspended
            .remove(&choice.target.host_id());
        self.connect = Some(ConnectFlow::Connecting {
            choice: choice.clone(),
        });
        cx.notify();

        let host_id = choice.target.host_id();
        let engagement = RemoteLinks::engagement(cx, host_id);
        remote_connect::clear_install_progress(host_id);
        self.watch_for_install_consent(host_id, cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { remote_connect::connect_blocking(&target, header, &label) })
                .await;
            // Retired here rather than in `finish_connect`, which a disconnect
            // from the switcher keeps from running, and that can land
            // mid-install. The strip reads this entry with no link state to
            // temper it, so one left behind freezes a progress bar on every
            // window pointed at this machine *and* takes away the Update
            // Server button, which is the one thing that could have fixed it.
            remote_connect::clear_install_progress(host_id);
            // A login that asked for nothing can be over before the first look
            // at its banner, which has this window to be shown in until then.
            cx.update(pump_auth_sheets);
            if engagement.is_over() {
                return;
            }
            let _ = own_window::update(&this, cx, |this, window, cx| {
                this.finish_connect(choice, result, window, cx)
            });
        })
        .detach();
    }

    fn watch_for_install_consent(&self, host: HostId, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut painted: Option<crate::daemon::install::InstallPhase> = None;
            loop {
                let connecting = this
                    .update(cx, |this, _| {
                        matches!(this.connect, Some(ConnectFlow::Connecting { .. }))
                    })
                    .unwrap_or(false);
                if !connecting {
                    return;
                }
                cx.update(pump_install_consent);
                let reported = remote_connect::install_progress_for(host);
                if reported != painted {
                    painted = reported;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
                cx.update(pump_auth_sheets);
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
    }

    /// This window's connect to `host` ends with a disconnect asked of another
    /// one, and so does the create that was waiting on it, as they do in the
    /// window that was asked (`switcher_disconnect`).
    fn call_off_connect(&mut self, host: HostId, cx: &mut Context<Self>) {
        let connect = self.connect.as_ref().and_then(ConnectFlow::choice);
        if connect.is_some_and(|c| c.target.host_id() == host) {
            self.connect = None;
        }
        for create in [&mut self.pending_create, &mut self.parked_create] {
            create.take_if(|p| p.target.host_id() == host);
        }
        cx.notify();
    }

    /// The connect to `choice` ends. By now the window may be connecting to
    /// another machine, or have gone on to a workspace: the result is that of
    /// the machine it is from all the same, and says nothing about another.
    fn finish_connect(
        &mut self,
        choice: HostChoice,
        result: Result<remote_connect::Connected, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = choice.target.host_id();
        match result {
            Ok(connected) => {
                let home = connected.home.clone();
                let rows = connected.rows.clone();
                self.host_snapshots.insert(
                    host,
                    crate::ui::switcher::HostSnapshot {
                        target: choice.target.clone(),
                        rows: rows.clone(),
                    },
                );
                // A reconnect, or an earlier connect, can have got there first.
                // Its link holds the workspaces that are open here, and the
                // machine lets go of them when it closes.
                if !link_is_live(cx, host) {
                    remote_connect::HostLinks::insert(cx, connected.host, home.clone());
                }
                // A reconnect that was already out when this connect began
                // can have come back since and parked the machine (no server
                // to install, a sheet nobody answered). This link is up, and
                // the pump passes over a parked machine before it looks for
                // one, so the park goes with it.
                cx.default_global::<RemoteLinks>().suspended.remove(&host);
                // The listing outlives the link: mirrored into the store so
                // the switcher still knows this machine's workspaces after a
                // restart, without a connection.
                let listing: Vec<(WorkspaceId, String, u64)> = rows
                    .iter()
                    .map(|r| (r.id, r.name.clone(), r.last_active))
                    .collect();
                WorkspaceStore::sync_remote(cx, &choice.target, &listing);
                self.prompt_remote_daemon_mismatch_later(cx);
                self.connect
                    .take_if(|c| c.choice().is_some_and(|c| c.target == choice.target));
                // Nor does a connect to it that failed before count any more,
                // in whichever window. This one is in use right now.
                let target = choice.target.clone();
                cx.defer(move |cx| clear_window_failures_for(cx, &target));
                // A create that was waiting on this link (the switcher's form,
                // asked of a machine that was not connected yet) can now run:
                // the link just told us the home directory to root it at.
                if let Some(pending) = self.take_create_waiting_on(&choice.target) {
                    self.enter_new_remote_workspace(pending.target, home, pending.name, window, cx);
                }
            }
            Err(error) => {
                log::warn!("connect to {} failed: {error}", choice.label);
                if self
                    .pending_create
                    .as_ref()
                    .is_some_and(|p| p.target == choice.target)
                {
                    // A dialect refusal is the one failure with a button on
                    // it — the "update server" this window is about to offer.
                    // The create moves aside to wait for that answer instead
                    // of dying with the attempt, or the update would end in
                    // nothing and the user would have to ask all over again.
                    // Every other failure still calls the create off.
                    if crate::daemon::control::is_dialect_refusal(&error) {
                        self.parked_create = self.pending_create.take();
                    } else {
                        self.pending_create = None;
                    }
                }
                if self.connecting_to(host) {
                    self.connect = Some(ConnectFlow::Failed { choice, error });
                } else if !link_is_live(cx, host) {
                    self.note_remote_host_error(choice.target, error);
                }
            }
        }
        cx.notify();
    }

    /// The create waiting on this machine's link, wherever it waits: parked on
    /// the app by the form (`pending_create`), or set aside by a dialect
    /// refusal until the server over there was updated (`parked_create`).
    /// Either way it is spent by the connect that finally lands.
    fn take_create_waiting_on(
        &mut self,
        target: &RemoteTarget,
    ) -> Option<crate::ui::switcher::PendingCreate> {
        for slot in [&mut self.pending_create, &mut self.parked_create] {
            if slot.as_ref().is_some_and(|p| &p.target == target) {
                return slot.take();
            }
        }
        None
    }

    /// The far end was just cycled into a server tty7's server here speaks to — the
    /// answer a create refused for the dialect has been waiting on. Reconnects
    /// whatever the restart cut, and connects at the machine again if a create
    /// is still parked on it, so the workspace the user asked for finally
    /// exists; `finish_connect` finds the create via `take_create_waiting_on`.
    ///
    /// Not after a disconnect since the restart was asked for: what link there
    /// is by now, the user has asked for anew.
    fn server_replaced(
        &mut self,
        target: &RemoteTarget,
        label: &str,
        origin: &str,
        engagement: &Engagement,
        cx: &mut Context<Self>,
    ) {
        if engagement.is_over() {
            crate::daemon::install::forget_remote_mismatch(origin);
            return;
        }
        reconnect_after_restart(origin, cx);
        if self
            .parked_create
            .as_ref()
            .is_some_and(|p| &p.target == target)
        {
            self.connect_to_host(
                HostChoice {
                    target: target.clone(),
                    label: label.to_string(),
                    detail: String::new(),
                },
                cx,
            );
        }
    }

    pub(crate) fn open_remote_workspace(
        &mut self,
        target: RemoteTarget,
        row: RemoteWorkspaceRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Before the claim, which puts the workspace down as one that is open.
        self.once_ssh_has_ended(window, cx, move |this, window, cx| {
            let host = RemoteRef::new(target, row.id);
            let id = WorkspaceStore::claim_remote(cx, host);
            this.enter_remote_workspace(id, window, cx);
        });
    }

    /// What the switcher's form asks for on a machine that is connected.
    pub(crate) fn enter_new_remote_workspace(
        &mut self,
        target: RemoteTarget,
        home: PathBuf,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.once_ssh_has_ended(window, cx, move |this, window, cx| {
            this.close_switcher(window, cx);
            this.create_remote_workspace(target, home, window, cx);
            this.name_fresh_workspace(name, window, cx);
        });
    }

    fn create_remote_workspace(
        &mut self,
        target: RemoteTarget,
        home: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = RemoteRef::new(target.clone(), WorkspaceId::new());
        let id = WorkspaceStore::claim_remote(cx, host);
        log::info!(
            "new remote workspace on {target} rooted at {}",
            home.display()
        );
        self.enter_remote_workspace(id, window, cx);
    }

    fn enter_remote_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect = None;
        RemoteLinks::ensure_running(cx);
        let previous = self.spawn_host(cx);
        self.switch_workspace_now(Some(id), window, cx);
        self.rebind_host(previous, cx);
        cx.notify();
    }

    pub(crate) fn reopen_remote_at_startup(&self, cx: &mut Context<Self>) {
        RemoteLinks::supervise(cx, self.workspace);
    }

    /// Asks whether to install. `asked`: this window is connecting to the
    /// machine from the switcher, which is someone asking. Otherwise the
    /// prompt comes up unbidden, over whatever the window was doing, and
    /// takes the keyboard: Return there cancels, so a line being typed into
    /// a pane cannot say yes to writing a server onto the machine.
    pub(crate) fn prompt_install_consent(
        &mut self,
        pending: remote_connect::PendingInstall,
        asked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = remote_connect::install_title(&pending.request);
        let detail = remote_connect::install_detail(&pending.request);
        let install = gpui::PromptButton::ok(t(L10nKey::SettingsInstall));
        let cancel = gpui::PromptButton::cancel(t(L10nKey::Cancel));
        let (answers, yes) = match asked {
            true => ([install, cancel], 0),
            false => ([cancel, install], 1),
        };
        let answer = window.prompt(PromptLevel::Warning, &title, Some(&detail), &answers, cx);
        cx.spawn(async move |this, cx| {
            let decision = match answer.await {
                Ok(ix) if ix == yes => InstallDecision::Approve,
                _ => InstallDecision::Decline,
            };
            let (host, request) = (pending.host, pending.request.clone());
            if pending.answer(decision) || decision == InstallDecision::Decline {
                return;
            }
            // The attempt stopped waiting before the yes came, and went on as
            // declined. Keep the yes for the same install and try again now,
            // so that saying yes installs, rather than asking again.
            remote_connect::approve_late(request);
            let _ = this.update(cx, |this, cx| this.retry_install_on(host, cx));
        })
        .detach();
    }

    /// Try `host` again now, for an install said yes to late: the switcher's
    /// connect again if this window's ended on it, the supervisor otherwise.
    fn retry_install_on(&mut self, host: HostId, cx: &mut Context<Self>) {
        match &self.connect {
            Some(ConnectFlow::Failed { choice, .. }) if choice.target.host_id() == host => {
                let choice = choice.clone();
                self.connect_to_host(choice, cx);
            }
            _ => RemoteLinks::retry_machine_now(cx, host),
        }
    }

    /// This window is connecting to `host` from the switcher.
    pub(crate) fn connecting_to(&self, host: HostId) -> bool {
        matches!(&self.connect, Some(ConnectFlow::Connecting { choice }) if choice.target.host_id() == host)
    }

    /// The user has asked this window for something on `host` that is under
    /// way: to connect to it, or to restart or replace its server.
    fn busy_with(&self, host: HostId) -> bool {
        self.connecting_to(host) || self.restarting_servers.contains(&host)
    }

    /// `host`'s questions can be put in this window: see [`window_to_ask`].
    pub(crate) fn answers_for(&self, host: HostId, window: &Window, cx: &mut gpui::App) -> bool {
        use crate::ui::windows::WindowRegistry;
        if self.busy_with(host) || !cx.has_global::<WindowRegistry>() {
            return true;
        }
        let here = window.window_handle();
        workspaces_on(cx, host)
            .into_iter()
            .any(|(workspace, _)| WindowRegistry::window_for(cx, workspace) == Some(here))
    }

    pub(crate) fn prompt_remote_daemon_mismatch(window: &mut Window, cx: &mut Context<Self>) {
        let queue = crate::daemon::install::take_mismatched_remote_daemons();
        Self::ask_next_daemon_mismatch(queue, window, cx);
    }

    /// One question at a time. Reconnecting to three machines whose servers are
    /// all behind used to raise three native modals in a single pass, stacked
    /// on each other, each about a machine the previous one did not name.
    fn ask_next_daemon_mismatch(
        mut queue: Vec<crate::daemon::install::MismatchedRemoteDaemon>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mismatch) = queue.pop() else {
            return;
        };
        let title = remote_connect::mismatch_title(&mismatch);
        let detail = remote_connect::mismatch_detail(&mismatch);
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &remote_connect::mismatch_answers(),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let answered = answer.await;
            let restart = matches!(answered, Ok(0));
            // The window went away with the question open. Arm the rest again
            // rather than swallowing machines nobody was ever asked about.
            if answered.is_err() {
                queue.push(mismatch.clone());
                crate::daemon::install::record_remote_mismatches(queue);
                return;
            }
            let _ = own_window::update(&this, cx, |this, window, cx| {
                if restart {
                    this.restart_mismatched_remote_server(mismatch, window, cx);
                }
                Self::ask_next_daemon_mismatch(queue, window, cx);
            });
        })
        .detach();
    }

    fn restart_mismatched_remote_server(
        &mut self,
        mismatch: crate::daemon::install::MismatchedRemoteDaemon,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = mismatch.host.clone();
        match remote_connect::mismatch_target(&mismatch) {
            Some(target) => self.replace_remote_server(target, label, false, window, cx),
            None => {
                let e = t_fmt(L10nKey::RemoteNoRouteToHost, &[("machine", &label)]);
                self.report_remote_host_error(None, &label, &e, window, cx);
            }
        }
    }

    pub(crate) fn confirm_restart_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteRestartTitle, &[("machine", &label)]),
            Some(&t_fmt(L10nKey::RemoteRestartBody, &[("machine", &label)])),
            &crate::ui::confirm_answers(t(L10nKey::RestartServer), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = own_window::update(&this, cx, |this, window, cx| {
                this.restart_remote_server(target, label, window, cx);
            });
        })
        .detach();
    }

    fn restart_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_remote_host_error(&target);
        let header = match remote_connect::control_route(&target, cx) {
            Ok(header) => header.restart_server(),
            Err(e) => {
                self.report_remote_host_error(Some(&target), &label, &e, window, cx);
                return;
            }
        };
        let host = header.target.origin_key();
        let host_id = target.host_id();
        let target_for_error = target.clone();
        log::info!("restarting tty7's server on {label} at the user's request");
        let engagement = RemoteLinks::engagement(cx, host_id);
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_restart_consent(host_id, running.clone(), cx);
        cx.spawn(async move |this, cx| {
            let for_task = label.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { remote_connect::restart_server_blocking(header, &for_task) })
                .await;
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            remote_connect::clear_install_progress(host_id);
            let _ = own_window::update(&this, cx, |this, window, cx| match outcome {
                Ok(()) => {
                    log::info!("{label} now runs a server of our dialect");
                    this.server_replaced(&target_for_error, &label, &host, &engagement, cx);
                }
                Err(e) => {
                    log::warn!("could not restart tty7's server on {label}: {e}");
                    this.report_remote_host_error(Some(&target_for_error), &label, &e, window, cx);
                }
            });
        })
        .detach();
    }

    /// `action` is the word the thing that led here used on its own button —
    /// Update or Replace, depending on which side is behind. A confirmation
    /// that renames the act between the click and the prompt is asking about
    /// something the user did not choose.
    pub(crate) fn confirm_replace_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        action: L10nKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteMismatchTitle, &[("machine", &label)]),
            Some(&t_fmt(L10nKey::RemoteReplaceBody, &[("machine", &label)])),
            &crate::ui::confirm_answers(t(action), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = own_window::update(&this, cx, |this, window, cx| {
                this.replace_remote_server(target, label, false, window, cx);
            });
        })
        .detach();
    }

    /// The palette's "Update tty7 server" for a remote host: have the local
    /// daemon put a server there even when one of our dialect already is. Which
    /// server that is, and why it need not be this build's: `update_body`.
    /// Between dialect bumps that is the only way a daemon-side fix reaches a
    /// machine — the mismatch path never fires, and a restart relaunches the
    /// same old file.
    ///
    /// Asked for only where the local daemon can route it. One that predates
    /// the action cannot even decode the request and hangs up without a word,
    /// so the user is told which server to update first instead.
    pub(crate) fn confirm_update_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::daemon::spawn::local_daemon_supports(
            crate::daemon::protocol::FEATURE_UPDATE_SERVER,
        ) {
            window.push_notification(
                t_fmt(
                    L10nKey::RemoteUpdateNeedsLocalServer,
                    &[("machine", &label)],
                ),
                cx,
            );
            return;
        }
        let body = update_body(&target, &label);
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteMismatchTitle, &[("machine", &label)]),
            Some(&body),
            &crate::ui::confirm_answers(
                t(L10nKey::RemoteMismatchReplaceServer),
                t(L10nKey::Cancel),
            ),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = own_window::update(&this, cx, |this, window, cx| {
                this.replace_remote_server(target, label, true, window, cx);
            });
        })
        .detach();
    }

    /// `force` uploads even over a server that already speaks our dialect —
    /// the update, as opposed to the mismatch repair.
    fn replace_remote_server(
        &mut self,
        target: RemoteTarget,
        label: String,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_remote_host_error(&target);
        let route = match remote_connect::control_route(&target, cx) {
            Ok(header) if force => header.update_server(),
            Ok(header) => header.replace_server(),
            Err(e) => {
                log::warn!("could not address {label} to replace its server: {e}");
                self.report_remote_host_error(Some(&target), &label, &e, window, cx);
                return;
            }
        };
        let host = route.target.origin_key();
        let host_id = target.host_id();
        let target_for_error = target.clone();
        log::info!("replacing tty7's server on {label} at the user's request");
        let engagement = RemoteLinks::engagement(cx, host_id);
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_restart_consent(host_id, running.clone(), cx);
        cx.spawn(async move |this, cx| {
            let for_task = label.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { remote_connect::restart_server_blocking(route, &for_task) })
                .await;
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            remote_connect::clear_install_progress(host_id);
            let _ = own_window::update(&this, cx, |this, window, cx| match outcome {
                Ok(()) => {
                    log::info!("{label} now runs a server of our dialect");
                    this.server_replaced(&target_for_error, &label, &host, &engagement, cx);
                }
                Err(e) => {
                    log::warn!("could not replace tty7's server on {label}: {e}");
                    this.report_remote_host_error(Some(&target_for_error), &label, &e, window, cx);
                }
            });
        })
        .detach();
    }

    /// Retire everything still on screen about this host's last failure. The
    /// switcher paints a failed `connect` in preference to `remote_host_errors`,
    /// so leaving one behind would show the stale complaint again in place of
    /// whatever this attempt has to say.
    fn clear_remote_host_error(&mut self, target: &RemoteTarget) {
        self.remote_host_errors.remove(&target.to_string());
        if let Some(ConnectFlow::Failed { choice, .. }) = &self.connect
            && &choice.target == target
        {
            self.connect = None;
        }
    }

    /// Has the switcher say so in the machine's group.
    fn note_remote_host_error(&mut self, target: RemoteTarget, error: String) {
        let key = target.to_string();
        self.remote_host_errors.insert(key, (target, error));
    }

    fn report_remote_host_error(
        &mut self,
        target: Option<&RemoteTarget>,
        label: &str,
        error: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The grouped report is only visible while the switcher is open. Anywhere
        // else — the window menu's "restart server", or a mismatch raised mid-connect
        // — the modal is the only thing the user would see, so keep it.
        if let (Some(target), true) = (target, self.switcher.is_some()) {
            self.note_remote_host_error(target.clone(), error.to_string());
            cx.notify();
            return;
        }

        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::RemoteRestartFailedTitle, &[("machine", label)]),
            Some(&t_fmt(
                L10nKey::RemoteRestartFailedBody,
                &[("error", error)],
            )),
            &[t(L10nKey::Ok)],
            cx,
        );
        cx.spawn(async move |_, _| {
            let _ = answer.await;
        })
        .detach();
    }

    fn watch_for_restart_consent(
        &mut self,
        host: HostId,
        running: Arc<std::sync::atomic::AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        self.restarting_servers.push(host);
        cx.spawn(async move |this, cx| {
            let mut painted: Option<crate::daemon::install::InstallPhase> = None;
            while running.load(std::sync::atomic::Ordering::Relaxed) {
                let reported = remote_connect::install_progress_for(host);
                if reported != painted {
                    painted = reported;
                    let _ = this.update(cx, |_, cx| cx.notify());
                }
                cx.update(pump_auth_sheets);
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            cx.update(pump_auth_sheets);
            let _ = this.update(cx, |this, _| {
                let servers = &mut this.restarting_servers;
                if let Some(ix) = servers.iter().position(|h| *h == host) {
                    servers.remove(ix);
                }
            });
        })
        .detach();
    }

    fn prompt_remote_daemon_mismatch_later(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let _ = own_window::update(&this, cx, |_, window, cx| {
                Tty7App::prompt_remote_daemon_mismatch(window, cx);
            });
        })
        .detach();
    }
}

/// Which of the two accounts of this window's machine the strip should believe.
///
/// `connect` is one window's memory of one manual attempt; the supervisor holds
/// every link and keeps holding it long after that attempt is over. Two things
/// follow. A flow that named a *different* machine has nothing to say here — a
/// failed connect to the GPU box used to replace the strip of a window sitting
/// happily on the build box. And once the supervisor reports the link as
/// Attached, or the workspace as taken over, that is what happened, however
/// badly the window's own last attempt went.
///
/// Everything else keeps the old order, so a connect that is still in flight
/// still says so while the supervisor is still calling the machine unknown.
fn resolve_status(
    connect: Option<&ConnectFlow>,
    own: &RemoteTarget,
    supervised: Option<RemoteStatus>,
    route_resolvable: bool,
) -> Option<RemoteStatus> {
    let mine = connect.filter(|flow| flow.choice().is_some_and(|c| &c.target == own));
    if matches!(
        supervised,
        Some(RemoteStatus::Attached | RemoteStatus::Preempted { .. })
    ) {
        return supervised;
    }
    // A route that no longer resolves parks the workspace (#485): nothing it
    // could try would ever succeed, so say that instead of retrying. A live
    // or preempted link outranks it — those panes work regardless of what
    // happened to the profile that made them.
    if !route_resolvable {
        return Some(RemoteStatus::RouteLost);
    }
    match mine {
        Some(ConnectFlow::Connecting { .. }) => Some(RemoteStatus::Connecting),
        // A connect the user ran by hand fails on the dialect exactly as the
        // supervisor's does, and deserves the same answer — the restatement and
        // the Update Server button, not a Retry that cannot work.
        Some(ConnectFlow::Failed { error, .. })
            if crate::daemon::control::is_dialect_refusal(error) =>
        {
            Some(RemoteStatus::ServerMismatch(error.clone()))
        }
        Some(ConnectFlow::Failed { error, .. }) => Some(RemoteStatus::Failed(error.clone())),
        None => supervised,
    }
}

pub(crate) fn pane_workspace_for(
    cx: &gpui::App,
    workspace: WorkspaceId,
) -> Option<crate::terminal::PaneWorkspace> {
    let host = WorkspaceStore::remote_ref(cx, workspace)?;
    let spec = remote_connect::public_spec_for(&host.target, cx)
        .map(|spec| Box::new(spec.without_secrets()));
    // Answered here because the terminal cannot ask the network itself: the
    // host's control hello carries the pane daemon's features, and the route
    // built from this value hands the answer to `resize_echoed`. A relink
    // comes back through here too, so a reconnected (possibly upgraded)
    // server is re-asked.
    let resize_echo = remote_connect::HostLinks::peer_supports(
        cx,
        host.host_id(),
        crate::daemon::protocol::FEATURE_RESIZE_ECHO,
    );
    let size_lease = remote_connect::HostLinks::peer_supports(
        cx,
        host.host_id(),
        crate::daemon::protocol::FEATURE_SIZE_LEASE,
    );
    // The workspace's own name where it has one, the machine's otherwise —
    // what the pane's tab falls back to when nothing has titled it, and what
    // a dead link's "— disconnected" suffix hangs off.
    let label = WorkspaceStore::all(cx)
        .get(workspace)
        .and_then(|w| w.label.clone())
        .or_else(|| Some(remote_connect::route_label(cx, &host)))
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    let pane = crate::terminal::PaneWorkspace {
        workspace,
        target: host.target,
        spec,
        label,
        resize_echo,
        size_lease,
    };
    if let Ok(header) = pane.route_header() {
        remote_connect::note_origin(&header.target, &pane.target);
    }
    Some(pane)
}

pub(crate) fn pane_route_for(cx: &gpui::App, workspace: WorkspaceId) -> crate::terminal::PaneRoute {
    crate::terminal::PaneRoute::for_workspace(pane_workspace_for(cx, workspace).as_ref())
}

pub(crate) const PUMP_TICK: Duration = Duration::from_millis(250);

struct MachineLink {
    state: LinkState,
    backoff: Backoff,
    next_attempt: Option<Instant>,
    attempting: bool,
    /// What the last attempt said when it failed. `Reconnecting` overwrites
    /// `Failed` on the very next tick, so this is the only place the reason
    /// survives long enough for anyone to read it.
    last_error: Option<String>,
    /// The failure the user dismissed in the switcher, word for word. The
    /// band stays quiet while the machine keeps failing the same way and
    /// speaks again on a different reason; the link coming up forgets it.
    dismissed_error: Option<String>,
    /// The workspaces this client has sent a `WorkspaceAttach` for over the
    /// link that is up right now, whether or not the far end took it. Scoped
    /// to one link on purpose: a new link has heard nothing from us.
    attach_sent: std::collections::HashSet<WorkspaceId>,
}

/// The retry clock for one workspace's dead panes, kept while its machine's
/// control link is up. A pane whose stream dies alone — its exec channel
/// closed under it, siblings untouched — is invisible to the machine-level
/// reconnect, which only watches the control connection; this is the state
/// that keeps asking for such a pane back. Batched per workspace on purpose:
/// panes usually die together, and one clock per workspace means one dial per
/// try instead of a storm of them.
#[derive(Default)]
struct PaneRetry {
    backoff: Backoff,
    next_attempt: Option<Instant>,
    /// A batch of relinks is on the wire; the pump leaves the entry alone
    /// until it reports back, or one slow attempt would be joined by a new
    /// one every 250 ms tick.
    inflight: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkState {
    Connecting,
    Attached,
    Reconnecting,
    Failed(String),
    /// The far end refused the control hello over the dialect. The pump leaves
    /// this one alone — see `pump_tick` — so it is the one state that survives
    /// a tick without being rewritten to `Reconnecting`.
    Mismatched(String),
}

/// What the supervisor knows about one *machine's* link, for readers outside
/// this module. `RemoteStatus` answers for a single workspace; the switcher
/// draws a machine, and until it had this it had to guess from whether a
/// `HostLinks` entry happened to exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MachineStatus {
    Connecting,
    Attached,
    Reconnecting {
        attempt: u32,
        last_error: Option<String>,
    },
    Failed(String),
}

/// One stretch of being connected to a machine, or of trying to be: it lasts
/// until the user disconnects. What sets out for the machine takes the
/// engagement of its time along, and comes to nothing if that is over by the
/// time it gets back, whatever the user has asked for since.
#[derive(Clone, Default)]
pub(crate) struct Engagement(Arc<AtomicBool>);

impl Engagement {
    pub(crate) fn is_over(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn end(&self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct RemoteLinks {
    machines: std::collections::HashMap<HostId, MachineLink>,
    engagements: std::collections::HashMap<HostId, Engagement>,
    /// Panes the user closed in a workspace whose machine they had disconnected
    /// from. They are ended once it is connected again.
    ends_due: std::collections::HashMap<WorkspaceId, Vec<u64>>,
    /// The server process each machine was last seen with. Unlike `instances`
    /// it is kept up by whichever way the link came up.
    last_servers: std::collections::HashMap<HostId, String>,
    /// Dead panes being asked for again, one clock per workspace — see
    /// [`PaneRetry`].
    pane_retries: std::collections::HashMap<WorkspaceId, PaneRetry>,
    preempted: std::collections::HashMap<WorkspaceId, String>,
    /// Workspaces whose takeover the user has asked to undo, each still
    /// carrying the name of the client that displaced it — an attach that
    /// fails has to be able to put the marker back where it found it.
    reclaiming: std::collections::HashMap<WorkspaceId, String>,
    /// Workspaces with a `WorkspaceAttach` on the wire. The pump ticks four
    /// times a second and the request's deadline is ten seconds, so without
    /// this one reclaim would be sent forty times.
    attaching: std::collections::HashSet<WorkspaceId>,
    /// Workspaces this client has held at some point and still shows. Unlike
    /// `MachineLink::attach_sent` it outlives the link, which is what tells an
    /// attach that follows a reconnect from one the user asked for — see
    /// [`Claim`].
    held_before: std::collections::HashSet<WorkspaceId>,
    /// Machines the pump leaves alone until a person asks for them again:
    /// disconnected from the switcher, an authentication the user closed the
    /// sheet on rather than answered (#820), or an install that stopped short
    /// of anything a retry gets past (tty7-315, tty7-91d.33).
    suspended: std::collections::HashSet<HostId>,
    instances: std::collections::HashMap<HostId, String>,
    #[allow(
        dead_code,
        reason = "read by the prompt relay's drain, which lands with the routed auth sheet"
    )]
    pub(crate) auth: AuthSheetQueue,
    pumping: bool,
}

impl gpui::Global for RemoteLinks {}

static EVENTS: Mutex<Vec<(HostId, ControlEvent)>> = Mutex::new(Vec::new());

pub(crate) fn install_event_observer() {
    crate::daemon::control::set_event_observer(Arc::new(|host, event| {
        if let Ok(mut queue) = EVENTS.lock() {
            queue.push((host, event));
        }
    }));
}

impl RemoteLinks {
    pub(crate) fn ensure_running(cx: &mut gpui::App) {
        install_event_observer();
        if cx.default_global::<RemoteLinks>().pumping {
            return;
        }
        cx.default_global::<RemoteLinks>().pumping = true;
        cx.spawn(async move |cx| {
            loop {
                let carry_on = cx.update(pump_tick);
                if !carry_on {
                    cx.update(|cx| cx.default_global::<RemoteLinks>().pumping = false);
                    return;
                }
                cx.background_executor().timer(PUMP_TICK).await;
            }
        })
        .detach();
    }

    pub(crate) fn supervise(cx: &mut gpui::App, workspace: WorkspaceId) {
        let Some(host) = WorkspaceStore::remote_ref(cx, workspace) else {
            return;
        };
        remote_connect::register(cx);
        log::info!(
            "supervising {} for a workspace that just opened",
            host.target
        );
        RemoteLinks::ensure_running(cx);
    }

    pub(crate) fn status_of(cx: &gpui::App, workspace: WorkspaceId) -> Option<RemoteStatus> {
        let host = WorkspaceStore::remote_ref(cx, workspace)?;
        let Some(links) = cx.try_global::<RemoteLinks>() else {
            return Some(RemoteStatus::Disconnected);
        };
        // A Take Back that is still on the wire is neither of the two things it
        // sits between. It is not Preempted any more — the request to undo that
        // is out — and it is emphatically not Attached: the panes are still
        // released and the far end has not answered yet. Connecting is the
        // honest word, and it is also the one state `action_label` offers no
        // button for, so the same reclaim cannot be started twice.
        if links.reclaiming.contains_key(&workspace) {
            return Some(RemoteStatus::Connecting);
        }
        if let Some(by) = links.preempted.get(&workspace) {
            return Some(RemoteStatus::Preempted { by: by.clone() });
        }
        Some(match links.machines.get(&host.host_id()) {
            Some(link) => match &link.state {
                LinkState::Connecting => RemoteStatus::Connecting,
                LinkState::Attached => RemoteStatus::Attached,
                LinkState::Reconnecting => RemoteStatus::Reconnecting {
                    attempt: link.backoff.attempt(),
                    last_error: link.last_error.clone(),
                },
                LinkState::Failed(e) => RemoteStatus::Failed(e.clone()),
                LinkState::Mismatched(e) => RemoteStatus::ServerMismatch(e.clone()),
            },
            None => RemoteStatus::Disconnected,
        })
    }

    /// The supervisor's view of one machine, for the switcher. `None` means it
    /// has never had anything to do with this machine — not that the link is
    /// down, which is `Reconnecting`.
    pub(crate) fn machine_status(cx: &gpui::App, host: HostId) -> Option<MachineStatus> {
        let link = cx.try_global::<RemoteLinks>()?.machines.get(&host)?;
        Some(match &link.state {
            LinkState::Connecting => MachineStatus::Connecting,
            LinkState::Attached => MachineStatus::Attached,
            LinkState::Reconnecting => MachineStatus::Reconnecting {
                attempt: link.backoff.attempt(),
                last_error: link.last_error.clone(),
            },
            LinkState::Failed(e) => MachineStatus::Failed(e.clone()),
            // Failed, as far as the switcher is concerned: a parked machine is
            // not reachable and not being retried. The refusal travels with it,
            // which is all the error band needs — it already recognises one and
            // grows an Update Server button.
            LinkState::Mismatched(e) => MachineStatus::Failed(e.clone()),
        })
    }

    /// What the switcher's error band should say for this machine, if
    /// anything: the supervisor's last failure, unless an attempt is on the
    /// wire right now (the band says Connecting then, or a Try Again would
    /// look like it did nothing) or the user already dismissed this very
    /// failure.
    pub(crate) fn machine_error(cx: &gpui::App, host: HostId) -> Option<String> {
        let link = cx.try_global::<RemoteLinks>()?.machines.get(&host)?;
        if link.attempting {
            return None;
        }
        let error = match &link.state {
            LinkState::Reconnecting => link.last_error.clone()?,
            LinkState::Failed(e) | LinkState::Mismatched(e) => e.clone(),
            LinkState::Connecting | LinkState::Attached => return None,
        };
        (link.dismissed_error.as_ref() != Some(&error)).then_some(error)
    }

    /// The switcher's Dismiss on a failure the supervisor reported. Only that
    /// failure is silenced — the next different one is shown again.
    pub(crate) fn dismiss_machine_error(cx: &mut gpui::App, host: HostId, error: &str) {
        if let Some(link) = cx.default_global::<RemoteLinks>().machines.get_mut(&host) {
            link.dismissed_error = Some(error.to_string());
        }
        cx.refresh_windows();
    }

    /// The open workspaces on this machine that another client is holding.
    pub(crate) fn preempted_on(cx: &gpui::App, host: HostId) -> Vec<WorkspaceId> {
        if host.is_local() {
            return crate::ui::local_link::LocalLink::preempted(cx);
        }
        let Some(links) = cx.try_global::<RemoteLinks>() else {
            return Vec::new();
        };
        workspaces_on(cx, host)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| links.preempted.contains_key(id))
            .collect()
    }

    pub(crate) fn retry_now(cx: &mut gpui::App, workspace: WorkspaceId) {
        let Some(host) = WorkspaceStore::remote_ref(cx, workspace) else {
            return;
        };
        let links = cx.default_global::<RemoteLinks>();
        if let Some(by) = links.preempted.remove(&workspace) {
            links.reclaiming.insert(workspace, by);
        }
        RemoteLinks::retry_machine_now(cx, host.host_id());
    }

    /// Ask the supervisor to dial this machine on the next tick, backoff
    /// reset. The switcher's Try Again lands here when the failure on screen
    /// is the supervisor's: a second connect of its own would race the
    /// reconnect already scheduled, and the band would go on showing the
    /// supervisor's old reason the whole time.
    pub(crate) fn retry_machine_now(cx: &mut gpui::App, host: HostId) {
        let links = cx.default_global::<RemoteLinks>();
        links.suspended.remove(&host);
        let link = links.machines.entry(host).or_insert(MachineLink {
            state: LinkState::Reconnecting,
            backoff: Backoff::default(),
            next_attempt: None,
            attempting: false,
            last_error: None,
            dismissed_error: None,
            attach_sent: Default::default(),
        });
        link.backoff.reset();
        link.next_attempt = Some(Instant::now());
        // Leaving a park, the refusal that caused it is the *previous* answer:
        // carrying it over would put "that server is too old" back on the strip
        // underneath a fresh attempt, as though this one had failed too. Every
        // other reason is still the last thing that actually happened, and the
        // strip says so while the attempt is in flight — pressing Retry Now on
        // an unreachable machine should not cost the user the reason why.
        if matches!(link.state, LinkState::Mismatched(_)) {
            link.last_error = None;
        }
        if !link.attempting {
            link.state = LinkState::Reconnecting;
        }
        RemoteLinks::ensure_running(cx);
        cx.refresh_windows();
    }

    /// The engagement with `host` that is on, for something that sets out for
    /// it now. After a disconnect that is the user's doing, and starts another.
    fn engagement(cx: &mut gpui::App, host: HostId) -> Engagement {
        let links = cx.default_global::<RemoteLinks>();
        let engagement = links.engagements.entry(host).or_default();
        if engagement.is_over() {
            *engagement = Engagement::default();
        }
        engagement.clone()
    }

    /// The engagement with `host` that is on, for something that sets out for
    /// it without the user having asked to connect. None once they have
    /// disconnected: it is not to go there until they connect again.
    pub(crate) fn engaged_with(cx: &mut gpui::App, host: HostId) -> Option<Engagement> {
        let links = cx.default_global::<RemoteLinks>();
        let engagement = links.engagements.entry(host).or_default();
        (!engagement.is_over()).then(|| engagement.clone())
    }

    /// Ends `panes` of `workspace`, which run on its machine, `host`, or by a
    /// local route here. On a machine the user has disconnected from that waits
    /// until they connect again, as what the close does to the layout there does.
    pub(crate) fn end_panes(
        cx: &mut gpui::App,
        (host, workspace): (HostId, WorkspaceId),
        route: crate::terminal::PaneRoute,
        panes: Vec<u64>,
    ) {
        if !route.is_local() && Self::engaged_with(cx, host).is_none() {
            let due = &mut cx.default_global::<RemoteLinks>().ends_due;
            due.entry(workspace).or_default().extend(panes);
            return;
        }
        cx.background_executor()
            .spawn(async move {
                for pane in panes {
                    crate::terminal::RemoteTerminal::kill_pane_on(&route, pane);
                }
            })
            .detach();
    }

    pub(crate) fn disconnect(cx: &mut gpui::App, host: HostId) {
        let shown = workspaces_on(cx, host);
        // What waits from here on is about this server, which the pump need not
        // have seen: the link may have come up a moment ago.
        forget_panes_of_another_server(cx, host);
        let links = cx.default_global::<RemoteLinks>();
        // With none of its workspaces in a window nothing would connect to it
        // unasked, and opening one later is asking for it.
        if !shown.is_empty() {
            links.suspended.insert(host);
        }
        links.engagements.entry(host).or_default().end();
        for (_, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
            let _ = app.update(cx, |app, cx| app.call_off_connect(host, cx));
        }
        for (workspace, _) in shown {
            for view in panes_of(cx, workspace) {
                if is_on_machine(&view, host, cx) {
                    view.update(cx, |view, cx| view.disconnect_link(cx));
                }
            }
            for pending in pending_panes_of(cx, workspace) {
                pending.update(cx, |pending, cx| pending.disconnect(cx));
            }
            let links = cx.default_global::<RemoteLinks>();
            links.pane_retries.remove(&workspace);
            links.preempted.remove(&workspace);
            links.reclaiming.remove(&workspace);
            links.attaching.remove(&workspace);
            // Connecting again after this is the user's doing, so it takes.
            links.held_before.remove(&workspace);
        }
        remote_connect::HostLinks::remove(cx, host);
        cx.default_global::<RemoteLinks>().machines.remove(&host);
        crate::ui::machine_mirror::MachineMirrors::mark_host_agent_sessions_stale(cx, host);
        log::info!("disconnected from a machine at the user's request");
        cx.refresh_windows();
    }

    fn mark(cx: &mut gpui::App, host: HostId, f: impl FnOnce(&mut MachineLink)) {
        let link = cx
            .default_global::<RemoteLinks>()
            .machines
            .entry(host)
            .or_insert(MachineLink {
                state: LinkState::Connecting,
                backoff: Backoff::default(),
                next_attempt: None,
                attempting: false,
                last_error: None,
                dismissed_error: None,
                attach_sent: Default::default(),
            });
        f(link);
    }
}

fn pump_tick(cx: &mut gpui::App) -> bool {
    drain_events(cx);
    pump_auth_sheets(cx);
    pump_install_consent(cx);

    let bound = bound_machines(cx);
    if bound.is_empty() {
        let links = cx.default_global::<RemoteLinks>();
        let forgotten = links.machines.len();
        links.machines.clear();
        links.pane_retries.clear();
        links.preempted.clear();
        links.reclaiming.clear();
        links.attaching.clear();
        links.held_before.clear();
        links.suspended.clear();
        links.ends_due.clear();
        log::info!("supervisor stopped: no open remote workspace ({forgotten} link(s) dropped)");
        return false;
    }
    forget_closed_workspaces(cx);

    prune_suspended(&mut cx.default_global::<RemoteLinks>().suspended, &bound);
    let suspended = cx.default_global::<RemoteLinks>().suspended.clone();

    let now = Instant::now();
    let mut changed = false;
    for (host, target) in bound {
        if suspended.contains(&host) {
            continue;
        }
        let live = link_is_live(cx, host);
        let attempting = cx
            .try_global::<RemoteLinks>()
            .and_then(|l| l.machines.get(&host))
            .is_some_and(|l| l.attempting);

        if live {
            let mut became = false;
            RemoteLinks::mark(cx, host, |link| {
                became = link.state != LinkState::Attached;
                link.state = LinkState::Attached;
                link.backoff.reset();
                link.next_attempt = None;
                link.last_error = None;
                link.dismissed_error = None;
            });
            // A live link is not an attachment. Preemption of a GUI client
            // leaves the control connection alone (only a `dedicated` client is
            // hung up on), and a link brought up by the switcher's own connect
            // never sends `WorkspaceAttach` at all — so the far end can be
            // talking to us happily while holding none of our workspaces. This
            // runs before anything below that touches a window's contents: a
            // workspace wants to be claimed for this client before we start
            // rebuilding its tabs and their panes on the machine.
            pump_attachments(cx, host);
            // A pane whose stream died while this link stayed up: the
            // machine-level reconnect never fires for it, so the pump itself
            // asks for it back.
            pump_pane_relinks(cx, host);
            if became {
                changed = true;
                log::info!("link to {target} is attached");
                crate::ui::machine_mirror::MachineMirrors::refresh(cx, host);
                // Some window watched an earlier attempt to this machine fail
                // and is still saying so. The supervisor is the one that got
                // through, so nobody else is going to retire that.
                clear_window_failures_for(cx, &target);
                // A link this machine's windows never asked for — the switcher
                // connected it, or `finish_connect` installed it — comes up
                // without any reconnect attempt finishing, so nothing else
                // tells the windows on it that their machine can be reached
                // now. One of them may be sitting empty owing a pull.
                crate::ui::tree_sync::on_link_up(cx, host);
            }
            continue;
        }
        if attempting {
            continue;
        }

        // A route that no longer resolves — the profile was deleted, or the
        // alias left the ssh config — can only fail, deterministically and
        // forever (#485). Park the entry: drop any dead link state, but no
        // backoff, no attempt, no error. Its label comes from the route
        // snapshot, and the switcher offers to forget it.
        let resolvable = remote_connect::route_resolvable(cx, &target);
        if remote_connect::HostLinks::get(cx, host).is_some() {
            remote_connect::HostLinks::remove(cx, host);
            if resolvable {
                log::info!("lost the control connection to {target}; reconnecting");
            }
        }
        // The node is unavailable: keep its last synced summaries and mark
        // them stale until a reconnect lands a fresh tree sync.
        crate::ui::machine_mirror::MachineMirrors::mark_host_agent_sessions_stale(cx, host);
        if !resolvable {
            continue;
        }

        let due = {
            let mut due = false;
            RemoteLinks::mark(cx, host, |link| {
                // Parked on a dialect refusal: the answer is known, so no
                // backoff and no attempt counter. What gets out of it is
                // normally a person — `retry_now`, which the Update Server flow
                // ends in, or a manual connect the `live` branch above adopts.
                //
                // But this machine's build is not ours to know. Someone else's
                // client can update that server, and the machine can come back
                // from a reboot on a build that speaks to us; nothing tells us
                // when. So look again on a slow clock — far enough apart that
                // it is not the retry loop this replaced, close enough that a
                // machine which quietly got fixed does not sit here claiming to
                // be broken for the rest of the session.
                if matches!(link.state, LinkState::Mismatched(_)) {
                    match link.next_attempt {
                        None => link.next_attempt = Some(now + PARKED_RECHECK),
                        Some(at) if at <= now => {
                            due = true;
                            link.next_attempt = None;
                        }
                        Some(_) => {}
                    }
                    return;
                }
                if !matches!(link.state, LinkState::Reconnecting) {
                    changed = true;
                    link.state = LinkState::Reconnecting;
                }
                // Whatever we told the far end went down with the link.
                link.attach_sent.clear();
                match link.next_attempt {
                    // Scheduling is not failing: the counter moves in
                    // `finish_attempt` when an attempt actually comes back
                    // wrong, so the strip's "attempt N" stays the number of
                    // tries that really happened, not one ahead of it.
                    None => link.next_attempt = Some(now + link.backoff.delay()),
                    Some(at) if at <= now => {
                        due = true;
                        link.next_attempt = None;
                    }
                    Some(_) => {}
                }
            });
            due
        };
        if due {
            launch_attempt(cx, host, target);
            changed = true;
        }
    }

    if changed {
        cx.refresh_windows();
    }
    true
}

/// A workspace whose window has closed is forgotten, so opening it again later
/// is an open like any other and takes the workspace.
fn forget_closed_workspaces(cx: &mut gpui::App) {
    let open: std::collections::HashSet<WorkspaceId> = WorkspaceStore::all(cx)
        .views
        .iter()
        .filter(|w| w.open)
        .map(|w| w.id)
        .collect();
    let links = cx.default_global::<RemoteLinks>();
    links.held_before.retain(|id| open.contains(id));
    // What the closes were to do to the layout is forgotten too: the tabs are
    // still in it, for whoever opens the workspace next.
    links.ends_due.retain(|id, _| open.contains(id));
}

/// The workspaces on this machine the far end has not been told about yet,
/// marked as in flight on the way out so the next tick leaves them alone.
///
/// Two things land here. A Take Back sits in `reclaiming` until an attach
/// answers for it, and a workspace nobody has ever attached over the link that
/// is up now is just as detached as one that was displaced — `connect_blocking`
/// brings a control link up and stops there, so every switcher-initiated
/// connect used to leave the daemon with no attachment at all.
///
/// A workspace someone else is holding is deliberately left out: taking it back
/// is the user's call, not the pump's.
fn reclaims_due(cx: &mut gpui::App, host: HostId) -> Vec<(WorkspaceId, String)> {
    let open = workspaces_on(cx, host);
    let links = cx.default_global::<RemoteLinks>();
    let sent = links
        .machines
        .get(&host)
        .map(|link| link.attach_sent.clone())
        .unwrap_or_default();
    let due: Vec<(WorkspaceId, String)> = open
        .into_iter()
        .filter(|(id, _)| !links.attaching.contains(id))
        .filter(|(id, _)| !links.preempted.contains_key(id))
        .filter(|(id, _)| links.reclaiming.contains_key(id) || !sent.contains(id))
        .collect();
    for (id, _) in &due {
        links.attaching.insert(*id);
    }
    due
}

/// How an attach asks for a workspace — the remote twin of the claim a window
/// on the daemon's own machine makes (`local_link`), and under the same rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    /// Take it, whoever holds it now. For something the user did: opening the
    /// workspace, or Take Back.
    Take,
    /// Claim it only if nobody else is holding it, and otherwise yield. For an
    /// attach the user did not ask for: this client held the workspace, lost
    /// its link, and is putting itself back after the reconnect. Nothing but an
    /// explicit act ever takes a workspace back, or a client that slept through
    /// somebody else taking it would take it straight back on waking, and the
    /// two would trade it for as long as the first kept dozing off.
    IfFree,
}

/// What a claim came back with.
#[derive(Debug, PartialEq, Eq)]
enum ClaimOutcome {
    Attached {
        took_over_from: Option<String>,
    },
    /// An `IfFree` claim found another client holding the workspace.
    HeldBy(String),
    Failed(String),
}

fn claim_for(links: &RemoteLinks, workspace: WorkspaceId) -> Claim {
    if links.held_before.contains(&workspace) && !links.reclaiming.contains_key(&workspace) {
        Claim::IfFree
    } else {
        Claim::Take
    }
}

/// Who holds `attachment`, if that is someone other than `me`. This machine's
/// own name does not count: it is also what a connection of ours that the far
/// end has not noticed is gone yet would be holding the workspace as, and
/// putting that one back is exactly what a reconnect is for.
fn held_by_other(
    attachment: Option<&tty7_core::core::machine::Attachment>,
    me: &str,
) -> Option<String> {
    attachment
        .map(|held| held.hostname.as_str())
        .filter(|holder| !holder.is_empty() && *holder != me)
        .map(str::to_string)
}

fn claim_blocking(
    client: &crate::daemon::control::ControlClient,
    key: &str,
    claim: Claim,
    engagement: &Engagement,
) -> ClaimOutcome {
    if claim == Claim::IfFree
        && let Ok(workspace) = key.parse::<WorkspaceId>()
        && let Ok(ReplyOk::WorkspaceTree(tree)) =
            client.call(ControlRequest::WorkspaceTree { workspace })
        && let Some(by) =
            held_by_other(tree.attachment.as_ref(), &remote_connect::client_hostname())
    {
        // A race with another client claiming it between this read and the
        // attach below is possible and harmless: that client is told it was
        // taken over, and keeps its Take Back.
        return ClaimOutcome::HeldBy(by);
    }
    // Asked for now, it would only be taken from somebody.
    if engagement.is_over() {
        return ClaimOutcome::Failed("the user has disconnected".into());
    }
    match client.call(ControlRequest::WorkspaceAttach {
        id: key.to_string(),
    }) {
        Ok(ReplyOk::Attached { took_over_from }) => ClaimOutcome::Attached { took_over_from },
        Ok(other) => ClaimOutcome::Failed(format!("WorkspaceAttach answered {other:?}")),
        Err(e) => ClaimOutcome::Failed(e.to_string()),
    }
}

/// A workspace the reconnect found in someone else's hands. The link is up and
/// the far end has been told about it, so the pump has nothing left to send.
fn yield_after_reconnect(cx: &mut gpui::App, host: HostId, workspace: WorkspaceId, by: String) {
    let links = cx.default_global::<RemoteLinks>();
    links.reclaiming.remove(&workspace);
    links.pane_retries.remove(&workspace);
    RemoteLinks::mark(cx, host, |link| {
        link.attach_sent.insert(workspace);
    });
    yield_workspace(cx, workspace, by);
}

/// The window on `workspace` stops driving it because `by` has it: the same
/// thing the server's `Preempted` push does, for a client that was not there
/// to hear it.
fn yield_workspace(cx: &mut gpui::App, workspace: WorkspaceId, by: String) {
    cx.default_global::<RemoteLinks>()
        .preempted
        .insert(workspace, by);
    release_panes(cx, workspace);
    crate::ui::tree_sync::on_preempted(cx, workspace);
}

fn pump_attachments(cx: &mut gpui::App, host: HostId) {
    let Some(link) = remote_connect::HostLinks::get(cx, host) else {
        return;
    };
    for (workspace, key) in reclaims_due(cx, host) {
        let claim = claim_for(cx.default_global::<RemoteLinks>(), workspace);
        // Never on the UI thread: the request's deadline is ten seconds, and a
        // far end that has stopped answering would freeze every window.
        let client = Arc::clone(link.client());
        let engagement = RemoteLinks::engagement(cx, host);
        let for_claim = engagement.clone();
        cx.spawn(async move |cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { claim_blocking(&client, &key, claim, &for_claim) })
                .await;
            if !engagement.is_over() {
                cx.update(|cx| finish_reclaim(cx, host, workspace, outcome));
            }
        })
        .detach();
    }
}

fn finish_reclaim(cx: &mut gpui::App, host: HostId, workspace: WorkspaceId, outcome: ClaimOutcome) {
    let reclaimed = {
        let links = cx.default_global::<RemoteLinks>();
        links.attaching.remove(&workspace);
        match &outcome {
            ClaimOutcome::Attached { .. } => {
                links.held_before.insert(workspace);
                links.reclaiming.remove(&workspace).is_some()
            }
            // Somebody else has it, and said so: the takeover stands.
            ClaimOutcome::HeldBy(_) => {
                links.reclaiming.remove(&workspace);
                false
            }
            // Put the takeover back on the strip. The user asked to undo it and
            // it did not happen, so the window is still read-only and the Take
            // Back button is still the only thing that can change that.
            ClaimOutcome::Failed(_) => {
                if let Some(by) = links.reclaiming.remove(&workspace) {
                    links.preempted.insert(workspace, by);
                }
                false
            }
        }
    };
    let failure = match &outcome {
        ClaimOutcome::Attached {
            took_over_from: Some(who),
        } => {
            log::info!("workspace {workspace} taken back from {who}");
            None
        }
        ClaimOutcome::Attached { .. } => None,
        ClaimOutcome::HeldBy(by) => {
            log::info!("workspace {workspace} is being driven by {by}; leaving it to them");
            None
        }
        ClaimOutcome::Failed(e) => {
            log::warn!("could not attach to workspace {workspace}: {e}");
            Some(e.clone())
        }
    };
    RemoteLinks::mark(cx, host, |link| {
        // Sent either way. A refusal that repeats every 250ms would be a flood,
        // and the user has a Take Back button for the one case worth retrying.
        link.attach_sent.insert(workspace);
        if failure.is_some() {
            link.last_error = failure.clone();
        }
    });
    if let ClaimOutcome::HeldBy(by) = outcome {
        yield_workspace(cx, workspace, by);
    }
    if reclaimed {
        // The other client had this workspace for a while and may have moved
        // every pane in it. Only the tree knows what it looks like now.
        crate::ui::tree_sync::resync_window_from_tree(cx, workspace);
        refresh_window_shells(cx, workspace);
    }
    cx.refresh_windows();
}

/// Retire what the *windows* still say about a failed connect to this machine.
///
/// `ConnectFlow::Failed` and `remote_host_errors` belong to whichever window
/// ran the manual attempt, and the switcher paints both in preference to
/// anything the supervisor knows. A link the supervisor brought up on its own
/// therefore leaves the last failure on screen forever, because the window that
/// recorded it never hears that the machine came back.
pub(crate) fn clear_window_failures_for(cx: &mut gpui::App, target: &RemoteTarget) {
    let host = target.host_id();
    for (_, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
        let Some(app) = app.upgrade() else {
            continue;
        };
        let key = target.to_string();
        app.update(cx, |app, cx| {
            let failed = match &app.connect {
                Some(ConnectFlow::Failed { choice, .. }) if choice.target.host_id() == host => {
                    Some(choice.target.clone())
                }
                _ => None,
            };
            let had_error = app.remote_host_errors.remove(&key).is_some();
            match failed {
                Some(target) => app.clear_remote_host_error(&target),
                None if !had_error => return,
                None => {}
            }
            cx.notify();
        });
    }
}

fn prune_suspended(
    suspended: &mut std::collections::HashSet<HostId>,
    bound: &[(HostId, RemoteTarget)],
) {
    suspended.retain(|host| bound.iter().any(|(id, _)| id == host));
}

/// Does this machine's entry survive a profile deletion (#485)? A live link
/// or an in-flight attempt does: the connection holds an authenticated spec,
/// not a profile reference, and forgetting the entry would release the link
/// under any window still attached to it.
pub(crate) fn link_alive_or_connecting(cx: &mut gpui::App, host: HostId) -> bool {
    if remote_connect::HostLinks::get(cx, host).is_some() {
        return true;
    }
    cx.try_global::<RemoteLinks>()
        .and_then(|links| links.machines.get(&host))
        .is_some_and(|link| link.attempting || matches!(link.state, LinkState::Connecting))
}

fn bound_machines(cx: &gpui::App) -> Vec<(HostId, RemoteTarget)> {
    let mut out: Vec<(HostId, RemoteTarget)> = Vec::new();
    for workspace in &WorkspaceStore::all(cx).views {
        let Some(host) = workspace.host.as_ref() else {
            continue;
        };
        if !workspace.open {
            continue;
        }
        let id = host.host_id();
        if !out.iter().any(|(seen, _)| *seen == id) {
            out.push((id, host.target.clone()));
        }
    }
    out
}

fn workspaces_on(cx: &gpui::App, host: HostId) -> Vec<(WorkspaceId, String)> {
    WorkspaceStore::all(cx)
        .views
        .iter()
        .filter(|w| w.open)
        .filter_map(|w| {
            let remote = w.host.as_ref()?;
            (remote.host_id() == host).then(|| (w.id, remote.store_key()))
        })
        .collect()
}

pub(crate) fn drain_events(cx: &mut gpui::App) {
    let events = match EVENTS.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => return,
    };
    for (host, event) in events {
        match event {
            // This computer's own daemon: the windows here hold its workspaces
            // by their tree ids, through `LocalLink`'s claims.
            ControlEvent::Preempted { workspace, by } if host.is_local() => {
                crate::ui::local_link::LocalLink::on_preempted(cx, &workspace, by);
            }
            ControlEvent::Preempted { workspace, by } => {
                let Some(id) = client_id_for(cx, host, &workspace) else {
                    log::warn!(
                        "preempted on {host:?} for a workspace this client has no window on"
                    );
                    continue;
                };
                log::info!("workspace {id} was taken over by {by}");
                yield_workspace(cx, id, by);
                cx.refresh_windows();
            }
            ControlEvent::Layout { workspace, delta } => {
                crate::ui::tree_sync::on_layout_delta(cx, host, &workspace, delta);
            }
            ControlEvent::AgentSessionActivity { id, revision } => {
                crate::ui::tree_sync::on_agent_session_activity(cx, host, id, revision);
            }
            ControlEvent::LayoutResync => {
                log::info!("{host:?} dropped layout deltas for this client; re-pulling");
                crate::ui::machine_mirror::MachineMirrors::refresh(cx, host);
                for (workspace, _) in crate::ui::windows::WindowRegistry::open_windows(cx) {
                    if WorkspaceStore::host_of(cx, workspace) != host {
                        continue;
                    }
                    if workspace_is_preempted(cx, workspace) {
                        continue;
                    }
                    crate::ui::tree_sync::resync_window_from_tree(cx, workspace);
                }
            }
            ControlEvent::GuiOpen { workspace, .. } if host.is_local() && workspace.is_some() => {
                let workspace = workspace.expect("guarded above");
                crate::ui::windows::open_named_workspace_from_cli(cx, workspace);
            }
            ControlEvent::GuiOpen { path, .. } if host.is_local() => {
                crate::ui::windows::open_from_cli(cx, path.map(std::path::PathBuf::from));
            }
            other => log::debug!("unhandled control event from {host:?}: {other:?}"),
        }
    }
}

fn reconnect_after_restart(origin: &str, cx: &mut gpui::App) {
    // The mismatch note this machine's old daemon earned is answered now —
    // the replacement just put a server of our dialect there. Left in the
    // queue it outlives the fix, and the next successful connect raises it
    // again as a second "update this server?" about a server that was
    // already updated.
    crate::daemon::install::forget_remote_mismatch(origin);
    let Some(host) = remote_connect::origin_host(origin) else {
        return;
    };
    remote_connect::HostLinks::remove(cx, host);
    for (workspace, _) in workspaces_on(cx, host) {
        RemoteLinks::retry_now(cx, workspace);
    }
    RemoteLinks::ensure_running(cx);
    cx.refresh_windows();
}

fn client_id_for(cx: &gpui::App, host: HostId, store_key: &str) -> Option<WorkspaceId> {
    workspaces_on(cx, host)
        .into_iter()
        .find(|(_, key)| key == store_key)
        .map(|(id, _)| id)
}

fn launch_attempt(cx: &mut gpui::App, host: HostId, target: RemoteTarget) {
    // Not `target.to_string()`: a `Profile` target spells itself as its config
    // UUID, and this label is what the failure the strip shows names the
    // machine (#485). The reconnect banner beside it already reads the live
    // config for the same name, so the two disagreed mid-sentence.
    let label = remote_connect::target_label(cx, &target);
    let header = match remote_connect::control_route(&target, cx) {
        Ok(header) => header,
        // Nothing was dialled, and the attempt still failed like any other: the
        // strip says why, and the clock tries again, because what is wrong is
        // in the host list and may be put right there at any time.
        Err(e) => return finish_attempt(cx, host, &target, Err(e)),
    };
    let claims: Vec<(String, Claim)> = {
        let open = workspaces_on(cx, host);
        let links = cx.default_global::<RemoteLinks>();
        open.into_iter()
            .map(|(id, key)| (key, claim_for(links, id)))
            .collect()
    };

    RemoteLinks::mark(cx, host, |link| link.attempting = true);
    // Same bookkeeping the switcher's own connect does, and for the same
    // reason — see `connect_to_host`. An entry left behind here is worse than
    // a stale caption: the strip and the switcher both draw an install in
    // flight *instead of* the failure and its button, so a machine that needed
    // Update Server sat under a frozen bar at 100% with nothing to press,
    // counting attempts, for the rest of the session. The automatic path is
    // the one that reaches this state, because it is the one that retries.
    remote_connect::clear_install_progress(host);
    let for_finish = target.clone();
    let engagement = RemoteLinks::engagement(cx, host);
    let for_claims = engagement.clone();
    cx.spawn(async move |cx| {
        let label_for_task = label.clone();
        let outcome = cx
            .background_executor()
            .spawn(async move {
                let connected = remote_connect::connect_blocking(&target, header, &label_for_task)?;
                // What the far end was actually told, so the pump does not go
                // on to send the same attach a second time over this link.
                let mut sent: Vec<(String, ClaimOutcome)> = Vec::new();
                for (key, claim) in claims {
                    if for_claims.is_over() {
                        break;
                    }
                    let client = connected.host.client();
                    let outcome = claim_blocking(client, &key, claim, &for_claims);
                    match &outcome {
                        ClaimOutcome::Attached {
                            took_over_from: Some(who),
                        } => log::info!("took workspace {key} back from {who}"),
                        ClaimOutcome::HeldBy(by) => {
                            log::info!(
                                "workspace {key} is being driven by {by}; leaving it to them"
                            )
                        }
                        ClaimOutcome::Failed(e) => {
                            log::warn!("could not attach to workspace {key}: {e}");
                            continue;
                        }
                        ClaimOutcome::Attached { .. } => {}
                    }
                    sent.push((key, outcome));
                }
                Ok::<_, String>((connected, sent))
            })
            .await;
        if engagement.is_over() {
            log::info!("the user disconnected from {label} while it was being dialled");
            remote_connect::clear_install_progress(host);
            return;
        }
        cx.update(|cx| finish_attempt(cx, host, &for_finish, outcome));
    })
    .detach();
}

/// Whether this machine's link is up, however it came up.
fn link_is_live(cx: &mut gpui::App, host: HostId) -> bool {
    remote_connect::HostLinks::get(cx, host).is_some_and(|h| h.client().is_connected())
}

fn finish_attempt(
    cx: &mut gpui::App,
    host: HostId,
    target: &RemoteTarget,
    outcome: Result<(remote_connect::Connected, Vec<(String, ClaimOutcome)>), String>,
) {
    // Nothing is being installed once the attempt is back, whichever way it
    // went. Retiring it here is what lets the failure — and the button that
    // answers it — reach the screen at all.
    remote_connect::clear_install_progress(host);
    let label = remote_connect::target_label(cx, target);
    match outcome {
        Ok((connected, sent)) => {
            let restarted = server_restarted(cx, host, &connected.host);
            let rows = connected.rows.clone();
            remote_connect::HostLinks::insert(cx, connected.host, connected.home);
            // Every successful attach carries the machine's own workspace
            // listing, not just the switcher's explicit connect: a workspace
            // another client created on this machine only becomes visible
            // here if this path merges the listing too.
            let listing: Vec<(WorkspaceId, String, u64)> = rows
                .iter()
                .map(|r| (r.id, r.name.clone(), r.last_active))
                .collect();
            WorkspaceStore::sync_remote(cx, target, &listing);
            for (_, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
                let Some(app) = app.upgrade() else {
                    continue;
                };
                app.update(cx, |app, cx| {
                    app.host_snapshots.insert(
                        host,
                        crate::ui::switcher::HostSnapshot {
                            target: target.clone(),
                            rows: rows.clone(),
                        },
                    );
                    cx.notify();
                });
            }
            let mut relinks = RelinkWaves::default();
            for (id, key) in workspaces_on(cx, host) {
                let answer = sent.iter().find(|(sent_key, _)| *sent_key == key);
                if let Some((_, ClaimOutcome::HeldBy(by))) = answer {
                    // Somebody else drove it while this client was away, so it
                    // comes back taken over, not rebuilt: the panes stay let
                    // go of until the user takes the workspace back.
                    yield_after_reconnect(cx, host, id, by.clone());
                    continue;
                }
                let reclaimed = {
                    let links = cx.default_global::<RemoteLinks>();
                    if answer.is_some_and(|(_, o)| matches!(o, ClaimOutcome::Attached { .. })) {
                        links.held_before.insert(id);
                    }
                    links.preempted.remove(&id).is_some() | links.reclaiming.remove(&id).is_some()
                };
                if answer.is_some() {
                    RemoteLinks::mark(cx, host, |link| {
                        link.attach_sent.insert(id);
                    });
                }
                if restarted || reclaimed {
                    crate::ui::tree_sync::resync_window_from_tree(cx, id);
                } else {
                    claim_relinks(cx, id, &mut relinks);
                    crate::ui::tree_sync::hydrate_window_from_tree(cx, id);
                }
                // Whatever a pane's retry clock said about the old link is
                // stale on the new one; the pump re-collects survivors fresh.
                cx.default_global::<RemoteLinks>().pane_retries.remove(&id);
                refresh_window_shells(cx, id);
            }
            // Across every window on the machine, so one window's background
            // tabs do not crowd out another's tab on screen.
            dial_relinks(cx, relinks);
            RemoteLinks::mark(cx, host, |link| {
                link.state = LinkState::Attached;
                link.backoff.reset();
                link.next_attempt = None;
                link.attempting = false;
                link.last_error = None;
            });
            clear_window_failures_for(cx, target);
            log::info!("reconnected to {label}");
        }
        Err(e) => {
            // A dialect refusal is not a transient failure. Both builds are
            // fixed, so the next attempt fails identically and the one after
            // that too; all the backoff buys is a strip that counts to thirty
            // for the rest of the session. Park it and give the user the move
            // that actually changes the answer.
            let parked = crate::daemon::control::is_dialect_refusal(&e);
            // Somebody closed the password sheet. Retrying that is retrying a
            // question the user has already answered, and the backoff answers
            // it again a second later and every thirty seconds after that —
            // which is the half of #820 where the window "cannot be closed".
            // Suspend the machine instead: the strip says why and offers
            // Retry, which is the user asking to be asked again.
            let declined = !parked && crate::daemon::ssh::is_auth_declined(&e);
            // The install stopped: no server on this computer to install
            // there, or none tty7's server here speaks to, or a machine no
            // server runs on, or an install nobody confirmed. Every attempt
            // finds the same until someone changes something here or says
            // yes, so it waits like a declined prompt, for Retry. Each attempt
            // it would make also probes the machine over SSH again — and with
            // a server of the wrong dialect, uploads it there and deletes it
            // again. Retry asks again whether to install.
            let stopped = (!parked && !declined)
                .then(|| crate::daemon::install::InstallStop::of(&e))
                .flatten();
            // All of them wait for the user rather than the clock.
            let waits = declined || stopped.is_some();
            if parked {
                log::warn!("{label} is served by a build this one cannot speak to: {e}");
            } else if stopped.is_some() {
                log::warn!("not reconnecting to {label} until asked: {e}");
            } else if declined {
                log::info!("not reconnecting to {label}: {e}");
            } else {
                log::warn!("reconnect to {label} failed: {e}");
            }
            crate::ui::machine_mirror::MachineMirrors::mark_host_agent_sessions_stale(cx, host);
            RemoteLinks::mark(cx, host, |link| {
                link.attempting = false;
                link.state = if parked {
                    LinkState::Mismatched(e.clone())
                } else if waits {
                    LinkState::Failed(e.clone())
                } else {
                    LinkState::Reconnecting
                };
                if !parked && !waits {
                    // The counter is the number of attempts that came back
                    // wrong. It moves here, not when the pump schedules one:
                    // a first try still in flight is attempt 1 on the strip,
                    // not attempt 2. A parked look stays off the backoff.
                    link.backoff.advance();
                }
                link.next_attempt = None;
                link.last_error = Some(e.clone());
            });
            // `Failed` on its own is not a park — the pump rewrites every
            // state but `Mismatched` back to `Reconnecting` on its next tick.
            // This is what actually stops the clock, and `retry_now` and the
            // switcher's own connect are what start it again.
            //
            // Unless another way in got through while this attempt was out —
            // the switcher's own connect, once the server was put in place.
            // The pump passes over a suspended machine before it looks for a
            // live link, so parking it now would leave the strip saying it is
            // not connected over a link that is up. (A connect that lands
            // after this attempt came back lifts the park itself, in
            // `finish_connect`.)
            if waits && !link_is_live(cx, host) {
                cx.default_global::<RemoteLinks>().suspended.insert(host);
            }
        }
    }
    cx.refresh_windows();
}

type TerminalViewEntity = gpui::Entity<crate::terminal::view::TerminalView>;

/// One pane claimed for a relink, and what dialling for it takes.
struct PaneRelink {
    view: TerminalViewEntity,
    workspace: WorkspaceId,
    route: crate::terminal::PaneRoute,
    plan: (u64, crate::terminal::TermSize, u16, u16),
    engagement: Engagement,
}

/// What a machine-level reconnect owes its panes, in two waves.
///
/// Every relink replays its pane's whole ring, and they all share the one
/// link. Dialled at once, the pane the user is looking at gets a 1/N share
/// and finishes with the rest — on a machine with thirty panes over a slow
/// path, that is the whole wait. The front wave (each window's tab on screen)
/// goes first and has the link to itself until its replays settle; the back
/// wave follows.
#[derive(Default)]
struct RelinkWaves {
    front: Vec<PaneRelink>,
    back: Vec<PaneRelink>,
}

/// The longest the back wave waits on the front one. Long enough for a front
/// pane's replay over a slow path; short enough that a front replay that never
/// reports settled (a reader stuck behind a stalled link) costs the other
/// panes a bounded delay rather than their relink.
const FRONT_WAVE_HEAD_START: Duration = Duration::from_secs(15);
const FRONT_WAVE_POLL: Duration = Duration::from_millis(50);

fn engagement_for(cx: &mut gpui::App, workspace: WorkspaceId) -> Engagement {
    match WorkspaceStore::remote_ref(cx, workspace) {
        Some(host) => RemoteLinks::engagement(cx, host.host_id()),
        None => Engagement::default(),
    }
}

/// Claims every pane `workspace` has on its machine for a relink and files it
/// in `waves`. Nothing happened to the others: see [`is_on_machine`].
///
/// Claimed here, before any dial, so the pump's sweep — which runs every
/// 250 ms and sees these panes as dead until they adopt — does not fire a
/// second `Attach` for the same pane and kick this one off the daemon's single
/// subscriber slot. That holds for the back wave too, while it waits its turn.
fn claim_relinks(cx: &mut gpui::App, workspace: WorkspaceId, waves: &mut RelinkWaves) {
    let route = pane_route_for(cx, workspace);
    if matches!(route, crate::terminal::PaneRoute::Local) {
        return;
    }
    let host = WorkspaceStore::host_of(cx, workspace);
    let (mut front, mut back) = panes_front_first_of(cx, workspace);
    front.retain(|view| is_on_machine(view, host, cx));
    back.retain(|view| is_on_machine(view, host, cx));
    if front.is_empty() && back.is_empty() {
        return;
    }
    let engagement = engagement_for(cx, workspace);
    log::info!(
        "relinking {} pane(s) of workspace {workspace}, {} on screen first",
        front.len() + back.len(),
        front.len()
    );
    for (views, wave) in [(front, &mut waves.front), (back, &mut waves.back)] {
        for view in views {
            let plan = view.update(cx, |view, _| {
                view.mark_relinking();
                view.relink_plan()
            });
            wave.push(PaneRelink {
                view,
                workspace,
                route: route.clone(),
                plan,
                engagement: engagement.clone(),
            });
        }
    }
}

/// Dials `waves`: the front at once, the back once every front replay has
/// settled (or [`FRONT_WAVE_HEAD_START`] runs out). A back pane the user
/// brings on screen in the meantime goes at once.
fn dial_relinks(cx: &mut gpui::App, waves: RelinkWaves) {
    let RelinkWaves { front, mut back } = waves;
    if front.is_empty() || back.is_empty() {
        for relink in front.into_iter().chain(back) {
            dial_relink(cx, relink, None);
        }
        return;
    }
    let ahead: Vec<FrontSlot> = front
        .into_iter()
        .map(|relink| {
            let slot = FrontSlot::default();
            dial_relink(cx, relink, Some(slot.clone()));
            slot
        })
        .collect();
    cx.spawn(async move |cx| {
        let started = Instant::now();
        loop {
            let settled = ahead.iter().all(FrontSlot::settled);
            if settled || started.elapsed() >= FRONT_WAVE_HEAD_START {
                break;
            }
            cx.background_executor().timer(FRONT_WAVE_POLL).await;
            // A tab switched to while it waits is on screen now; it does not
            // wait behind panes the user has stopped looking at.
            let promoted: Vec<PaneRelink> = cx.update(|cx| {
                let (now, later) = std::mem::take(&mut back)
                    .into_iter()
                    .partition(|relink: &PaneRelink| relink.view.read(cx).is_displayed());
                back = later;
                now
            });
            if !promoted.is_empty() {
                cx.update(|cx| {
                    for relink in promoted {
                        dial_relink(cx, relink, None);
                    }
                });
            }
        }
        log::info!(
            "front panes settled in {:?}; relinking the other {}",
            started.elapsed(),
            back.len()
        );
        cx.update(|cx| {
            for relink in back {
                // Its tab may have closed while it waited; a pane no window
                // holds any more is not asked back.
                if panes_of(cx, relink.workspace).contains(&relink.view) {
                    dial_relink(cx, relink, None);
                } else {
                    relink.view.update(cx, |view, _| view.relink_settled());
                }
            }
        });
    })
    .detach();
}

/// Where one front-wave relink has got to, for the back wave to wait on.
#[derive(Clone, Default)]
struct FrontSlot(Rc<RefCell<FrontState>>);

#[derive(Default)]
enum FrontState {
    #[default]
    Dialling,
    Replaying(Arc<AtomicBool>),
    Over,
}

impl FrontSlot {
    fn settled(&self) -> bool {
        match &*self.0.borrow() {
            FrontState::Dialling => false,
            FrontState::Replaying(flag) => flag.load(Ordering::Acquire),
            FrontState::Over => true,
        }
    }

    fn set(&self, state: FrontState) {
        *self.0.borrow_mut() = state;
    }
}

fn dial_relink(cx: &mut gpui::App, relink: PaneRelink, slot: Option<FrontSlot>) {
    let PaneRelink {
        view,
        route,
        plan: (pane_id, size, cell_w, cell_h),
        engagement,
        ..
    } = relink;
    if engagement.is_over() {
        return;
    }
    let opening = route.clone();
    let for_attach = engagement.clone();
    cx.spawn(async move |cx| {
        let opened = cx
            .background_executor()
            .spawn(async move {
                let wanted = || !for_attach.is_over();
                crate::terminal::RemoteTerminal::open_relink(
                    &opening, pane_id, size, cell_w, cell_h, wanted,
                )
                .map_err(|e| e.to_string())
            })
            .await;
        let state = match opened {
            _ if engagement.is_over() => FrontState::Over,
            Ok((stream, buffered)) => view.update(cx, |view, cx| {
                match view.adopt_relink(stream, buffered, &route, size, cell_w, cell_h, cx) {
                    Ok(()) => FrontState::Replaying(view.replay_settled()),
                    Err(e) => {
                        view.relink_settled();
                        log::warn!("pane {pane_id} re-attached but could not be adopted: {e}");
                        FrontState::Over
                    }
                }
            }),
            Err(e) => {
                view.update(cx, |view, _| view.relink_settled());
                log::warn!("could not relink pane {pane_id}: {e}");
                FrontState::Over
            }
        };
        if let Some(slot) = slot {
            slot.set(state);
        }
    })
    .detach();
}

/// Finds panes whose links died while their machine's control link stayed up,
/// and asks for them back on a per-workspace backoff. Runs from the pump's
/// `live` branch, so a machine that is unreachable never gets here — its
/// panes come back through `claim_relinks` when the machine-level reconnect
/// lands.
fn pump_pane_relinks(cx: &mut gpui::App, host: HostId) {
    let now = Instant::now();
    forget_panes_of_another_server(cx, host);
    for (id, _) in workspaces_on(cx, host) {
        // Released panes are gone on purpose (preempted, or a Take Back on
        // the wire); an attach still in flight will rebuild them itself.
        let paused = {
            let links = cx.default_global::<RemoteLinks>();
            links.preempted.contains_key(&id)
                || links.reclaiming.contains_key(&id)
                || links.attaching.contains(&id)
        };
        if paused {
            continue;
        }
        end_panes_due(cx, host, id);
        start_disconnected_panes_over(cx, id);
        let dead: Vec<_> = panes_of(cx, id)
            .into_iter()
            .filter(|view| view.read(cx).wants_relink())
            .collect();
        if dead.is_empty() {
            // A batch on the wire owns the clock until it reports back — its
            // panes read as claimed, not dead, and dropping the entry here
            // would throw away the backoff the batch is about to advance.
            let links = cx.default_global::<RemoteLinks>();
            if !links.pane_retries.get(&id).is_some_and(|r| r.inflight) {
                links.pane_retries.remove(&id);
            }
            continue;
        }
        let due = {
            let retry = cx
                .default_global::<RemoteLinks>()
                .pane_retries
                .entry(id)
                .or_default();
            match (retry.inflight, retry.next_attempt) {
                (true, _) => false,
                // First sighting: ask right away. The backoff only starts
                // once an attempt has actually come back wrong.
                (false, None) => true,
                (false, Some(at)) => at <= now,
            }
        };
        if due {
            relink_dead_panes(cx, id, dead);
        }
    }
}

/// Ends the panes of `workspace` that were closed while the user had disconnected
/// from its machine, but for those of a tab they have opened again since.
fn end_panes_due(cx: &mut gpui::App, host: HostId, workspace: WorkspaceId) {
    let links = cx.default_global::<RemoteLinks>();
    let Some(due) = links.ends_due.remove(&workspace) else {
        return;
    };
    let coming = pending_panes_of(cx, workspace);
    let coming = coming.iter().filter_map(|p| p.read(cx).spawn.restore_pane);
    let mut shown: Vec<u64> = coming.collect();
    let mut up = panes_of(cx, workspace);
    up.retain(|view| is_on_machine(view, host, cx));
    shown.extend(up.iter().map(|view| view.read(cx).pane_id));
    let panes = due.into_iter().filter(|pane| !shown.contains(pane));
    // The way there as it is now: the user may have changed it meanwhile.
    let route = pane_route_for(cx, workspace);
    RemoteLinks::end_panes(cx, (host, workspace), route, panes.collect());
}

/// Asks again for the panes of `workspace` a disconnect kept from coming up.
///
/// Not while its layout is being pulled: after a restart of the server over
/// there the window is rebuilt from that, and a pane asked for by its old slot
/// would be refused and have a new shell started in its place meanwhile.
fn start_disconnected_panes_over(cx: &mut gpui::App, workspace: WorkspaceId) {
    if crate::ui::tree_sync::layout_is_being_pulled(cx, workspace) {
        return;
    }
    for pending in pending_panes_of(cx, workspace) {
        pending.update(cx, |pending, cx| {
            if pending.is_disconnected() {
                pending.start_over(cx);
            }
        });
    }
}

/// One batch of relinks for one workspace's dead panes. Every pane dials
/// concurrently; the batch reports back as a whole, and one transient failure
/// puts the whole workspace on the next backoff step. A refusal is final for
/// that pane — the machine said the pane is gone — so it is marked abandoned
/// instead of counted against the clock.
fn relink_dead_panes(
    cx: &mut gpui::App,
    workspace: WorkspaceId,
    panes: Vec<gpui::Entity<crate::terminal::view::TerminalView>>,
) {
    let route = pane_route_for(cx, workspace);
    if route.header().is_none() {
        // Local can't happen for a workspace with a host; Unroutable means
        // the route stopped resolving, which is the machine supervisor's
        // problem — count it as a miss and let the clock run.
        note_pane_relink_outcome(cx, workspace, panes.len());
        return;
    }
    {
        let retry = cx
            .default_global::<RemoteLinks>()
            .pane_retries
            .entry(workspace)
            .or_default();
        retry.inflight = true;
        log::info!(
            "asking for {} dead pane(s) of workspace {workspace} back (attempt {})",
            panes.len(),
            retry.backoff.attempt() + 1
        );
    }
    // Claimed pane by pane as well as workspace by workspace: the machine
    // supervisor's own `claim_relinks` reads the same flag, and two `Attach`es
    // for one pane_id do not queue — the daemon's second one kicks the first.
    let plans: Vec<_> = panes
        .iter()
        .map(|view| {
            let plan = view.update(cx, |view, _| {
                view.mark_relinking();
                view.relink_plan()
            });
            (view.clone(), plan)
        })
        .collect();
    let engagement = engagement_for(cx, workspace);
    cx.spawn(async move |cx| {
        let attempts: Vec<_> = plans
            .into_iter()
            .map(|(view, (pane_id, size, cell_w, cell_h))| {
                let opening = route.clone();
                let for_attach = engagement.clone();
                let opened = cx.background_executor().spawn(async move {
                    let wanted = || !for_attach.is_over();
                    crate::terminal::RemoteTerminal::open_relink(
                        &opening, pane_id, size, cell_w, cell_h, wanted,
                    )
                });
                (view, opened, pane_id, size, cell_w, cell_h)
            })
            .collect();
        let mut misses = 0usize;
        for (view, opened, pane_id, size, cell_w, cell_h) in attempts {
            let opened = opened.await;
            if engagement.is_over() {
                return;
            }
            match opened {
                Ok((stream, buffered)) => {
                    let adopted = view.update(cx, |view, cx| {
                        view.adopt_relink(stream, buffered, &route, size, cell_w, cell_h, cx)
                    });
                    match adopted {
                        Ok(()) => log::info!("pane {pane_id} came back on its own"),
                        Err(e) => {
                            misses += 1;
                            view.update(cx, |view, _| view.relink_settled());
                            log::warn!("pane {pane_id} re-attached but could not be adopted: {e}");
                        }
                    }
                }
                Err(e) if crate::terminal::attach_refused(&e) => {
                    view.update(cx, |view, _| view.abandon_relink());
                    log::warn!("pane {pane_id} was refused on its machine ({e}); not asking again");
                }
                Err(e) => {
                    misses += 1;
                    view.update(cx, |view, _| view.relink_settled());
                    log::warn!("could not relink pane {pane_id}: {e}");
                }
            }
        }
        cx.update(|cx| note_pane_relink_outcome(cx, workspace, misses));
    })
    .detach();
}

/// Lands a batch's verdict on the workspace's retry clock: all found their
/// way back (or are past asking) and the entry retires; any miss advances the
/// backoff and books the next try.
fn note_pane_relink_outcome(cx: &mut gpui::App, workspace: WorkspaceId, misses: usize) {
    let links = cx.default_global::<RemoteLinks>();
    if misses == 0 {
        links.pane_retries.remove(&workspace);
        return;
    }
    let Some(retry) = links.pane_retries.get_mut(&workspace) else {
        return;
    };
    retry.inflight = false;
    let delay = retry.backoff.advance();
    retry.next_attempt = Some(Instant::now() + delay);
}

fn server_restarted(cx: &mut gpui::App, host: HostId, peer: &RemoteHost) -> bool {
    let instance = peer.peer().instance.clone();
    let seen = &mut cx.default_global::<RemoteLinks>().instances;
    crate::ui::tree_sync::note_instance(seen.entry(host).or_default(), &instance)
}

/// Where the link to `host` leads to another server process than the last one
/// did, forgets the panes there that only this client knows of, and only by
/// number: the ones still to be ended, and a shell kept for its slot. A server
/// started afresh gives a number that is not in its layout to the next pane,
/// whoever asks for one. One that has taken the panes over from the last looks
/// the same from here, and those run on.
fn forget_panes_of_another_server(cx: &mut gpui::App, host: HostId) {
    let Some(link) = remote_connect::HostLinks::get(cx, host) else {
        return;
    };
    let links = cx.default_global::<RemoteLinks>();
    let last = links.last_servers.entry(host).or_default();
    if !crate::ui::tree_sync::note_instance(last, &link.peer().instance) {
        return;
    }
    for (workspace, _) in workspaces_on(cx, host) {
        let links = cx.default_global::<RemoteLinks>();
        links.ends_due.remove(&workspace);
        for pending in pending_panes_of(cx, workspace) {
            pending.update(cx, |pending, _| pending.forget_kept_shell());
        }
    }
}

fn refresh_window_shells(cx: &mut gpui::App, workspace: WorkspaceId) {
    let Some(app) =
        crate::ui::windows::WindowRegistry::app_for(cx, workspace).and_then(|app| app.upgrade())
    else {
        return;
    };
    app.update(cx, |app, cx| app.refresh_shells(cx));
}

/// Detaches every pane `workspace`'s window has on the workspace's machine. A
/// detach ends the stream only; the process in the pane runs on for whoever
/// drives it next. Nobody drives the others next: see [`is_on_machine`].
pub(crate) fn release_panes(cx: &mut gpui::App, workspace: WorkspaceId) {
    let host = WorkspaceStore::host_of(cx, workspace);
    for view in panes_of(cx, workspace) {
        if is_on_machine(&view, host, cx) {
            view.update(cx, |view, cx| view.detach_link(cx));
        }
    }
}

/// Whether `view` shows a pane of `host`'s own. An SSH tab opened in a window
/// on another machine does not: this computer dialled it and runs its pane, so
/// it keeps its connection whatever becomes of the machine's, and its number
/// means nothing there. The machine may have a different pane by that number.
fn is_on_machine(view: &TerminalViewEntity, host: HostId, cx: &gpui::App) -> bool {
    view.read(cx).host_id() == host
}

pub(crate) fn pump_auth_sheets(cx: &mut gpui::App) {
    #[cfg(test)]
    let _turn = remote_connect::claim_mailbox();

    let mut inbox: Vec<remote_connect::PendingAuth> = Vec::new();
    while let Some(pending) = remote_connect::take_pending_auth() {
        inbox.push(pending);
    }
    if let Ok(mut parked) = PARKED.lock() {
        inbox.append(&mut parked);
    }

    // First take down any sheet whose attempt has stopped listening, so the
    // host's gate is free again for a prompt that is still wanted.
    retract_abandoned_sheets(cx);

    let mut asking = Vec::new();
    for mut pending in inbox {
        if let crate::daemon::protocol::AuthPromptKind::Banner { text } = pending.prompt {
            // Nobody waits for a banner to be read, so it needs no turn.
            show_banner(cx, pending.host, text);
        } else if pending.is_abandoned() {
            // Nobody is waiting for this answer any more. Raising it would put
            // up a sheet whose password goes nowhere; parking it would bring
            // that sheet up later, behind whichever one is on screen now
            // (#820).
            log::debug!("dropping a routed auth prompt its attempt gave up on");
        } else {
            let has_window = window_to_ask(cx, pending.host).is_some();
            if pending.had_window && !has_window {
                pending.answer(crate::daemon::protocol::AuthResponse::Cancelled);
                continue;
            }
            pending.had_window = has_window;
            asking.push(pending);
        }
    }

    let mut up = machines_with_a_sheet_up(cx);
    cx.default_global::<RemoteLinks>()
        .auth
        .retain(|host| up.contains(&host) || asking.iter().any(|pending| pending.host == host));

    for pending in asking {
        let host = pending.host;
        if !cx.default_global::<RemoteLinks>().auth.request(host) {
            park(pending);
            continue;
        }
        let outcome = raise_auth_sheet(cx, pending);
        if let SheetOutcome::Raised = outcome {
            up.push(host);
        } else if !up.contains(&host) {
            cx.default_global::<RemoteLinks>().auth.release(host);
        }
        if let SheetOutcome::GiveBack(pending) = outcome {
            park(pending);
        }
    }
}

fn show_banner(cx: &mut gpui::App, host: HostId, text: String) {
    match window_to_ask(cx, host) {
        Some((_, app, _)) => app.update(cx, |app, cx| app.push_ssh_banner(text, cx)),
        None => log::debug!("no window to show a login banner in"),
    }
}

fn machines_with_a_sheet_up(cx: &mut gpui::App) -> Vec<HostId> {
    if !cx.has_global::<crate::ui::windows::WindowRegistry>() {
        return Vec::new();
    }
    crate::ui::windows::WindowRegistry::open_windows(cx)
        .into_iter()
        .filter_map(|(_, app)| app.upgrade()?.read(cx).machine_with_the_sheet())
        .collect()
}

/// A routed sheet stays up until someone answers it, and nothing on screen
/// knows when the attempt that raised it has given up — so the pump looks, and
/// takes those down itself.
fn retract_abandoned_sheets(cx: &mut gpui::App) {
    if !cx.has_global::<crate::ui::windows::WindowRegistry>() {
        return;
    }
    for (workspace, app) in crate::ui::windows::WindowRegistry::open_windows(cx) {
        let Some(app) = app.upgrade() else {
            continue;
        };
        if !app.read(cx).routed_auth_abandoned() {
            continue;
        }
        let Some(handle) = crate::ui::windows::WindowRegistry::window_for(cx, workspace) else {
            continue;
        };
        let _ = handle.update(cx, |_, window, cx| {
            app.update(cx, |app, cx| app.retract_abandoned_routed_auth(window, cx))
        });
    }
}

pub(crate) enum SheetOutcome {
    Raised,
    GiveBack(remote_connect::PendingAuth),
    Lost,
}

/// The window that is asked whatever connecting to `host` has to ask, and
/// whether the user is waiting there for just that: the one busy with the
/// machine from the switcher, or else one a workspace on it is open in.
fn window_to_ask(
    cx: &mut gpui::App,
    host: HostId,
) -> Option<(gpui::AnyWindowHandle, gpui::Entity<Tty7App>, bool)> {
    use crate::ui::windows::WindowRegistry;
    if !cx.has_global::<WindowRegistry>() {
        return None;
    }
    let busy = WindowRegistry::open_windows(cx)
        .into_iter()
        .find(|(_, app)| {
            app.upgrade()
                .is_some_and(|app| app.read(cx).busy_with(host))
        })
        .map(|(workspace, _)| workspace);
    let workspace = busy.or_else(|| {
        workspaces_on(cx, host)
            .into_iter()
            .map(|(workspace, _)| workspace)
            .find(|workspace| WindowRegistry::window_for(cx, *workspace).is_some())
    })?;
    let handle = WindowRegistry::window_for(cx, workspace)?;
    let app = WindowRegistry::app_for(cx, workspace)?.upgrade()?;
    Some((handle, app, busy.is_some()))
}

fn raise_auth_sheet(cx: &mut gpui::App, pending: remote_connect::PendingAuth) -> SheetOutcome {
    let Some((handle, app, _)) = window_to_ask(cx, pending.host) else {
        return SheetOutcome::GiveBack(pending);
    };
    handle
        .update(cx, move |_, window, cx| {
            app.update(cx, |app, cx| app.raise_routed_auth(pending, window, cx))
        })
        .unwrap_or(SheetOutcome::Lost)
}

/// Puts each install waiting to be confirmed to someone, in the window
/// [`window_to_ask`] finds. One that has a prompt or a sheet up already, or no
/// window at all, leaves the request where it was until the attempt behind
/// it stops waiting.
///
/// A reconnect in the background asked with nobody to show its prompt (the
/// watcher only ran while the switcher connected), so a first install there
/// waited out its three minutes and went on as declined (tty7-91d.32); and
/// the request it left behind came up the next time the switcher connected,
/// to another machine perhaps, with nobody waiting for the answer
/// (tty7-91d.37).
pub(crate) fn pump_install_consent(cx: &mut gpui::App) {
    #[cfg(test)]
    let _turn = remote_connect::claim_mailbox();
    let mut waiting = Vec::new();
    for pending in remote_connect::take_pending_installs() {
        if let Some(pending) = raise_install_consent(cx, pending) {
            waiting.push(pending);
        }
    }
    remote_connect::put_back_pending_installs(waiting);
}

/// Raises `pending`, or gives it back when it cannot be raised yet.
fn raise_install_consent(
    cx: &mut gpui::App,
    pending: remote_connect::PendingInstall,
) -> Option<remote_connect::PendingInstall> {
    let Some((handle, app, asked)) = window_to_ask(cx, pending.host) else {
        return Some(pending);
    };
    let mut pending = Some(pending);
    let _ = handle.update(cx, |_, window, cx| {
        // Not over a question already up: another prompt would be put away
        // unanswered, and a sheet asking for a password would be covered.
        if crate::ui::prompt::is_open_in(window, cx) || app.read(cx).ssh_sheet_is_drawn(window, cx)
        {
            return;
        }
        if let Some(pending) = pending.take() {
            app.update(cx, |app, cx| {
                app.prompt_install_consent(pending, asked, window, cx)
            });
        }
    });
    pending
}

/// A sheet of `host`'s is gone. The machine's turn is over with it, unless it
/// is asking in another window as well.
pub(crate) fn release_auth_sheet(host: HostId, cx: &mut gpui::App) {
    // Later, because this looks at every window, and the one it is called from
    // is busy.
    cx.defer(move |cx| {
        if !machines_with_a_sheet_up(cx).contains(&host) {
            cx.default_global::<RemoteLinks>().auth.release(host);
        }
    });
}

/// The window that was asked has no more to do with the machine. Another one
/// that has is asked instead; with none, the attempt is told at once.
pub(crate) fn hand_on_question(pending: remote_connect::PendingAuth, cx: &mut gpui::App) {
    // Later, for the same reason as above.
    cx.defer(move |cx| match window_to_ask(cx, pending.host) {
        Some(_) => park(pending),
        None => pending.answer(crate::daemon::protocol::AuthResponse::Cancelled),
    });
}

static PARKED: Mutex<Vec<remote_connect::PendingAuth>> = Mutex::new(Vec::new());

fn park(pending: remote_connect::PendingAuth) {
    if let Ok(mut parked) = PARKED.lock() {
        parked.push(pending);
    }
}

/// [`panes_of`], split the way [`Tty7App::panes_front_first`] splits it.
fn panes_front_first_of(
    cx: &mut gpui::App,
    workspace: WorkspaceId,
) -> (Vec<TerminalViewEntity>, Vec<TerminalViewEntity>) {
    let Some(app) = crate::ui::windows::WindowRegistry::app_for(cx, workspace) else {
        return Default::default();
    };
    let Some(app) = app.upgrade() else {
        return Default::default();
    };
    app.read(cx).panes_front_first()
}

pub(crate) fn panes_of(
    cx: &mut gpui::App,
    workspace: WorkspaceId,
) -> Vec<gpui::Entity<crate::terminal::view::TerminalView>> {
    let Some(app) = crate::ui::windows::WindowRegistry::app_for(cx, workspace) else {
        return Vec::new();
    };
    let Some(app) = app.upgrade() else {
        return Vec::new();
    };
    app.read(cx).panes()
}

/// The slots of `workspace`'s window for panes of the machine it is on that have
/// not come up.
fn pending_panes_of(
    cx: &mut gpui::App,
    workspace: WorkspaceId,
) -> Vec<gpui::Entity<crate::ui::pending_pane::PendingPane>> {
    let app = crate::ui::windows::WindowRegistry::app_for(cx, workspace);
    let Some(app) = app.and_then(|app| app.upgrade()) else {
        return Vec::new();
    };
    let slots = app.read(cx).tabs.iter().flat_map(|tab| tab.pane.leaves());
    slots
        .filter_map(|slot| match slot {
            crate::ui::pane::PaneSlot::Connecting(pending) => Some(pending),
            crate::ui::pane::PaneSlot::Ready(_) => None,
        })
        .filter(|pending| !pending.read(cx).is_here())
        .collect()
}

#[allow(
    dead_code,
    reason = "the five keystroke entry points that call this live in terminal/view.rs"
)]
pub(crate) fn workspace_accepts_input(cx: &gpui::App, workspace: WorkspaceId) -> bool {
    RemoteLinks::status_of(cx, workspace)
        .or_else(|| crate::ui::local_link::LocalLink::status_of(cx, workspace))
        .is_none_or(|s| s.accepts_input())
}

/// Why [`workspace_accepts_input`] says no, in words for the user.
pub(crate) fn workspace_input_notice(
    cx: &gpui::App,
    workspace: WorkspaceId,
) -> Option<&'static str> {
    RemoteLinks::status_of(cx, workspace)
        .or_else(|| crate::ui::local_link::LocalLink::status_of(cx, workspace))
        .and_then(|s| s.input_notice())
}

/// Whether another client is driving `workspace` — on a remote machine, or on
/// this one.
pub(crate) fn workspace_is_preempted(cx: &gpui::App, workspace: WorkspaceId) -> bool {
    cx.try_global::<RemoteLinks>()
        .is_some_and(|links| links.preempted.contains_key(&workspace))
        || crate::ui::local_link::LocalLink::is_preempted(cx, workspace)
}

#[cfg(all(test, unix))]
mod disconnect_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// The update promises no release, nor any version: the local daemon
    /// that carries it out picks the server, and it can be another build
    /// than this app's, or another again by the time the user confirms. Over
    /// SSH and in WSL alike, every language says nothing is downloaded, and
    /// mentions a download nowhere else.
    #[test]
    fn the_update_prompt_promises_no_release_and_no_download() {
        let ssh = RemoteTarget::Alias {
            alias: "build-box".into(),
        };
        let wsl = RemoteTarget::Wsl {
            distro: "Ubuntu".into(),
        };
        let app_release =
            crate::daemon::install::asset::release_tag(crate::daemon::install::client_version());
        // A digit, a dot and a digit: how any version reads ("tty7" alone
        // does not).
        let names_a_version = |s: &str| {
            s.as_bytes()
                .windows(3)
                .any(|w| w[0].is_ascii_digit() && w[1] == b'.' && w[2].is_ascii_digit())
        };

        // How each language says nothing is downloaded, and the stem any
        // mention of a download there uses.
        let no_download = |code: &str| match code {
            "en" => ("othing is downloaded", "download"),
            "zh-CN" => ("不会下载", "下载"),
            "ja-JP" => ("ダウンロードはせず", "ダウンロード"),
            "ru-RU" => ("ичего не скачивается", "скач"),
            other => panic!("no download wording known for {other}"),
        };
        // Any case: "Download" at the start of a sentence is still one.
        let downloads = |code: &str, text: &str| {
            let (_, stem) = no_download(code);
            text.to_lowercase().matches(&stem.to_lowercase()).count()
        };
        let says_no_download_only = |code: &str, body: &str| {
            let (says, _) = no_download(code);
            body.contains(says) && downloads(code, body) == 1
        };

        for lang in crate::ui::i18n::SUPPORTED_LANGUAGES {
            crate::ui::i18n::set_locale(lang.code);
            // The rest of the same dialog: its title and its button.
            let title = t_fmt(L10nKey::RemoteMismatchTitle, &[("machine", "build-box")]);
            let button = t(L10nKey::RemoteMismatchReplaceServer);
            for text in [title.as_str(), button] {
                assert!(
                    downloads(lang.code, text) == 0
                        && !text.contains("GitHub")
                        && !names_a_version(text),
                    "{}: the dialog promises no download or version anywhere: {text}",
                    lang.code
                );
            }
            let over_ssh = update_body(&ssh, "build-box");
            assert!(
                says_no_download_only(lang.code, &over_ssh),
                "{}: says nothing is downloaded, and nothing else of a download: {over_ssh}",
                lang.code
            );
            assert!(
                over_ssh.contains("build-box") && !over_ssh.contains("GitHub"),
                "{}: {over_ssh}",
                lang.code
            );
            assert!(
                !over_ssh.contains(&app_release) && !over_ssh.contains('{'),
                "{}: no release is named: {over_ssh}",
                lang.code
            );
            // Nor any version: which one the daemon installs, the app cannot
            // know.
            assert!(
                !names_a_version(&over_ssh),
                "{}: no version is named: {over_ssh}",
                lang.code
            );

            let distro = update_body(&wsl, "Ubuntu");
            assert!(
                says_no_download_only(lang.code, &distro),
                "{}: says nothing is downloaded, and nothing else of a download: {distro}",
                lang.code
            );
            assert!(
                distro.contains("Ubuntu") && !distro.contains("GitHub"),
                "{}: {distro}",
                lang.code
            );
            assert!(
                !distro.contains(&app_release)
                    && !distro.contains('{')
                    && !names_a_version(&distro),
                "{}: {distro}",
                lang.code
            );
        }
        crate::ui::i18n::set_locale("en");
    }

    /// The per-workspace relink clock: a miss puts the workspace on the next
    /// backoff step, panes all found their way back retires the entry — so a
    /// pane that cannot come back is asked for on a widening interval, and a
    /// recovered workspace costs the pump nothing.
    #[gpui::test]
    fn a_pane_retry_backs_off_on_misses_and_retires_on_success(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let ws = WorkspaceId::new();
            cx.default_global::<RemoteLinks>()
                .pane_retries
                .entry(ws)
                .or_default()
                .inflight = true;

            note_pane_relink_outcome(cx, ws, 2);
            let links = cx.default_global::<RemoteLinks>();
            let retry = links.pane_retries.get(&ws).expect("a miss keeps the clock");
            assert!(!retry.inflight, "the batch reported back");
            assert_eq!(retry.backoff.attempt(), 1);
            assert!(retry.next_attempt.is_some(), "the next try is booked");

            note_pane_relink_outcome(cx, ws, 0);
            assert!(
                cx.default_global::<RemoteLinks>()
                    .pane_retries
                    .get(&ws)
                    .is_none(),
                "every pane back means no clock left to run"
            );
        });
    }

    /// A reconnect that got as far as copying the server and then failed used
    /// to leave its progress entry behind forever. That entry is not just a
    /// stale caption: the strip and the switcher both draw an install in
    /// flight *instead of* the failure and its button, so the machine sat
    /// under a bar frozen at 100%, counting attempts, with nothing to press —
    /// including the Update Server that would have fixed it.
    #[gpui::test]
    fn a_finished_attempt_retires_the_install_it_was_running(cx: &mut gpui::TestAppContext) {
        use crate::daemon::install::InstallProgress as _;
        cx.update(|cx| {
            cx.set_global(crate::core::config::Config::default());
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews::default(),
            );
            let target = RemoteTarget::Alias {
                alias: "build-box".into(),
            };
            let host = target.host_id();

            remote_connect::GuiInstallProgress.report(
                &target.connection_key(),
                crate::daemon::install::InstallPhase::Uploading {
                    done: 9_227_468,
                    total: 9_227_468,
                },
            );
            assert!(
                remote_connect::install_progress_for(host).is_some(),
                "the copy is on screen"
            );

            finish_attempt(
                cx,
                host,
                &target,
                Err("the remote tty7-server did not start".into()),
            );

            assert!(
                remote_connect::install_progress_for(host).is_none(),
                "and the attempt that was running it is over, so it comes off"
            );
        });
    }

    #[gpui::test]
    fn taking_back_marks_the_workspace_for_a_whole_rebuild(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::core::config::Config::default());
            let host = RemoteRef::new(
                RemoteTarget::Alias {
                    alias: "build-box".into(),
                },
                WorkspaceId::new(),
            );
            let view = crate::core::session::WindowView {
                host: Some(host),
                ..Default::default()
            };
            let id = view.id;
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![view],
                    active: None,
                },
            );
            cx.default_global::<RemoteLinks>()
                .preempted
                .insert(id, "laptop".into());

            RemoteLinks::retry_now(cx, id);

            let links = cx.default_global::<RemoteLinks>();
            assert!(
                !links.preempted.contains_key(&id),
                "the takeover is being reversed; the read-only state ends now"
            );
            assert!(
                links.reclaiming.contains_key(&id),
                "the attach that lands must know to rebuild this window from the tree"
            );
        });
    }

    #[gpui::test]
    fn a_stopped_supervisor_restarts_when_a_remote_workspace_comes_back(
        cx: &mut gpui::TestAppContext,
    ) {
        let id = cx.update(|cx| {
            cx.set_global(crate::core::config::Config::default());
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews::default(),
            );
            RemoteLinks::ensure_running(cx);
            assert!(cx.default_global::<RemoteLinks>().pumping);
            WorkspaceId::new()
        });
        cx.background_executor.run_until_parked();
        cx.update(|cx| {
            assert!(
                !cx.default_global::<RemoteLinks>().pumping,
                "with no remote workspace open the pump is expected to stop"
            );

            let host = RemoteRef::new(
                RemoteTarget::Alias {
                    alias: "build-box".into(),
                },
                WorkspaceId::new(),
            );
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![crate::core::session::WindowView {
                        id,
                        host: Some(host),
                        open: true,
                        ..Default::default()
                    }],
                    active: Some(id),
                },
            );
            RemoteLinks::supervise(cx, id);

            assert!(
                cx.default_global::<RemoteLinks>().pumping,
                "reopening a remote workspace has to start the supervisor again"
            );
        });
    }

    #[gpui::test]
    fn a_plain_reconnect_is_not_marked_for_a_rebuild(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::core::config::Config::default());
            let host = RemoteRef::new(
                RemoteTarget::Alias {
                    alias: "build-box".into(),
                },
                WorkspaceId::new(),
            );
            let view = crate::core::session::WindowView {
                host: Some(host),
                ..Default::default()
            };
            let id = view.id;
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![view],
                    active: None,
                },
            );

            RemoteLinks::retry_now(cx, id);

            assert!(
                !cx.default_global::<RemoteLinks>()
                    .reclaiming
                    .contains_key(&id),
                "nothing was taken over, so nothing needs the Replace path"
            );
        });
    }

    /// A refusal as the daemon writes it — what `finish_connect` receives when
    /// the machine's server is the other side of a dialect bump.
    fn a_dialect_refusal() -> String {
        "build-box answered, but not as a tty7 server: control peer (build 26.7.7-nightly) \
         speaks control v4, this build speaks v5"
            .to_string()
    }

    /// A live `Connected` over a socketpair, served by a real control server in
    /// a thread — what a connect that finally landed hands `finish_connect`.
    #[cfg(unix)]
    pub(super) fn fake_connected(connection_key: &str) -> remote_connect::Connected {
        use tty7_core::daemon::control::ControlHello;
        use tty7_core::host::local::LocalHost;
        use tty7_core::host::server::{Services, serve_with};

        let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _ = serve_with(server, LocalHost::new(), Services::none());
        });
        let hello = ControlHello::host_rpc("test-token", "test-client");
        let host = RemoteHost::over_unix(client, connection_key, &hello)
            .expect("the fake server answers the hello");
        remote_connect::Connected {
            host,
            home: std::path::PathBuf::from("/tmp"),
            rows: Vec::new(),
        }
    }

    /// The regression behind "I clicked update and nothing happened": a create
    /// whose connect was refused for the dialect used to die with the attempt,
    /// so the update the refusal button ran had nothing left to finish and the
    /// user had to create the workspace all over again.
    #[cfg(unix)]
    #[gpui::test]
    fn a_create_refused_for_dialect_runs_once_the_machine_connects(cx: &mut gpui::TestAppContext) {
        use gpui::VisualContext as _;

        let (app, mut vcx) = crate::ui::app::test_window::harness(cx);
        // Entering the created workspace walks the registry, so the window has
        // to be in it — the same setup the create form's own test needs.
        let handle = vcx.window_handle();
        let weak = app.downgrade();
        app.update(cx, |app, cx| {
            crate::core::session::WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews::default(),
            );
            crate::ui::windows::WindowRegistry::init(cx);
            crate::ui::windows::WindowRegistry::register(cx, app.workspace, handle, weak);
        });
        let target = RemoteTarget::Alias {
            alias: "tty7-test-refused-box".into(),
        };
        let choice = HostChoice {
            target: target.clone(),
            label: "refused-box".into(),
            detail: String::new(),
        };

        app.update_in(&mut vcx, |app, window, cx| {
            app.pending_create = Some(crate::ui::switcher::PendingCreate {
                target: target.clone(),
                name: Some("deploy".into()),
            });
            app.connect = Some(ConnectFlow::Connecting {
                choice: choice.clone(),
            });
            app.finish_connect(choice.clone(), Err(a_dialect_refusal()), window, cx);
        });

        // The server over there was updated and the machine finally connected —
        // whether over `server_replaced`'s kick or the band's own retry, it
        // ends in the same place.
        app.update_in(&mut vcx, |app, window, cx| {
            let connected = fake_connected("tty7-test-refused-box");
            app.finish_connect(choice.clone(), Ok(connected), window, cx);
        });

        app.update(cx, |app, cx| {
            let own = WorkspaceStore::remote_ref(cx, app.workspace)
                .expect("the parked create ran and this window entered its workspace");
            assert_eq!(own.target, target);
            assert_eq!(
                crate::ui::tree_sync::chosen_name_for(cx, app.workspace).as_deref(),
                Some("deploy"),
                "the name travels with the create it was typed for"
            );
        });
    }

    /// The moment the replacement lands the machine is connected at again
    /// without waiting for the user — the parked create stays put for that
    /// connect to spend, not for a click that will never come.
    #[gpui::test]
    fn a_server_replacement_connects_back_for_the_parked_create(cx: &mut gpui::TestAppContext) {
        let (app, mut vcx) = crate::ui::app::test_window::harness(cx);
        let target = RemoteTarget::Alias {
            alias: "tty7-test-refused-box".into(),
        };
        let choice = HostChoice {
            target: target.clone(),
            label: "refused-box".into(),
            detail: String::new(),
        };

        app.update_in(&mut vcx, |app, window, cx| {
            app.pending_create = Some(crate::ui::switcher::PendingCreate {
                target: target.clone(),
                name: None,
            });
            app.connect = Some(ConnectFlow::Connecting {
                choice: choice.clone(),
            });
            app.finish_connect(choice.clone(), Err(a_dialect_refusal()), window, cx);
        });

        app.update(cx, |app, cx| {
            let asked = Engagement::default();
            let origin = "tty7-test-unknown-origin";
            app.server_replaced(&target, "refused-box", origin, &asked, cx);
            // The old refusal is still `Failed { target }` too, so the target
            // alone proves nothing — what has to change is the failure itself:
            // a fresh attempt ran and left its own outcome in its place.
            match app.connect.as_ref() {
                Some(ConnectFlow::Connecting { choice }) => assert_eq!(choice.target, target),
                Some(ConnectFlow::Failed { choice, error }) => {
                    assert_eq!(choice.target, target);
                    assert!(
                        !crate::daemon::control::is_dialect_refusal(error),
                        "the refusal was never retried: {error}"
                    );
                }
                None => panic!("the replacement kicks a connect at the machine"),
            }
            assert!(
                app.parked_create.is_some(),
                "the create keeps waiting for that connect to land"
            );
        });
    }

    /// The second half of the double-prompt: the note a mismatched daemon
    /// earned used to outlive the very replacement that answered it, so the
    /// next successful connect asked to update a server that was already
    /// updated — and confirming killed the fresh daemon all over again.
    #[gpui::test]
    fn a_restart_retires_the_mismatch_note_it_answers(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let origin = "tty7-test-stale-origin";
            crate::daemon::install::record_remote_mismatches(vec![
                crate::daemon::install::MismatchedRemoteDaemon {
                    host: origin.into(),
                    running_version: Some("0.8.0".into()),
                    running_exe: None,
                    wanted_version: "0.9.0".into(),
                },
            ]);

            reconnect_after_restart(origin, cx);

            let drained = crate::daemon::install::take_mismatched_remote_daemons();
            let (ours, others): (Vec<_>, Vec<_>) =
                drained.into_iter().partition(|m| m.host == origin);
            // Notes about other machines are still owed; put back what the
            // drain took.
            crate::daemon::install::record_remote_mismatches(others);
            assert!(
                ours.is_empty(),
                "the restart just answered this note; raising it again is the double prompt"
            );
        });
    }

    #[test]
    fn the_status_strip_speaks_unless_everything_is_working() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(RemoteStatus::Attached.strip_message("build-box"), None);
        assert_eq!(
            RemoteStatus::Disconnected.strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripDisconnected,
                &[("machine", "build-box")]
            ))
        );
        assert_eq!(
            RemoteStatus::Connecting.strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripConnecting,
                &[("machine", "build-box")]
            ))
        );
        assert_eq!(
            RemoteStatus::Failed("connection refused".into()).strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripFailed,
                &[("machine", "build-box"), ("error", "connection refused")]
            ))
        );
    }

    #[test]
    fn input_is_gated_on_being_attached() {
        assert!(RemoteStatus::Attached.accepts_input());
        assert!(!RemoteStatus::Disconnected.accepts_input());
        assert!(!RemoteStatus::Connecting.accepts_input());
        assert!(!RemoteStatus::Failed("x".into()).accepts_input());
    }

    #[test]
    fn every_flow_state_names_its_machine() {
        let choice = HostChoice {
            target: RemoteTarget::Alias {
                alias: "build-box".into(),
            },
            label: "build-box".into(),
            detail: "me@build-box".into(),
        };
        let flow = ConnectFlow::Connecting {
            choice: choice.clone(),
        };
        assert_eq!(flow.choice(), Some(&choice));
        let flow = ConnectFlow::Failed {
            choice: choice.clone(),
            error: "no route to host".into(),
        };
        assert_eq!(flow.choice(), Some(&choice));
    }

    /// What the comparison itself answers is pinned where it now lives, in
    /// `tree_sync`. What is this module's own is the slot it reads: one per
    /// host, keyed the way `server_restarted` keys it, so a machine that
    /// restarted says nothing about the one next to it.
    #[test]
    fn instances_are_per_machine() {
        let mut seen = std::collections::HashMap::new();
        let a = HostId::from_connection_key("ssh:box-a");
        let b = HostId::from_connection_key("ssh:box-b");

        assert!(!crate::ui::tree_sync::note_instance(
            seen.entry(a).or_default(),
            "a1"
        ));
        assert!(!crate::ui::tree_sync::note_instance(
            seen.entry(b).or_default(),
            "b1"
        ));
        assert!(crate::ui::tree_sync::note_instance(
            seen.entry(a).or_default(),
            "a2"
        ));
        assert!(
            !crate::ui::tree_sync::note_instance(seen.entry(b).or_default(), "b1"),
            "box-b never changed; box-a restarting is not its business"
        );
    }

    #[test]
    fn the_backoff_doubles_to_thirty_seconds_and_stays_there() {
        let mut b = Backoff::default();
        let seen: Vec<u64> = (0..8).map(|_| b.advance().as_secs()).collect();
        assert_eq!(seen, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(b.attempt(), 8, "every attempt is counted, capped or not");
    }

    #[test]
    fn a_success_resets_the_schedule() {
        let mut b = Backoff::default();
        for _ in 0..5 {
            b.advance();
        }
        assert_eq!(b.delay(), RECONNECT_CAP);
        b.reset();
        assert_eq!(b.attempt(), 0);
        assert_eq!(b.delay(), RECONNECT_FIRST);
    }

    #[test]
    fn the_backoff_survives_absurd_attempt_counts() {
        let mut b = Backoff::default();
        for _ in 0..200 {
            assert!(b.advance() <= RECONNECT_CAP);
        }
        assert_eq!(b.delay(), RECONNECT_CAP, "still retrying, still capped");
    }

    fn host(key: &str) -> HostId {
        HostId::from_connection_key(key)
    }

    #[test]
    fn only_one_machine_may_raise_a_sheet_at_a_time() {
        let mut q = AuthSheetQueue::default();
        let (a, b, c) = (
            host("ssh-alias:a"),
            host("ssh-alias:b"),
            host("ssh-alias:c"),
        );

        assert!(q.request(a), "the first asker goes straight through");
        assert!(!q.request(b));
        assert!(!q.request(c));
        assert_eq!(q.waiting(), 2);
        assert_eq!(q.holder(), Some(a));

        assert_eq!(q.release(a), Some(b));
        assert_eq!(q.waiting(), 1);
        assert_eq!(q.release(b), Some(c));
        assert_eq!(q.release(c), None);
        assert_eq!(q.holder(), None);
        assert_eq!(q.waiting(), 0);
    }

    #[test]
    fn the_holder_may_ask_again_without_deadlocking() {
        let mut q = AuthSheetQueue::default();
        let a = host("ssh-alias:a");
        assert!(q.request(a));
        assert!(q.request(a));
        assert_eq!(q.waiting(), 0);
    }

    #[test]
    fn a_connect_that_gave_up_leaves_the_queue() {
        let mut q = AuthSheetQueue::default();
        let (a, b, c) = (
            host("ssh-alias:a"),
            host("ssh-alias:b"),
            host("ssh-alias:c"),
        );
        q.request(a);
        q.request(b);
        q.request(c);

        q.withdraw(b);
        assert_eq!(q.waiting(), 1);
        assert_eq!(q.release(a), Some(c), "b is gone, c is next");

        assert_eq!(q.release(b), None);
        assert_eq!(q.holder(), Some(c));
    }

    #[test]
    fn two_windows_on_one_machine_share_a_place_in_the_queue() {
        let mut q = AuthSheetQueue::default();
        let (a, b) = (host("ssh-alias:build"), host("ssh-alias:other"));
        assert!(q.request(a));
        assert!(!q.request(b));
        assert!(q.request(a));
        assert_eq!(q.waiting(), 1);
    }

    #[test]
    fn every_state_says_what_it_means_for_the_keyboard() {
        crate::ui::i18n::set_locale("en");
        let cases = [
            (RemoteStatus::Attached, true, None, None),
            (
                RemoteStatus::Disconnected,
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                Some(t(L10nKey::RemoteActionConnect)),
            ),
            (
                RemoteStatus::Connecting,
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                None,
            ),
            (
                RemoteStatus::Reconnecting {
                    attempt: 2,
                    last_error: None,
                },
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                Some(t(L10nKey::RemoteActionRetryNow)),
            ),
            (
                RemoteStatus::Preempted {
                    by: "desktop".into(),
                },
                false,
                Some(t(L10nKey::RemoteNoticePreempted)),
                Some(t(L10nKey::RemoteActionTakeBack)),
            ),
            (
                RemoteStatus::Failed("no route to host".into()),
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                Some(t(L10nKey::RemoteActionRetry)),
            ),
            (
                RemoteStatus::ServerMismatch(a_refusal()),
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                Some(t(L10nKey::RemoteMismatchReplaceServer)),
            ),
            (
                RemoteStatus::ServerMismatch(a_refusal_between(7, 6)),
                false,
                Some(t(L10nKey::RemoteNoticeDisconnected)),
                Some(t(L10nKey::RemoteMismatchDowngradeServer)),
            ),
        ];
        for (status, accepts, notice, action) in cases {
            assert_eq!(status.accepts_input(), accepts, "{status:?}");
            assert_eq!(status.input_notice(), notice, "{status:?}");
            assert_eq!(status.action_label(), action, "{status:?}");
        }
    }

    #[test]
    fn the_new_states_name_what_happened() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(
            RemoteStatus::Reconnecting {
                attempt: 0,
                last_error: None,
            }
            .strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripReconnecting,
                &[("machine", "build-box")]
            )),
            "the first attempt does not need a count"
        );
        assert_eq!(
            RemoteStatus::Reconnecting {
                attempt: 3,
                last_error: None,
            }
            .strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripReconnectingAttempt,
                &[("machine", "build-box"), ("count", "4")]
            ))
        );
        assert_eq!(
            RemoteStatus::Preempted {
                by: "desktop".into()
            }
            .strip_message("build-box"),
            Some(t_fmt(L10nKey::RemoteStripPreempted, &[("by", "desktop")]))
        );
    }

    fn machine(alias: &str) -> (HostId, RemoteTarget) {
        let target = RemoteTarget::Alias {
            alias: alias.to_string(),
        };
        (target.host_id(), target)
    }

    /// A machine the pump will actually think about.
    ///
    /// An `Alias` is only resolvable while that name is in the ssh config of
    /// whoever is running the tests, and the pump drops an unresolvable route
    /// before it reaches anything else — so a test that asserts on what the
    /// pump does to a link must not use one, or it passes by not getting there.
    fn resolvable_machine(name: &str) -> (HostId, RemoteTarget) {
        let target = RemoteTarget::Wsl {
            distro: name.to_string(),
        };
        (target.host_id(), target)
    }

    /// The strip's "attempt N" is the number of tries that actually came back
    /// wrong. The pump scheduling a try is not one: a first connect still in
    /// flight used to read "attempt 2" on a link that had never failed.
    #[gpui::test]
    fn scheduling_a_try_is_not_a_failed_attempt(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = resolvable_machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target.clone(),
                WorkspaceId::new(),
            ));
            entry.open = true;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );

            pump_tick(cx);
            let attempt = |cx: &mut gpui::App| {
                cx.default_global::<RemoteLinks>()
                    .machines
                    .get(&host)
                    .expect("the machine is known")
                    .backoff
                    .attempt()
            };
            assert_eq!(attempt(cx), 0, "the first try is scheduled, not failed");

            finish_attempt(cx, host, &target, Err("connection refused".into()));
            assert_eq!(attempt(cx), 1, "a try that came back wrong is one");

            pump_tick(cx);
            assert_eq!(attempt(cx), 1, "rescheduling the next try adds nothing");
        });
    }

    /// A workspace on a saved host whose jump host is gone is not dialled: not
    /// for its link, not for a pane, and the reason is what each of them shows.
    /// The link keeps its clock, so putting the jump back is enough.
    #[gpui::test]
    fn a_workspace_whose_jump_host_is_gone_says_so_and_is_not_dialled(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            let mut bastion = crate::core::ssh_profile::SshProfile::new("bastion");
            bastion.host = "bastion.example.com".into();
            bastion.auth = crate::core::ssh_profile::AuthMode::Agent;
            let mut web = bastion.clone();
            web.id = uuid::Uuid::new_v4();
            web.name = "web".into();
            web.host = "web.example.com".into();
            web.jump_host = Some(bastion.id);
            let target = RemoteTarget::Profile { id: web.id };
            let host = target.host_id();
            cx.set_global(crate::core::config::Config::default());
            cx.global_mut::<crate::core::config::Config>().ssh_profiles = vec![web];
            crate::ui::windows::WindowRegistry::init(cx);
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target.clone(),
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );
            let why = remote_connect::spec_for(&target, cx).expect_err("there is no way there");
            assert!(why.contains("web"), "the host is named: {why}");
            assert_eq!(
                remote_connect::public_spec_for(&target, cx),
                Err(why.clone())
            );

            pump_tick(cx);
            RemoteLinks::mark(cx, host, |link| link.next_attempt = Some(Instant::now()));
            pump_tick(cx);
            let link = &cx.default_global::<RemoteLinks>().machines[&host];
            assert!(!link.attempting, "nothing is on its way");
            assert_eq!(link.state, LinkState::Reconnecting);
            assert_eq!(link.backoff.attempt(), 1, "the next try waits longer");
            assert_eq!(link.last_error.as_ref(), Some(&why));

            let pane = pane_workspace_for(cx, id).expect("the workspace is remote");
            let refusal = pane.route_header().expect_err("no route").to_string();
            assert!(refusal.contains(&why), "{refusal}");

            cx.global_mut::<crate::core::config::Config>()
                .ssh_profiles
                .push(bastion);
            let spec = remote_connect::spec_for(&target, cx).expect("the jump is back");
            assert_eq!(spec.jump.expect("a jump").host, "bastion.example.com");
        });
    }

    /// A parked machine with one open workspace on it, wound forward to the
    /// moment after the refusal.
    fn parked_on_a_refusal(cx: &mut gpui::App) -> (HostId, RemoteTarget, WorkspaceId) {
        crate::core::config::pin_test_config_dir();
        cx.set_global(crate::core::config::Config::default());
        crate::ui::windows::WindowRegistry::init(cx);

        let (host, target) = resolvable_machine("build-box");
        let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
            target.clone(),
            WorkspaceId::new(),
        ));
        entry.open = true;
        let id = entry.id;
        WorkspaceStore::install_for_test(
            cx,
            crate::core::session::WindowViews {
                views: vec![entry],
                active: None,
            },
        );
        finish_attempt(cx, host, &target, Err(a_refusal()));
        (host, target, id)
    }

    #[test]
    fn a_disconnect_ends_when_the_last_window_on_that_machine_closes() {
        let (build, build_t) = machine("build-box");
        let (gpu, gpu_t) = machine("gpu-lab");
        let mut suspended = std::collections::HashSet::from([build, gpu]);

        prune_suspended(&mut suspended, &[(build, build_t.clone()), (gpu, gpu_t)]);
        assert_eq!(suspended.len(), 2);

        prune_suspended(&mut suspended, &[(build, build_t)]);
        assert_eq!(
            suspended.into_iter().collect::<Vec<_>>(),
            vec![build],
            "closing one machine's window must not resume another"
        );
    }

    #[gpui::test]
    fn a_dialect_refusal_parks_the_link_instead_of_counting_attempts(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = resolvable_machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target.clone(),
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );

            finish_attempt(cx, host, &target, Err("connection refused".into()));
            assert!(
                matches!(
                    RemoteLinks::status_of(cx, id),
                    Some(RemoteStatus::Reconnecting { .. })
                ),
                "an ordinary failure is worth another go"
            );

            finish_attempt(cx, host, &target, Err(a_refusal()));
            let parked = RemoteLinks::status_of(cx, id);
            assert!(
                matches!(parked, Some(RemoteStatus::ServerMismatch(_))),
                "a refusal both builds will repeat verbatim is not a reconnect: {parked:?}"
            );

            // Whatever the pump does with a parked machine, it must not be to
            // put it back on the backoff — that is the loop this replaced.
            for _ in 0..4 {
                pump_tick(cx);
            }
            let link = cx.default_global::<RemoteLinks>().machines.get(&host);
            let link = link.expect("the machine is still known");
            assert!(
                matches!(link.state, LinkState::Mismatched(_)),
                "four ticks later it is still parked, not back on the backoff"
            );
            assert!(!link.attempting);
            assert_eq!(
                link.backoff.attempt(),
                1,
                "the counter still reads the one ordinary failure before the \
                 park; neither the refusal nor the parked ticks moved it"
            );
            let wait = link
                .next_attempt
                .expect("a parked link still looks again eventually")
                .saturating_duration_since(Instant::now());
            assert!(
                wait > RECONNECT_CAP,
                "the next look is on the slow clock, not the reconnect one: {wait:?}"
            );

            // The one way out that does not involve waiting, and the one Update
            // Server ends in.
            RemoteLinks::retry_now(cx, id);
            assert!(
                matches!(
                    RemoteLinks::status_of(cx, id),
                    Some(RemoteStatus::Reconnecting { .. })
                ),
                "asking by hand un-parks it"
            );
        });
    }

    /// What `connect_blocking` hands back when the person at the keyboard
    /// closed the password sheet instead of filling it in, localised wrapper
    /// and all.
    fn a_decline() -> String {
        t_fmt(
            L10nKey::RemoteHostUnreachable,
            &[
                ("machine", "build-box"),
                ("error", crate::daemon::ssh::AUTH_DECLINED),
            ],
        )
    }

    /// Each way an install stops and waits for the user, as the installer
    /// words it and the route ack carries it, before any window wraps it: no
    /// server here for `machine`, none tty7's server here speaks to, a
    /// machine no server runs on, and an install not confirmed.
    fn install_errors(machine: &str) -> [String; 4] {
        use crate::daemon::install::{InstallError, RemoteProtocol, UnsupportedTarget};
        [
            InstallError::MissingBundled {
                asset: "tty7-server-linux-x86_64-musl",
                searched: vec!["/opt/tty7/server".into()],
            },
            InstallError::DialectMismatch {
                origin: "/opt/tty7/server/tty7-server-linux-x86_64-musl".into(),
                wanted: RemoteProtocol::of_this_build(),
                spoke: None,
            },
            InstallError::Unsupported(UnsupportedTarget::UnknownMachine {
                raw: "Linux riscv64".into(),
            }),
            InstallError::Declined {
                host: machine.into(),
                path: "/home/me/.local/share/tty7/bin/tty7-server".into(),
            },
        ]
        .map(|error| std::io::Error::from(error).to_string())
    }

    /// Each stop as the window shows it.
    fn install_stops(machine: &str) -> [String; 4] {
        install_errors(machine).map(|error| remote_connect::route_failure(machine, &error))
    }

    /// Not "could not reach": the machine answered, and what stopped the
    /// install is here, or the kind of machine it is, or a prompt nobody said
    /// yes to.
    #[test]
    fn an_install_that_stopped_is_not_a_machine_out_of_reach() {
        let stops = install_stops("build-box");
        for (said, opening) in stops.iter().zip([
            "no tty7-server to install on build-box: ",
            "no matching tty7-server to install on build-box: ",
            "build-box is not supported: ",
            "install on build-box stopped: ",
        ]) {
            assert!(said.starts_with(opening), "{said}");
        }
        assert!(
            stops[0].contains("/opt/tty7/server"),
            "where it looked: {}",
            stops[0]
        );
        assert!(
            remote_connect::route_failure("build-box", "connection refused")
                .starts_with("could not reach build-box: "),
            "everything else still reads as before"
        );
    }

    /// The window tells a stop by the marker inside what it shows, so every
    /// language's wrapper has to keep the error, and none may read as another.
    #[test]
    fn an_install_stop_reads_as_itself_in_every_language() {
        use crate::daemon::install::InstallStop;
        let stops = [
            InstallStop::MissingServer,
            InstallStop::MismatchedServer,
            InstallStop::UnsupportedMachine,
            InstallStop::NotConfirmed,
        ];
        for lang in crate::ui::i18n::SUPPORTED_LANGUAGES {
            crate::ui::i18n::set_locale(lang.code);
            let unreachable = t(L10nKey::RemoteHostUnreachable);
            for (error, stop) in install_errors("build-box").iter().zip(stops) {
                let said = remote_connect::route_failure("build-box", error);
                assert_eq!(InstallStop::of(&said), Some(stop), "{}: {said}", lang.code);
                assert!(
                    said.replacen(error.as_str(), "", 1).contains("build-box"),
                    "{}: the wrapper names the machine: {said}",
                    lang.code
                );
                assert_ne!(
                    said,
                    unreachable
                        .replace("{machine}", "build-box")
                        .replace("{error}", error),
                    "{}: a stop reads as a machine out of reach",
                    lang.code
                );
            }
        }
        crate::ui::i18n::set_locale(crate::ui::i18n::SUPPORTED_LANGUAGES[0].code);
    }

    /// tty7-315, tty7-91d.33. When the install stops — no server on this
    /// computer for the machine, none of a dialect tty7's server here speaks,
    /// a machine no server runs on, or an install nobody confirmed — every
    /// attempt fails the same way and probes the machine over SSH again, every
    /// thirty seconds, until someone changes something. It waits for Retry
    /// instead.
    #[gpui::test]
    fn an_install_that_stopped_stops_the_reconnect_clock(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let mut views = Vec::new();
            let mut machines = Vec::new();
            for (i, name) in ["missing-box", "mismatched-box", "riscv-box", "fresh-box"]
                .into_iter()
                .enumerate()
            {
                let (host, target) = resolvable_machine(name);
                let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                    target.clone(),
                    WorkspaceId::new(),
                ));
                entry.open = true;
                machines.push((host, target, entry.id, install_stops(name)[i].clone()));
                views.push(entry);
            }
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views,
                    active: None,
                },
            );

            for (host, target, id, error) in &machines {
                finish_attempt(cx, *host, target, Err(error.clone()));
                let after = RemoteLinks::status_of(cx, *id);
                assert!(
                    matches!(&after, Some(RemoteStatus::Failed(e)) if e == error),
                    "it says why and waits: {after:?}"
                );
            }
            for _ in 0..4 {
                pump_tick(cx);
            }
            for (host, _, id, error) in &machines {
                let link = cx.default_global::<RemoteLinks>().machines.get(host);
                let link = link.expect("the machine is still known");
                assert!(
                    matches!(&link.state, LinkState::Failed(e) if e == error),
                    "four ticks later it has not tried again: {error}"
                );
                assert!(!link.attempting, "and nothing is dialling behind it");
                assert_eq!(link.backoff.attempt(), 0, "and no attempt was counted");
                let status = RemoteLinks::status_of(cx, *id);
                assert!(
                    matches!(&status, Some(RemoteStatus::Failed(e)) if e == error),
                    "the strip still says why: {status:?}"
                );
                assert_eq!(
                    status.as_ref().and_then(RemoteStatus::action_label),
                    Some(t(L10nKey::RemoteActionRetry)),
                    "and offers Retry"
                );
            }

            for (_, _, id, _) in &machines {
                RemoteLinks::retry_now(cx, *id);
            }
            pump_tick(cx);
            for (host, _, _, error) in &machines {
                assert!(
                    cx.default_global::<RemoteLinks>()
                        .machines
                        .get(host)
                        .is_some_and(|l| l.attempting),
                    "Retry dials again on the next tick: {error}"
                );
            }
        });
    }

    /// #820. A reconnect that kept asking while nobody was at the keyboard
    /// left one prompt behind per attempt, parked behind the sheet on screen.
    /// Only the newest had anyone waiting on it; the rest came up one after
    /// another once the user was back, and answering them went nowhere. The
    /// pump has to drop a prompt its attempt gave up on — and still keep the
    /// one that is live.
    #[gpui::test]
    fn the_pump_drops_a_prompt_its_attempt_gave_up_on(cx: &mut gpui::TestAppContext) {
        let host = HostId(0x0820_0820);
        let prompt = || crate::daemon::protocol::AuthPromptKind::Password {
            user: "me".into(),
            host: "dropped-box".into(),
        };
        let (stale, _stale_rx, stale_asker) = remote_connect::PendingAuth::for_test(host, prompt());
        let (live, _live_rx, _live_asker) = remote_connect::PendingAuth::for_test(host, prompt());
        drop(stale_asker);
        {
            let _turn = remote_connect::claim_mailbox();
            remote_connect::post_pending_auth(stale);
            remote_connect::post_pending_auth(live);
        }

        cx.update(|cx| {
            crate::ui::windows::WindowRegistry::init(cx);
            pump_auth_sheets(cx);
        });

        // Under the mailbox turn, so no other test's pump is holding ours
        // half-way through.
        let _turn = remote_connect::claim_mailbox();
        let mut parked = PARKED.lock().unwrap();
        let ours: Vec<_> = parked.iter().filter(|p| p.host == host).collect();
        assert_eq!(
            ours.len(),
            1,
            "the live prompt waits for a window; the abandoned one is gone"
        );
        assert!(!ours[0].is_abandoned(), "and the one kept is the live one");
        parked.retain(|p| p.host != host);
    }

    /// #820. Closing the sheet is an answer. The backoff put the same question
    /// back a second later and every thirty seconds after that, so the window
    /// could not be got rid of — which is what the report calls "无法关闭".
    #[gpui::test]
    fn a_declined_password_stops_the_reconnect_clock(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = resolvable_machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target.clone(),
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );

            finish_attempt(cx, host, &target, Err(a_decline()));
            let after = RemoteLinks::status_of(cx, id);
            assert!(
                matches!(after, Some(RemoteStatus::Failed(_))),
                "a refusal to authenticate is not a machine that could not be \
                 reached: {after:?}"
            );

            for _ in 0..4 {
                pump_tick(cx);
            }
            let link = cx.default_global::<RemoteLinks>().machines.get(&host);
            let link = link.expect("the machine is still known");
            assert!(
                matches!(link.state, LinkState::Failed(_)),
                "four ticks later the sheet has not been raised again"
            );
            assert!(!link.attempting, "and nothing is dialling behind it");
            assert_eq!(
                link.backoff.attempt(),
                0,
                "declining is not a failed attempt, so nothing counted one"
            );

            // Retry is the user asking to be asked again, and it is the action
            // the strip already offers on a `Failed` link.
            assert_eq!(
                RemoteStatus::Failed(a_decline()).action_label(),
                Some(t(L10nKey::RemoteActionRetry))
            );
            RemoteLinks::retry_now(cx, id);
            assert!(
                !cx.default_global::<RemoteLinks>().suspended.contains(&host),
                "asking by hand puts the machine back on the clock"
            );
            pump_tick(cx);
            assert!(
                cx.default_global::<RemoteLinks>()
                    .machines
                    .get(&host)
                    .is_some_and(|l| l.attempting),
                "and the pump dials it again on the next tick"
            );
        });
    }

    #[gpui::test]
    fn a_parked_link_looks_again_when_the_slow_clock_runs_out(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (host, _, _) = parked_on_a_refusal(cx);
            pump_tick(cx);

            // Standing in for five minutes of nobody touching anything. The
            // machine's build is not ours to know: someone else's client can
            // update that server, and nothing over here is told when.
            cx.default_global::<RemoteLinks>()
                .machines
                .get_mut(&host)
                .expect("the machine is still known")
                .next_attempt = Some(Instant::now() - std::time::Duration::from_secs(1));
            pump_tick(cx);

            let link = cx.default_global::<RemoteLinks>().machines.get(&host);
            let link = link.expect("the machine is still known");
            assert!(
                link.attempting,
                "the slow clock ran out, so it looked again"
            );
            assert!(
                matches!(link.state, LinkState::Mismatched(_)),
                "and said nothing new on the strip while it did: a look that fails \
                 the same way must not read as a fresh problem"
            );
            assert_eq!(
                link.backoff.attempt(),
                0,
                "looking again is not the backoff coming back"
            );
        });
    }

    #[gpui::test]
    fn a_park_that_is_still_true_goes_straight_back_on_the_slow_clock(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let (host, target, _) = parked_on_a_refusal(cx);
            // The look the slow clock bought, answered the same way as before.
            finish_attempt(cx, host, &target, Err(a_refusal()));
            pump_tick(cx);

            let link = cx.default_global::<RemoteLinks>().machines.get(&host);
            let link = link.expect("the machine is still known");
            let wait = link
                .next_attempt
                .expect("still parked, so still looking again later")
                .saturating_duration_since(Instant::now());
            assert!(
                wait > RECONNECT_CAP,
                "a refusal that repeats resets the slow clock rather than tightening it: {wait:?}"
            );
        });
    }

    #[gpui::test]
    fn disconnecting_rests_at_not_connected_and_connect_undoes_it(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target,
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );

            RemoteLinks::disconnect(cx, host);
            assert!(cx.default_global::<RemoteLinks>().suspended.contains(&host));
            assert_eq!(
                RemoteLinks::status_of(cx, id),
                Some(RemoteStatus::Disconnected),
                "a disconnected machine rests where a never-connected one does"
            );

            RemoteLinks::retry_now(cx, id);
            assert!(
                !cx.default_global::<RemoteLinks>().suspended.contains(&host),
                "asking to connect must outrank having asked to disconnect"
            );
        });
    }

    #[test]
    fn a_reconnect_says_what_went_wrong_last_time() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(
            RemoteStatus::Reconnecting {
                attempt: 0,
                last_error: Some("connection refused".into()),
            }
            .strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripReconnectingWhy,
                &[("machine", "build-box"), ("error", "connection refused")]
            )),
            "the first attempt still needs no count, but it does need a reason"
        );
        assert_eq!(
            RemoteStatus::Reconnecting {
                attempt: 3,
                last_error: Some("connection refused".into()),
            }
            .strip_message("build-box"),
            Some(t_fmt(
                L10nKey::RemoteStripReconnectingAttemptWhy,
                &[
                    ("machine", "build-box"),
                    ("count", "4"),
                    ("error", "connection refused")
                ]
            ))
        );
    }

    /// What `connect_blocking` hands back when the far end answers the hello
    /// with another dialect, localised wrapper and all.
    fn a_refusal() -> String {
        a_refusal_between(5, 6)
    }

    fn a_refusal_between(peer: u32, ours: u32) -> String {
        let error = format!(
            "control peer (build 26.8.1) speaks control v{peer}, this build speaks v{ours}"
        );
        t_fmt(
            L10nKey::RemoteHostNotTty7,
            &[("machine", "build-box"), ("error", &error)],
        )
    }

    #[test]
    fn the_button_calls_a_downgrade_a_downgrade() {
        crate::ui::i18n::set_locale("en");
        assert_eq!(
            t(mismatch_action_key(&a_refusal_between(5, 6))),
            "Update Server",
            "that machine is behind, so putting our server there moves it forward"
        );
        assert_eq!(
            t(mismatch_action_key(&a_refusal_between(7, 6))),
            "Replace Server",
            "that machine is ahead: the same button takes it back a version, and \
             the copy beside it offers updating *this* computer first"
        );
    }

    #[test]
    fn a_hand_run_connect_refused_on_the_dialect_gets_the_same_answer() {
        let target = RemoteTarget::Alias {
            alias: "build-box".into(),
        };
        let flow = ConnectFlow::Failed {
            choice: HostChoice {
                target: target.clone(),
                label: "build-box".into(),
                detail: String::new(),
            },
            error: a_refusal(),
        };
        assert!(
            matches!(
                resolve_status(Some(&flow), &target, None, true),
                Some(RemoteStatus::ServerMismatch(_))
            ),
            "the switcher's own attempt hits the same wall as the supervisor's"
        );
    }

    #[test]
    fn a_server_of_another_dialect_is_named_rather_than_quoted() {
        crate::ui::i18n::set_locale("en");
        let shown = RemoteStatus::ServerMismatch(a_refusal())
            .strip_message("build-box")
            .expect("a parked link still has something to say");
        assert!(
            shown.contains("build-box") && shown.contains("26.8.1"),
            "which machine, and which build is over there: {shown}"
        );
        assert!(
            !shown.contains("control v"),
            "the protocol layer's wording never reaches the strip: {shown}"
        );
        assert_eq!(
            shown,
            crate::ui::remote_connect::dialect_complaint(&a_refusal(), "build-box").unwrap(),
            "the strip and the switcher's error band say the same thing"
        );
    }

    fn failed_flow(alias: &str) -> ConnectFlow {
        ConnectFlow::Failed {
            choice: HostChoice {
                target: RemoteTarget::Alias {
                    alias: alias.to_string(),
                },
                label: alias.to_string(),
                detail: alias.to_string(),
            },
            error: "no route to host".into(),
        }
    }

    #[test]
    fn a_live_link_outranks_this_windows_memory_of_a_failed_connect() {
        let (_, target) = machine("build-box");
        let flow = failed_flow("build-box");

        assert_eq!(
            resolve_status(Some(&flow), &target, Some(RemoteStatus::Attached), true),
            Some(RemoteStatus::Attached),
            "the supervisor got through; the failure the window remembers is over"
        );
        assert_eq!(
            resolve_status(
                Some(&flow),
                &target,
                Some(RemoteStatus::Preempted {
                    by: "desktop".into()
                }),
                true
            ),
            Some(RemoteStatus::Preempted {
                by: "desktop".into()
            }),
            "being displaced is news the failed connect cannot answer for"
        );
        assert_eq!(
            resolve_status(Some(&flow), &target, Some(RemoteStatus::Disconnected), true),
            Some(RemoteStatus::Failed("no route to host".into())),
            "with nothing better on offer the window's own failure still stands"
        );
    }

    #[test]
    fn a_route_that_no_longer_resolves_parks_the_workspace() {
        // #485: the profile is gone, so retrying is pointless — but a link
        // that is up, or one someone else has taken, still outranks it: those
        // panes work no matter what happened to the profile that made them.
        let (_, target) = machine("build-box");
        let flow = failed_flow("build-box");

        assert_eq!(
            resolve_status(
                Some(&flow),
                &target,
                Some(RemoteStatus::Disconnected),
                false
            ),
            Some(RemoteStatus::RouteLost),
            "nothing it could try would succeed, so say that instead of retrying"
        );
        assert_eq!(
            resolve_status(None, &target, None, false),
            Some(RemoteStatus::RouteLost),
            "with no connect flow of its own either"
        );
        assert_eq!(
            resolve_status(Some(&flow), &target, Some(RemoteStatus::Attached), false),
            Some(RemoteStatus::Attached),
            "a live link outranks a lost route"
        );
        assert_eq!(
            resolve_status(
                Some(&flow),
                &target,
                Some(RemoteStatus::Preempted {
                    by: "desktop".into()
                }),
                false
            ),
            Some(RemoteStatus::Preempted {
                by: "desktop".into()
            }),
            "so does being displaced — that is news a lost route cannot answer for"
        );
    }

    #[test]
    fn a_failure_on_one_machine_does_not_speak_for_another() {
        let (_, target) = machine("build-box");
        let flow = failed_flow("gpu-lab");

        assert_eq!(
            resolve_status(Some(&flow), &target, Some(RemoteStatus::Attached), true),
            Some(RemoteStatus::Attached)
        );
        assert_eq!(
            resolve_status(Some(&flow), &target, Some(RemoteStatus::Disconnected), true),
            Some(RemoteStatus::Disconnected),
            "a window on the build box has no business showing the GPU box's error"
        );
    }

    /// The whole point of the reclaim pass: a Take Back has to reach the wire
    /// exactly once, and a refusal has to leave the strip where it found it.
    #[gpui::test]
    fn a_take_back_is_sent_once_and_undone_when_it_is_refused(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target,
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );
            cx.default_global::<RemoteLinks>()
                .preempted
                .insert(id, "desktop".into());

            // Nothing is due while someone else holds it: taking it back is the
            // user's call.
            assert!(reclaims_due(cx, host).is_empty());

            RemoteLinks::retry_now(cx, id);
            assert_eq!(
                reclaims_due(cx, host).len(),
                1,
                "the Take Back has to reach the far end"
            );
            assert!(
                reclaims_due(cx, host).is_empty(),
                "and it has to reach it once, not once every pump tick"
            );
            assert_eq!(
                RemoteLinks::status_of(cx, id),
                Some(RemoteStatus::Connecting),
                "a reclaim in flight is neither taken over nor attached"
            );

            finish_reclaim(
                cx,
                host,
                id,
                ClaimOutcome::Failed("workspace is busy".into()),
            );
            let links = cx.default_global::<RemoteLinks>();
            assert_eq!(
                links.preempted.get(&id).map(String::as_str),
                Some("desktop"),
                "the refusal puts the takeover back, with the name that came with it"
            );
            assert!(!links.attaching.contains(&id));
            assert!(!links.reclaiming.contains_key(&id));
            assert_eq!(
                links.machines.get(&host).and_then(|l| l.last_error.clone()),
                Some("workspace is busy".into())
            );
        });
    }

    #[gpui::test]
    fn a_reclaim_that_lands_leaves_nothing_behind(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target,
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );
            cx.default_global::<RemoteLinks>()
                .preempted
                .insert(id, "desktop".into());
            RemoteLinks::retry_now(cx, id);
            assert_eq!(reclaims_due(cx, host).len(), 1);

            finish_reclaim(
                cx,
                host,
                id,
                ClaimOutcome::Attached {
                    took_over_from: Some("desktop".into()),
                },
            );

            let links = cx.default_global::<RemoteLinks>();
            assert!(!links.preempted.contains_key(&id));
            assert!(!links.reclaiming.contains_key(&id));
            assert!(!links.attaching.contains(&id));
            assert!(
                links
                    .machines
                    .get(&host)
                    .is_some_and(|l| l.attach_sent.contains(&id)),
                "the far end has been told; this link needs no second attach"
            );
            assert!(reclaims_due(cx, host).is_empty());
        });
    }

    /// A link the switcher brought up never sends `WorkspaceAttach` of its own,
    /// so the pass that does has to notice a workspace it has never spoken for.
    #[gpui::test]
    fn a_workspace_never_attached_on_this_link_is_due(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);

            let (host, target) = machine("build-box");
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target,
                WorkspaceId::new(),
            ));
            entry.open = true;
            let id = entry.id;
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            );

            assert_eq!(
                reclaims_due(cx, host),
                workspaces_on(cx, host),
                "nothing has been said to this machine yet, so everything open on it is due"
            );
            finish_reclaim(
                cx,
                host,
                id,
                ClaimOutcome::Attached {
                    took_over_from: None,
                },
            );
            assert!(
                reclaims_due(cx, host).is_empty(),
                "one attach per workspace per link"
            );
        });
    }

    /// One open remote workspace on `build-box`, ready for the reclaim pass.
    fn open_remote_workspace(cx: &mut gpui::App) -> (HostId, WorkspaceId) {
        crate::core::config::pin_test_config_dir();
        cx.set_global(crate::core::config::Config::default());
        crate::ui::windows::WindowRegistry::init(cx);

        let (host, target) = machine("build-box");
        let mut entry =
            crate::core::session::WindowView::on_remote(RemoteRef::new(target, WorkspaceId::new()));
        entry.open = true;
        let id = entry.id;
        WorkspaceStore::install_for_test(
            cx,
            crate::core::session::WindowViews {
                views: vec![entry],
                active: None,
            },
        );
        (host, id)
    }

    /// The name a client that came back gives way to. The machine's own name is
    /// not somebody else: a connection of ours that the far end has not noticed
    /// is gone yet holds the workspace under it.
    #[test]
    fn only_a_holder_under_another_name_is_somebody_else() {
        use tty7_core::core::machine::Attachment;

        let held = |name: &str| Attachment::new("token", name);
        assert_eq!(held_by_other(None, "laptop"), None);
        assert_eq!(held_by_other(Some(&held("laptop")), "laptop"), None);
        assert_eq!(held_by_other(Some(&held("")), "laptop"), None);
        assert_eq!(
            held_by_other(Some(&held("desktop")), "laptop"),
            Some("desktop".to_string())
        );
    }

    /// The bug behind a sleeping laptop taking its workspace back from the
    /// desktop the moment it woke: the attach that follows a reconnect is not
    /// something the user asked for, so it must not take anything. Opening a
    /// workspace, and Take Back, still do.
    #[gpui::test]
    fn only_an_attach_the_user_asked_for_takes_the_workspace(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (host, id) = open_remote_workspace(cx);
            assert_eq!(
                claim_for(cx.default_global::<RemoteLinks>(), id),
                Claim::Take,
                "a workspace this client has never held is being opened"
            );

            assert_eq!(reclaims_due(cx, host).len(), 1);
            finish_reclaim(
                cx,
                host,
                id,
                ClaimOutcome::Attached {
                    took_over_from: None,
                },
            );
            assert_eq!(
                claim_for(cx.default_global::<RemoteLinks>(), id),
                Claim::IfFree,
                "held once, so the next attach over a new link is a reconnect"
            );

            cx.default_global::<RemoteLinks>()
                .preempted
                .insert(id, "desktop".into());
            RemoteLinks::retry_now(cx, id);
            assert_eq!(
                claim_for(cx.default_global::<RemoteLinks>(), id),
                Claim::Take,
                "Take Back is the user's call"
            );
        });
    }

    #[gpui::test]
    fn a_workspace_found_held_is_left_to_the_holder(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (host, id) = open_remote_workspace(cx);
            cx.default_global::<RemoteLinks>().held_before.insert(id);
            assert_eq!(reclaims_due(cx, host).len(), 1);

            finish_reclaim(cx, host, id, ClaimOutcome::HeldBy("desktop".into()));

            assert_eq!(
                RemoteLinks::status_of(cx, id),
                Some(RemoteStatus::Preempted {
                    by: "desktop".into()
                }),
                "it opens taken over, and says by whom"
            );
            let links = cx.default_global::<RemoteLinks>();
            assert!(!links.attaching.contains(&id));
            assert!(
                links.held_before.contains(&id),
                "still ours to put back if the holder lets go before the next reconnect"
            );
            assert!(
                links
                    .machines
                    .get(&host)
                    .is_some_and(|l| l.attach_sent.contains(&id)),
                "the answer is in; this link needs no second attach"
            );
            assert!(
                reclaims_due(cx, host).is_empty(),
                "taking it back is the user's call, not the pump's"
            );
        });
    }

    /// The same answer as above, when it arrives with a reconnect instead of
    /// from the pump: the pump has nothing left to send over that link.
    #[gpui::test]
    fn a_reconnect_that_finds_the_workspace_held_comes_back_taken_over(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let (host, id) = open_remote_workspace(cx);
            cx.default_global::<RemoteLinks>().held_before.insert(id);

            yield_after_reconnect(cx, host, id, "desktop".into());

            assert_eq!(
                RemoteLinks::status_of(cx, id),
                Some(RemoteStatus::Preempted {
                    by: "desktop".into()
                })
            );
            assert!(reclaims_due(cx, host).is_empty());
        });
    }

    /// Reopening a workspace after closing its window is an open like any
    /// other, so it must not inherit a reconnect's politeness.
    #[gpui::test]
    fn closing_a_workspaces_window_forgets_that_it_was_held(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (_, id) = open_remote_workspace(cx);
            let stranger = WorkspaceId::new();
            let links = cx.default_global::<RemoteLinks>();
            links.held_before.insert(id);
            links.held_before.insert(stranger);

            forget_closed_workspaces(cx);

            let links = cx.default_global::<RemoteLinks>();
            assert!(links.held_before.contains(&id), "its window is still open");
            assert!(
                !links.held_before.contains(&stranger),
                "no window shows it any more"
            );
        });
    }

    /// The switcher's error band reads the supervisor through `machine_error`.
    /// Dismiss has to silence exactly the failure on screen — the band used
    /// to come straight back on the next frame — and Try Again has to turn
    /// the band into Connecting while the dial is out.
    #[gpui::test]
    fn the_switcher_band_hears_dismiss_and_retry(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let (host, _) = resolvable_machine("dismissed-box");
            RemoteLinks::mark(cx, host, |link| {
                link.state = LinkState::Reconnecting;
                link.last_error = Some("connection timed out".into());
            });
            assert_eq!(
                RemoteLinks::machine_error(cx, host).as_deref(),
                Some("connection timed out")
            );

            RemoteLinks::dismiss_machine_error(cx, host, "connection timed out");
            assert_eq!(
                RemoteLinks::machine_error(cx, host),
                None,
                "the same failure again stays dismissed"
            );

            RemoteLinks::mark(cx, host, |link| {
                link.last_error = Some("host key changed".into());
            });
            assert_eq!(
                RemoteLinks::machine_error(cx, host).as_deref(),
                Some("host key changed"),
                "a different failure is news"
            );

            RemoteLinks::mark(cx, host, |link| link.attempting = true);
            assert_eq!(
                RemoteLinks::machine_error(cx, host),
                None,
                "an attempt on the wire is Connecting, not the old reason"
            );

            RemoteLinks::mark(cx, host, |link| {
                link.attempting = false;
                link.state = LinkState::Reconnecting;
                link.backoff = Backoff::default();
            });
            RemoteLinks::retry_machine_now(cx, host);
            let links = cx.default_global::<RemoteLinks>();
            let link = links.machines.get(&host).expect("still supervised");
            assert!(
                link.next_attempt.is_some_and(|at| at <= Instant::now()),
                "Try Again dials on the next tick instead of waiting out the backoff"
            );
            assert!(!links.suspended.contains(&host));
        });
    }

    /// The app the windows below open in, with tty7's prompt cards when
    /// `cards`, and gpui's test prompts otherwise.
    fn consent_app(cx: &mut gpui::TestAppContext, cards: bool) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::core::config::pin_test_config_dir();
            cx.set_global(crate::core::config::Config::default());
            crate::ui::windows::WindowRegistry::init(cx);
            if cards {
                crate::ui::prompt::install(cx);
            }
        });
    }

    /// A window of the app, as the app opens one (its `Root` around a
    /// `Tty7App`), registered as the window of `workspace` (its own when
    /// `None`).
    fn consent_window(
        cx: &mut gpui::TestAppContext,
        workspace: Option<WorkspaceId>,
    ) -> (gpui::AnyWindowHandle, gpui::Entity<Tty7App>) {
        use gpui::AppContext as _;
        let window = cx.add_window(|window, cx| {
            let app = cx.new(|cx| {
                Tty7App::with_session(
                    None,
                    Some(crate::core::session::Session::default()),
                    window,
                    cx,
                )
            });
            gpui_component::Root::new(app, window, cx)
        });
        let app = window
            .update(cx, |root, _, _| {
                root.view().clone().downcast::<Tty7App>().ok().unwrap()
            })
            .unwrap();
        let handle: gpui::AnyWindowHandle = window.into();
        let weak = app.downgrade();
        app.update(cx, |app, cx| {
            let workspace = workspace.unwrap_or(app.workspace);
            crate::ui::windows::WindowRegistry::register(cx, workspace, handle, weak);
        });
        cx.background_executor.run_until_parked();
        (handle, app)
    }

    /// A remote workspace on `name`, open, for [`consent_window`] to show.
    fn workspace_on(cx: &mut gpui::TestAppContext, name: &str) -> (HostId, WorkspaceId) {
        let (host, target) = resolvable_machine(name);
        let mut entry =
            crate::core::session::WindowView::on_remote(RemoteRef::new(target, WorkspaceId::new()));
        entry.open = true;
        let id = entry.id;
        cx.update(|cx| {
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![entry],
                    active: None,
                },
            )
        });
        (host, id)
    }

    fn post_install(pending: remote_connect::PendingInstall) {
        let _turn = remote_connect::claim_mailbox();
        remote_connect::post_pending_install(pending);
    }

    fn install_waits_for(host: HostId) -> bool {
        let _turn = remote_connect::claim_mailbox();
        remote_connect::install_waits_for(host)
    }

    fn pump_installs(cx: &mut gpui::TestAppContext) {
        cx.update(pump_install_consent);
        cx.run_until_parked();
    }

    fn prompt_up(cx: &mut gpui::TestAppContext, window: gpui::AnyWindowHandle) -> bool {
        window
            .update(cx, |_, window, cx| {
                crate::ui::prompt::is_open_in(window, cx)
            })
            .unwrap()
    }

    /// tty7-91d.32. The install the switcher's connect wants confirmed is
    /// asked in the window that connects, ahead of a window the machine's
    /// workspace is open in, and Return there says yes. A second request
    /// waits behind the prompt on screen rather than taking its place, which
    /// would answer the first with nothing.
    #[gpui::test]
    fn an_install_is_asked_in_the_window_connecting_to_its_machine(cx: &mut gpui::TestAppContext) {
        consent_app(cx, true);
        let (host, workspace) = workspace_on(cx, "consent-box");
        let (on_the_machine, _) = consent_window(cx, Some(workspace));
        let (connecting, connecting_app) = consent_window(cx, None);
        let (_, target) = resolvable_machine("consent-box");
        connecting_app.update(cx, |app, _| {
            app.connect = Some(ConnectFlow::Connecting {
                choice: remote_connect::HostChoice {
                    target,
                    label: "consent-box".into(),
                    detail: String::new(),
                },
            });
        });
        let request = remote_connect::install_request_for_test("wsl:consent-box");
        let (first, first_asker) = remote_connect::PendingInstall::for_test(request.clone(), host);
        let (second, _second_asker) = remote_connect::PendingInstall::for_test(request, host);

        post_install(first);
        pump_installs(cx);
        assert!(prompt_up(cx, connecting), "asked in the window connecting");
        assert!(!prompt_up(cx, on_the_machine), "and only there");

        post_install(second);
        pump_installs(cx);
        assert!(
            install_waits_for(host),
            "the second waits for the prompt on screen to go"
        );

        let mut vcx = gpui::VisualTestContext::from_window(connecting, cx);
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(
            first_asker.wait(Duration::from_secs(5)),
            InstallDecision::Approve
        );
        let _turn = remote_connect::claim_mailbox();
        drop(remote_connect::take_pending_installs());
    }

    /// tty7-91d.32. A reconnect's install is asked in a window its machine's
    /// workspace is open in, unbidden, over whatever was being typed there:
    /// Return cancels. It is not raised over a password sheet, which it would
    /// cover.
    #[gpui::test]
    fn an_install_asked_unbidden_is_not_confirmed_by_return(cx: &mut gpui::TestAppContext) {
        consent_app(cx, true);
        let (host, workspace) = workspace_on(cx, "reconnect-box");
        let (window, app) = consent_window(cx, Some(workspace));
        let request = remote_connect::install_request_for_test("wsl:reconnect-box");
        let (pending, asker) = remote_connect::PendingInstall::for_test(request, host);

        let (sheet, _sheet_rx, sheet_asker) = remote_connect::PendingAuth::for_test(
            host,
            crate::daemon::protocol::AuthPromptKind::Password {
                user: "me".into(),
                host: "reconnect-box".into(),
            },
        );
        window
            .update(cx, |_, window, cx| {
                app.update(cx, |app, cx| {
                    assert!(matches!(
                        app.raise_routed_auth(sheet, window, cx),
                        SheetOutcome::Raised
                    ));
                })
            })
            .unwrap();
        post_install(pending);
        pump_installs(cx);
        assert!(!prompt_up(cx, window), "not over the password sheet");
        assert!(install_waits_for(host), "it waits for the sheet to go");

        drop(sheet_asker);
        window
            .update(cx, |_, window, cx| {
                app.update(cx, |app, cx| app.retract_abandoned_routed_auth(window, cx))
            })
            .unwrap();
        pump_installs(cx);
        assert!(prompt_up(cx, window), "asked in the machine's window");

        let mut vcx = gpui::VisualTestContext::from_window(window, cx);
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(asker.wait(Duration::from_secs(5)), InstallDecision::Decline);
    }

    /// tty7-91d.38. A pane in another tab that has asked for a password has no
    /// sheet on screen for the install prompt to cover.
    #[gpui::test]
    fn an_install_is_asked_despite_a_question_in_another_tab(cx: &mut gpui::TestAppContext) {
        use crate::ui::ssh_prompt::test_questions::{password, ssh_tab};
        consent_app(cx, true);
        let (host, workspace) = workspace_on(cx, "asking-box");
        let (window, app) = consent_window(cx, Some(workspace));
        let mut vcx = gpui::VisualTestContext::from_window(window, cx);
        let _front = ssh_tab(1, &app, &mut vcx);
        let mut back = ssh_tab(2, &app, &mut vcx);
        back.ask(1, password("elsewhere"), &app, &mut vcx);

        let request = remote_connect::install_request_for_test("wsl:asking-box");
        let (pending, _asker) = remote_connect::PendingInstall::for_test(request, host);
        post_install(pending);
        pump_installs(cx);
        assert!(prompt_up(cx, window), "asked at once");
        let _turn = remote_connect::claim_mailbox();
        drop(remote_connect::take_pending_installs());
    }

    /// Answers the install prompt on screen once its attempt has stopped
    /// waiting, with the machine waiting for Retry as the attempt's "not
    /// confirmed" leaves it. The supervisor is marked running, so that trying
    /// the machine again is seen without an attempt being made.
    fn answer_late(
        cx: &mut gpui::TestAppContext,
        name: &str,
        answer: &str,
    ) -> (HostId, crate::daemon::install::InstallRequest) {
        consent_app(cx, false);
        let (host, workspace) = workspace_on(cx, name);
        let _window = consent_window(cx, Some(workspace));
        let request = remote_connect::install_request_for_test(&format!("wsl:{name}"));
        let (pending, asker) = remote_connect::PendingInstall::for_test(request.clone(), host);

        post_install(pending);
        pump_installs(cx);
        assert!(cx.has_pending_prompt(), "asked");

        assert_eq!(
            asker.wait(Duration::from_millis(1)),
            InstallDecision::Decline,
            "the attempt stops waiting first"
        );
        cx.update(|cx| {
            let links = cx.default_global::<RemoteLinks>();
            links.suspended.insert(host);
            links.pumping = true;
        });
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
        (host, request)
    }

    /// tty7-91d.32. A yes that comes after the attempt stopped waiting is not
    /// lost: it is kept for the same install, and the machine is tried again
    /// at once. That the next attempt takes it rather than asking again is
    /// shown by `remote_connect`'s tests.
    #[gpui::test]
    fn a_late_yes_installs_without_asking_again(cx: &mut gpui::TestAppContext) {
        let (host, request) = answer_late(cx, "late-box", t(L10nKey::SettingsInstall));
        cx.update(|cx| {
            let links = cx.default_global::<RemoteLinks>();
            assert!(!links.suspended.contains(&host), "tried again");
            assert!(
                links
                    .machines
                    .get(&host)
                    .is_some_and(|l| l.next_attempt.is_some()),
                "now"
            );
        });
        // remote_connect's tests show the next attempt taking it.
        assert!(
            remote_connect::approved_late(&request),
            "with the yes kept for it"
        );
    }

    /// A no that comes late changes nothing: the machine goes on waiting for
    /// Retry, and the next attempt asks.
    #[gpui::test]
    fn a_late_no_is_not_kept(cx: &mut gpui::TestAppContext) {
        let (host, request) = answer_late(cx, "late-no-box", t(L10nKey::Cancel));
        cx.update(|cx| {
            assert!(cx.default_global::<RemoteLinks>().suspended.contains(&host));
        });
        assert!(!remote_connect::approved_late(&request));
    }

    #[gpui::test]
    fn an_offline_remote_keeps_stale_summaries_until_reconnect_and_successful_sync(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::agent_session_data::{
            AGENT_SESSION_LOG_DEBOUNCE, AgentSessionLogAvailability, AgentSessionLogStatus,
        };
        use crate::ui::app::test_window::harness;
        use crate::ui::machine_mirror::MachineMirrors;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;
        use std::time::Duration;
        use tty7_core::core::agent_session::{
            AgentSessionEventKind, AgentSessionLogEntry, AgentSessionSummary,
        };
        use tty7_core::core::machine::{Machine, Workspace};
        use tty7_core::daemon::control::{
            AgentSessionLogReply, CONTROL_VERSION, ControlClientMsg, ControlHello, ControlHelloOk,
            ControlReply, ControlServerMsg, feature,
        };
        use tty7_core::daemon::protocol::PROTOCOL_VERSION;
        use tty7_core::host::Host as _;
        use tty7_core::host::remote::RemoteHost;

        let (app, mut vcx) = harness(cx);
        let ws = app.read_with(&vcx, |app, _| app.workspace);
        let target = RemoteTarget::Wsl {
            distro: "build-box".into(),
        };
        let host = target.host_id();
        let connection_key = target.connection_key();
        let machine_ws = WorkspaceId::new();
        let session: AgentSessionSummary = serde_json::from_value(serde_json::json!({
            "id": "0f8fad5b-d9cb-469f-a165-70867728950e",
            "workspace": machine_ws,
            "agent": "pi",
            "title": "parser fix",
            "phase": "ended",
            "status": "done",
            "created_at": 10,
            "last_activity_at": 20,
            "ended_at": 20,
            "revision": 1
        }))
        .unwrap();
        let session_id = session.id;
        let log = AgentSessionLogReply {
            task: None,
            operation: None,
            id: session_id,
            revision: 1,
            entries: vec![AgentSessionLogEntry {
                seq: 1,
                at_ms: 10,
                event: AgentSessionEventKind::Start,
            }],
            truncated: false,
        };

        let (peer_client, peer_server) = UnixStream::pair().unwrap();
        let (seen_tx, seen_rx) = mpsc::channel();
        let peer_log = log.clone();
        std::thread::spawn(move || {
            let mut r = peer_server.try_clone().unwrap();
            let mut w = peer_server;
            if !matches!(
                ControlClientMsg::read(&mut r),
                Ok(ControlClientMsg::Hello(_))
            ) {
                return;
            }
            let _ = ControlServerMsg::HelloOk(ControlHelloOk {
                control_version: CONTROL_VERSION,
                protocol_version: PROTOCOL_VERSION,
                build: "fake-peer".into(),
                separator: '/',
                home: "/home/fake".into(),
                features: vec![
                    feature::CONTROL.into(),
                    feature::HOST_RPC.into(),
                    feature::AGENT_SESSIONS.into(),
                ],
                instance: "fake-instance".into(),
            })
            .encode(&mut w);
            loop {
                match ControlClientMsg::read(&mut r) {
                    Ok(ControlClientMsg::Request { req_id, req }) => {
                        let reply = match &req {
                            ControlRequest::AgentSessionLog { .. } => {
                                ControlReply::Ok(ReplyOk::AgentSessionLog(peer_log.clone()))
                            }
                            ControlRequest::AgentSessionDismiss { .. } => {
                                ControlReply::Ok(ReplyOk::Unit)
                            }
                            ControlRequest::Ping => ControlReply::Ok(ReplyOk::Pong),
                            _ => ControlReply::Ok(ReplyOk::Unit),
                        };
                        let _ = seen_tx.send(req);
                        if (ControlServerMsg::Response { req_id, reply })
                            .encode(&mut w)
                            .is_err()
                        {
                            return;
                        }
                    }
                    _ => return,
                }
            }
        });
        let remote = RemoteHost::over_unix(
            peer_client,
            &connection_key,
            &ControlHello::gui("tok", "test"),
        )
        .unwrap();
        assert_eq!(remote.id(), host);
        assert!(remote.supports_agent_sessions());

        app.update(&mut vcx, |app, cx| {
            WorkspaceStore::install_for_test(
                cx,
                crate::core::session::WindowViews {
                    views: vec![crate::core::session::WindowView {
                        id: ws,
                        host: Some(RemoteRef::new(target.clone(), machine_ws)),
                        open: true,
                        ..Default::default()
                    }],
                    active: Some(ws),
                },
            );
            RemoteLinks::mark(cx, host, |link| link.state = LinkState::Attached);
            remote_connect::HostLinks::insert(cx, Arc::clone(&remote), PathBuf::from("/home/fake"));
            MachineMirrors::install(
                cx,
                host,
                Machine {
                    workspaces: vec![Workspace {
                        id: machine_ws,
                        ..Workspace::default()
                    }],
                    panes: Vec::new(),
                },
            );
            MachineMirrors::note_synced_agent_sessions(cx, host, machine_ws, vec![session.clone()]);
            assert!(!app.agent_sessions_stale(cx));
            assert_eq!(
                app.agent_session_log_availability(cx),
                AgentSessionLogAvailability::Supported
            );

            // The node goes offline: its synced summaries stay in the mirror,
            // marked stale, and log/dismiss are disabled.
            RemoteLinks::mark(cx, host, |link| link.state = LinkState::Reconnecting);
            remote_connect::HostLinks::remove(cx, host);
            assert_eq!(
                WorkspaceStore::agent_sessions(cx, ws),
                vec![session.clone()],
                "offline keeps the last synced summaries"
            );
            assert!(app.agent_sessions_stale(cx));
            assert_eq!(
                app.agent_session_log_availability(cx),
                AgentSessionLogAvailability::Offline
            );
            assert!(app.select_agent_session(session_id, cx));
            assert_eq!(
                app.agent_session_log_status(),
                &AgentSessionLogStatus::Offline
            );
            assert!(!app.agent_session_logs.has_pending());
            app.dismiss_agent_session(session_id, cx);
            assert_eq!(app.selected_agent_session(), Some(session_id));
            assert!(
                WorkspaceStore::agent_session_in_mirror(cx, ws, session_id).is_some(),
                "offline dismiss is refused"
            );
            assert!(
                seen_rx.try_recv().is_err(),
                "offline must not send log or dismiss requests"
            );

            // Reconnecting alone does not clear stale: a fresh sync must land.
            RemoteLinks::mark(cx, host, |link| link.state = LinkState::Attached);
            remote_connect::HostLinks::insert(cx, Arc::clone(&remote), PathBuf::from("/home/fake"));
            assert!(
                app.agent_sessions_stale(cx),
                "Attached before the tree sync is still stale"
            );
            assert_eq!(
                app.agent_session_log_availability(cx),
                AgentSessionLogAvailability::Offline
            );
        });

        // A successful summary sync clears stale and re-enables log fetches.
        app.update(&mut vcx, |app, cx| {
            let machine_ws = WorkspaceStore::machine_workspace(cx, ws);
            MachineMirrors::note_synced_agent_sessions(cx, host, machine_ws, vec![session.clone()]);
            assert!(!app.agent_sessions_stale(cx));
            assert_eq!(
                app.agent_session_log_availability(cx),
                AgentSessionLogAvailability::Supported
            );
            assert!(app.select_agent_session(session_id, cx));
        });
        vcx.executor()
            .advance_clock(AGENT_SESSION_LOG_DEBOUNCE + Duration::from_millis(1));
        vcx.run_until_parked();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            vcx.run_until_parked();
            if matches!(
                app.read_with(&vcx, |app, _| app.agent_session_log_status().clone()),
                AgentSessionLogStatus::Ready { revision: 1, .. }
            ) {
                break;
            }
            assert!(Instant::now() < deadline, "log fetch did not recover");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            app.read_with(&vcx, |app, _| app
                .cached_agent_session_log(session_id)
                .map(|log| log.entries.len())),
            Some(1)
        );

        app.update(&mut vcx, |app, cx| {
            app.dismiss_agent_session(session_id, cx)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_dismiss = false;
        while Instant::now() < deadline && !saw_dismiss {
            vcx.run_until_parked();
            match seen_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(ControlRequest::AgentSessionDismiss { id }) if id == session_id => {
                    saw_dismiss = true;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_dismiss, "dismiss recovers after reconnect and sync");
    }

    /// Which window a machine's own questions come up in, and how long they
    /// keep the one sheet there is.
    mod machine_questions {
        use super::*;
        use crate::daemon::protocol::{AuthPromptKind, AuthResponse};
        use crate::ui::ssh_prompt::test_questions::{banners, password, submit, typed};
        use gpui::{AnyWindowHandle, Entity, TestAppContext, VisualTestContext};
        use std::thread::JoinHandle;

        /// An attempt on `name` asks, on a thread of its own as they all do.
        fn attempt_asks(name: &str, prompt: AuthPromptKind) -> JoinHandle<AuthResponse> {
            let route = crate::daemon::router::RouteTarget::Wsl {
                distro: name.to_string(),
            };
            remote_connect::note_origin(&route, &resolvable_machine(name).1);
            std::thread::spawn(move || {
                use crate::daemon::router::RouteAuthResponder as _;
                remote_connect::GuiRouteAuth.respond(&route, &prompt)
            })
        }

        fn answer(attempt: JoinHandle<AuthResponse>, why: &str) -> AuthResponse {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !attempt.is_finished() {
                assert!(Instant::now() < deadline, "{why}: still waiting");
                std::thread::sleep(Duration::from_millis(5));
            }
            attempt.join().unwrap()
        }

        fn connect(app: &Entity<Tty7App>, name: &str, cx: &mut TestAppContext) {
            let choice = remote_connect::HostChoice {
                target: resolvable_machine(name).1,
                label: name.into(),
                detail: String::new(),
            };
            app.update(cx, |app, cx| {
                app.connect = Some(ConnectFlow::Connecting { choice });
                cx.notify();
            });
        }

        fn sheet_drawn(
            window: AnyWindowHandle,
            app: &Entity<Tty7App>,
            cx: &mut TestAppContext,
        ) -> bool {
            window
                .update(cx, |_, window, cx| {
                    app.read(cx).ssh_sheet_is_drawn(window, cx)
                })
                .unwrap()
        }

        /// The pump, until the sheet is up in `window`.
        fn pump_until_drawn(
            window: AnyWindowHandle,
            app: &Entity<Tty7App>,
            cx: &mut TestAppContext,
        ) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                cx.update(pump_auth_sheets);
                cx.run_until_parked();
                if sheet_drawn(window, app, cx) {
                    return;
                }
                assert!(Instant::now() < deadline, "no sheet came up");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// The pump, until a question of `name`'s waits for its turn.
        fn pump_until_parked(name: &str, cx: &mut TestAppContext) {
            let host = resolvable_machine(name).0;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                cx.update(pump_auth_sheets);
                cx.run_until_parked();
                if PARKED.lock().unwrap().iter().any(|p| p.host == host) {
                    return;
                }
                assert!(Instant::now() < deadline, "{name}'s question never came");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn open_switcher(app: &Entity<Tty7App>, window: AnyWindowHandle, cx: &mut TestAppContext) {
            let app = app.clone();
            window
                .update(cx, |_, window, cx| {
                    app.update(cx, |app, cx| app.open_switcher(window, cx))
                })
                .unwrap();
            cx.run_until_parked();
        }

        /// tty7-kut.32. No workspace of the machine is open anywhere before the
        /// first connect to it, and that is the window that has to ask.
        #[gpui::test]
        fn a_first_connect_asks_in_the_window_that_connects(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (other, other_app) = consent_window(cx, None);
            let (window, app) = consent_window(cx, None);
            open_switcher(&app, window, cx);
            connect(&app, "first-box", cx);

            let attempt = attempt_asks("first-box", password("first-box"));
            pump_until_drawn(window, &app, cx);
            assert!(!sheet_drawn(other, &other_app, cx));

            let mut vcx = VisualTestContext::from_window(window, cx);
            vcx.simulate_input("alpha");
            submit(&mut vcx);
            assert_eq!(
                answer(attempt, "the password was typed"),
                AuthResponse::Secret("alpha".into())
            );

            vcx.simulate_keystrokes("escape");
            app.read_with(&vcx, |app, _| {
                assert!(
                    app.switcher.is_none(),
                    "the switcher has the keyboard again"
                )
            });
        }

        #[gpui::test]
        fn closing_a_first_connects_sheet_ends_the_wait_at_once(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (window, app) = consent_window(cx, None);
            open_switcher(&app, window, cx);
            connect(&app, "unknown-box", cx);

            let attempt = attempt_asks("unknown-box", password("unknown-box"));
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(
                answer(attempt, "the sheet was closed"),
                AuthResponse::Cancelled
            );

            let attempt = attempt_asks(
                "unknown-box",
                AuthPromptKind::HostKeyUnknown {
                    host: "unknown-box".into(),
                    port: 22,
                    algorithm: "ssh-ed25519".into(),
                    fingerprint_sha256: "SHA256:zzz".into(),
                    previously_known_as: None,
                },
            );
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(
                answer(attempt, "the key was not trusted"),
                AuthResponse::HostKeyDecision {
                    accept: false,
                    remember: false
                }
            );
            app.read_with(cx, |app, _| assert!(app.switcher.is_some()));
        }

        /// The same window an install is confirmed in: the one connecting,
        /// ahead of one with a workspace on the machine.
        #[gpui::test]
        fn a_password_is_asked_where_an_install_would_be(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (_, workspace) = workspace_on(cx, "shared-box");
            let (on_the_machine, on_the_machine_app) = consent_window(cx, Some(workspace));
            let (connecting, connecting_app) = consent_window(cx, None);
            connect(&connecting_app, "shared-box", cx);

            let attempt = attempt_asks("shared-box", password("shared-box"));
            pump_until_drawn(connecting, &connecting_app, cx);
            assert!(!sheet_drawn(on_the_machine, &on_the_machine_app, cx));
            VisualTestContext::from_window(connecting, cx).simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);

            connecting_app.update(cx, |app, _| app.connect = None);
            let attempt = attempt_asks("shared-box", password("shared-box"));
            pump_until_drawn(on_the_machine, &on_the_machine_app, cx);
            VisualTestContext::from_window(on_the_machine, cx).simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);
        }

        /// tty7's server on a machine can be updated from the switcher with no
        /// workspace of the machine open.
        #[gpui::test]
        fn a_password_is_asked_in_the_window_updating_the_server(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (window, app) = consent_window(cx, None);
            let host = resolvable_machine("old-box").0;
            let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
            app.update(cx, |app, cx| {
                app.watch_for_restart_consent(host, running.clone(), cx)
            });

            let attempt = attempt_asks("old-box", password("old-box"));
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);

            running.store(false, std::sync::atomic::Ordering::Relaxed);
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.run_until_parked();
            app.read_with(cx, |app, _| assert!(!app.busy_with(host)));
        }

        #[gpui::test]
        fn a_connect_moved_on_from_does_not_end_the_next_one(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (window, app) = consent_window(cx, None);
            connect(&app, "second-box", cx);
            let came_back = |name: &str, cx: &mut TestAppContext| {
                let choice = HostChoice {
                    target: resolvable_machine(name).1,
                    label: name.into(),
                    detail: String::new(),
                };
                window
                    .update(cx, |_, window, cx| {
                        app.update(cx, |app, cx| {
                            app.finish_connect(choice, Err("declined".into()), window, cx);
                            matches!(app.connect, Some(ConnectFlow::Failed { .. }))
                        })
                    })
                    .unwrap()
            };
            assert!(!came_back("first-box", cx));
            assert!(came_back("second-box", cx));
        }

        fn banner() -> AuthPromptKind {
            AuthPromptKind::Banner {
                text: "Authorized use only".into(),
            }
        }

        fn close(window: AnyWindowHandle, cx: &mut TestAppContext) {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
        }

        /// tty7-kut.43. The daemon goes on with the login by itself; the
        /// attempt used to stand still until its two minutes were up, or until
        /// a window took the banner off it.
        #[gpui::test]
        fn a_login_banner_does_not_hold_up_the_connection(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let attempt = attempt_asks("banner-box", banner());
            answer(attempt, "a banner is not a question");
        }

        /// tty7-kut.43. A banner took the one sheet there is and never let go
        /// of it, and every other machine's password waited for it.
        #[gpui::test]
        fn a_login_banner_leaves_the_sheet_to_other_machines(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (_, workspace) = workspace_on(cx, "banner-box");
            let (_, with_banner) = consent_window(cx, Some(workspace));
            let (window, app) = consent_window(cx, None);
            connect(&app, "password-box", cx);

            let shown = attempt_asks("banner-box", banner());
            let deadline = Instant::now() + Duration::from_secs(5);
            while banners(&with_banner, cx).is_empty() {
                assert!(Instant::now() < deadline, "the banner is shown");
                cx.update(pump_auth_sheets);
                std::thread::sleep(Duration::from_millis(5));
            }
            answer(shown, "a banner is not a question");
            // The machine is dialled again, and greets again.
            answer(attempt_asks("banner-box", banner()), "nor is the next");
            cx.update(pump_auth_sheets);
            assert_eq!(banners(&with_banner, cx), ["Authorized use only"]);

            let attempt = attempt_asks("password-box", password("password-box"));
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);
        }

        /// tty7-kut.43. The window goes, and its machine's question with it.
        #[gpui::test]
        fn closing_a_window_leaves_the_sheet_to_other_machines(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (closing, closing_app) = consent_window(cx, None);
            connect(&closing_app, "closing-box", cx);
            let attempt = attempt_asks("closing-box", password("closing-box"));
            pump_until_drawn(closing, &closing_app, cx);
            drop(closing_app);
            close(closing, cx);
            assert_eq!(
                answer(attempt, "its window is gone"),
                AuthResponse::Cancelled
            );

            let (window, app) = consent_window(cx, None);
            connect(&app, "password-box", cx);
            let attempt = attempt_asks("password-box", password("password-box"));
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);
        }

        #[gpui::test]
        fn a_machines_question_ends_when_its_window_moves_on(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (window, app) = consent_window(cx, None);
            connect(&app, "left-box", cx);
            let attempt = attempt_asks("left-box", password("left-box"));
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_input("alp");

            connect(&app, "next-box", cx);
            cx.run_until_parked();
            assert!(!sheet_drawn(window, &app, cx));
            assert_eq!(
                answer(attempt, "nobody is connecting to it"),
                AuthResponse::Cancelled
            );

            // The rest of what was being typed is not for the next machine.
            let attempt = attempt_asks("next-box", password("next-box"));
            pump_until_drawn(window, &app, cx);
            let mut vcx = VisualTestContext::from_window(window, cx);
            vcx.simulate_input("ha");
            assert_eq!(typed(&app, &mut vcx), "");
            vcx.simulate_keystrokes("escape");
            assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);
        }

        /// The machine is still wanted in another window, so the question is
        /// asked there instead of being cancelled for both.
        #[gpui::test]
        fn a_machines_question_goes_to_the_window_left_for_it(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (_, workspace) = workspace_on(cx, "shared-box");
            let (staying, staying_app) = consent_window(cx, Some(workspace));
            for how in ["moves on", "closes"] {
                let (window, app) = consent_window(cx, None);
                connect(&app, "shared-box", cx);
                let attempt = attempt_asks("shared-box", password("shared-box"));
                pump_until_drawn(window, &app, cx);
                assert!(!sheet_drawn(staying, &staying_app, cx), "{how}");

                match how {
                    "moves on" => app.update(cx, |app, cx| {
                        app.connect = None;
                        cx.notify();
                    }),
                    _ => {
                        drop(app);
                        close(window, cx);
                    }
                }
                cx.run_until_parked();
                pump_until_drawn(staying, &staying_app, cx);
                let mut vcx = VisualTestContext::from_window(staying, cx);
                vcx.simulate_input("alpha");
                submit(&mut vcx);
                assert_eq!(
                    answer(attempt, how),
                    AuthResponse::Secret("alpha".into()),
                    "{how}"
                );
            }
        }

        /// A question that is waiting for its turn has nothing on screen to go
        /// with its window, and goes all the same.
        #[gpui::test]
        fn a_question_in_line_ends_with_the_only_window_for_it(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (first, first_app) = consent_window(cx, None);
            connect(&first_app, "busy-box", cx);
            let busy = attempt_asks("busy-box", password("busy-box"));
            pump_until_drawn(first, &first_app, cx);
            for how in ["moves on", "closes"] {
                let (window, app) = consent_window(cx, None);
                connect(&app, "patient-box", cx);
                let patient = attempt_asks("patient-box", password("patient-box"));
                pump_until_parked("patient-box", cx);

                match how {
                    "moves on" => app.update(cx, |app, _| app.connect = None),
                    _ => {
                        drop(app);
                        close(window, cx);
                    }
                }
                cx.update(pump_auth_sheets);
                assert_eq!(answer(patient, how), AuthResponse::Cancelled, "{how}");
            }
            assert!(sheet_drawn(first, &first_app, cx));
            VisualTestContext::from_window(first, cx).simulate_keystrokes("escape");
            assert_eq!(answer(busy, "closed"), AuthResponse::Cancelled);
        }

        /// A machine can be asking in two windows at once. Its turn lasts until
        /// both have been answered.
        #[gpui::test]
        fn a_machines_turn_lasts_as_long_as_any_of_its_sheets(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (_, workspace) = workspace_on(cx, "busy-box");
            let (first, first_app) = consent_window(cx, Some(workspace));
            let reconnect = attempt_asks("busy-box", password("busy-box"));
            pump_until_drawn(first, &first_app, cx);
            let (second, second_app) = consent_window(cx, None);
            connect(&second_app, "busy-box", cx);
            let connecting = attempt_asks("busy-box", password("busy-box"));
            pump_until_drawn(second, &second_app, cx);

            let (window, app) = consent_window(cx, None);
            connect(&app, "patient-box", cx);
            let patient = attempt_asks("patient-box", password("patient-box"));
            pump_until_parked("patient-box", cx);

            VisualTestContext::from_window(first, cx).simulate_keystrokes("escape");
            assert_eq!(answer(reconnect, "closed"), AuthResponse::Cancelled);
            cx.update(pump_auth_sheets);
            cx.run_until_parked();
            assert!(sheet_drawn(second, &second_app, cx));
            assert!(!sheet_drawn(window, &app, cx), "the other one is still up");

            VisualTestContext::from_window(second, cx).simulate_keystrokes("escape");
            assert_eq!(answer(connecting, "closed"), AuthResponse::Cancelled);
            pump_until_drawn(window, &app, cx);
            VisualTestContext::from_window(window, cx).simulate_keystrokes("escape");
            assert_eq!(answer(patient, "closed"), AuthResponse::Cancelled);
        }

        /// One machine at a time, also while the one with the sheet has
        /// another question behind it.
        #[gpui::test]
        fn a_second_question_does_not_give_the_machines_turn_away(cx: &mut TestAppContext) {
            consent_app(cx, false);
            let (first, first_app) = consent_window(cx, None);
            let (second, second_app) = consent_window(cx, None);
            connect(&first_app, "busy-box", cx);
            connect(&second_app, "patient-box", cx);
            let once = attempt_asks("busy-box", password("busy-box"));
            pump_until_drawn(first, &first_app, cx);
            let asked = [once, attempt_asks("busy-box", password("busy-box"))];
            let patient = attempt_asks("patient-box", password("patient-box"));

            pump_until_parked("busy-box", cx);
            pump_until_parked("patient-box", cx);
            cx.update(pump_auth_sheets);
            cx.run_until_parked();
            assert!(!sheet_drawn(second, &second_app, cx));

            VisualTestContext::from_window(first, cx).simulate_keystrokes("escape");
            pump_until_drawn(second, &second_app, cx);
            assert!(!sheet_drawn(first, &first_app, cx));
            VisualTestContext::from_window(second, cx).simulate_keystrokes("escape");
            assert_eq!(answer(patient, "closed"), AuthResponse::Cancelled);
            pump_until_drawn(first, &first_app, cx);
            VisualTestContext::from_window(first, cx).simulate_keystrokes("escape");
            for attempt in asked {
                assert_eq!(answer(attempt, "closed"), AuthResponse::Cancelled);
            }
        }
    }
}

/// A window on another machine can also hold SSH tabs that were dialled from
/// this computer. Their panes are this computer's, and so are the numbers they
/// go by: the machine may well have a pane of the same number.
#[cfg(all(test, unix))]
mod ssh_tabs_in_a_remote_window_tests {
    use super::*;
    use crate::daemon::protocol::{AuthResponse, ClientMsg};
    use crate::daemon::transport::Stream;
    use crate::terminal::view::{quiet_test_pane, quiet_test_ssh_pane};
    use crate::ui::app::test_window::harness;
    use crate::ui::app::unplaced_pane_gpui_tests::FakeDaemon;
    use crate::ui::pane::{Pane, PaneSlot};
    use crate::ui::ssh_prompt::test_questions::{
        AskingPane, password, sheet_on_screen, ssh_tab, submit,
    };
    use gpui::{Entity, TestAppContext, VisualContext as _, VisualTestContext};

    /// The numbers of the SSH tabs' panes, and of others the machine has too.
    const IN_FRONT: u64 = 7;
    const BEHIND: u64 = 9;
    const THE_MACHINES: u64 = 8;

    struct MixedWindow {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        target: RemoteTarget,
        workspace: WorkspaceId,
        ssh: AskingPane,
        _behind: AskingPane,
        /// The far end of the pane the window has on the machine.
        machines: Stream,
    }

    impl MixedWindow {
        /// A tab on the machine, an SSH tab and, in front of them, another one
        /// whose connection is asking for a password.
        fn asking(cx: &mut TestAppContext) -> Self {
            let (app, mut vcx) = harness(cx);
            let target = RemoteTarget::LocalStdio {
                program: "tty7-server".into(),
                args: Vec::new(),
            };
            let mut entry = crate::core::session::WindowView::on_remote(RemoteRef::new(
                target.clone(),
                WorkspaceId::new(),
            ));
            entry.open = true;
            let workspace = entry.id;
            let handle = vcx.window_handle();
            let weak = app.downgrade();
            let machines = app.update_in(&mut vcx, |app, window, cx| {
                WorkspaceStore::install_for_test(
                    cx,
                    crate::core::session::WindowViews {
                        views: vec![entry],
                        active: None,
                    },
                );
                crate::ui::windows::WindowRegistry::init(cx);
                crate::ui::windows::WindowRegistry::register(cx, workspace, handle, weak);
                app.workspace = workspace;
                let (view, stream) = quiet_test_pane(THE_MACHINES, window, cx);
                let on = pane_workspace_for(cx, workspace);
                assert!(on.is_some(), "the window is on a machine");
                view.update(cx, |view, _| view.set_workspace(on));
                app.tabs
                    .push(crate::ui::app::Tab::new(Pane::leaf(PaneSlot::Ready(view))));
                stream
            });
            let _behind = ssh_tab(BEHIND, &app, &mut vcx);
            let mut ssh = ssh_tab(IN_FRONT, &app, &mut vcx);
            app.update_in(&mut vcx, |app, window, cx| app.activate(2, window, cx));
            ssh.ask(1, password("build-box"), &app, &mut vcx);
            let mut window = Self {
                app,
                vcx,
                target,
                workspace,
                ssh,
                _behind,
                machines,
            };
            window.still_asks();
            window
        }

        fn still_asks(&mut self) {
            assert_eq!(
                sheet_on_screen(&self.app, &mut self.vcx),
                Some(self.ssh.view.entity_id())
            );
        }

        /// The password typed now goes to the connection that asked for it.
        fn answers_where_it_was_asked(&mut self) {
            self.still_asks();
            self.vcx.simulate_input("hunter2");
            submit(&mut self.vcx);
            assert_eq!(
                self.ssh.answer(),
                Some((1, AuthResponse::Secret("hunter2".into())))
            );
        }
    }

    /// Whether the window let go of the pane at the far end of `stream`: said
    /// so, or, on a machine too busy for that, hung up.
    fn was_let_go(stream: &mut Stream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        loop {
            match ClientMsg::read(stream) {
                Ok(ClientMsg::Detach) => return true,
                Ok(_) => {}
                Err(e) => {
                    use std::io::ErrorKind::{TimedOut, WouldBlock};
                    return !matches!(e.kind(), TimedOut | WouldBlock);
                }
            }
        }
    }

    /// Asking the machine for the SSH tab's number would put the machine's
    /// pane of that number in the tab, and take the password there.
    #[gpui::test]
    fn an_ssh_tab_keeps_its_connection_when_the_windows_machine_comes_back(
        cx: &mut TestAppContext,
    ) {
        let machine = FakeDaemon::running(&[IN_FRONT, BEHIND, THE_MACHINES]);
        let mut window = MixedWindow::asking(cx);
        let target = window.target.clone();
        let link = tests::fake_connected(&target.connection_key());
        window
            .vcx
            .update(|_, cx| finish_attempt(cx, target.host_id(), &target, Ok((link, Vec::new()))));

        let deadline = Instant::now() + Duration::from_secs(5);
        while !machine.attached().contains(&THE_MACHINES) {
            assert!(
                Instant::now() < deadline,
                "the machine's own pane is asked back, not {:?}",
                machine.attached()
            );
            // Panes behind the one on screen wait on this clock.
            window.vcx.executor().advance_clock(FRONT_WAVE_POLL);
            window.vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        window.vcx.run_until_parked();
        assert_eq!(machine.attached(), [THE_MACHINES]);

        window.answers_where_it_was_asked();
        assert_eq!(machine.answered(), [0_u64; 0]);
    }

    #[gpui::test]
    fn an_ssh_tab_outlasts_another_client_taking_the_workspace(cx: &mut TestAppContext) {
        let mut window = MixedWindow::asking(cx);
        let workspace = window.workspace;
        window
            .vcx
            .update(|_, cx| yield_workspace(cx, workspace, "other".into()));
        assert!(was_let_go(&mut window.machines));
        window.answers_where_it_was_asked();
    }

    #[gpui::test]
    fn an_ssh_tab_outlasts_disconnecting_from_the_windows_machine(cx: &mut TestAppContext) {
        let mut window = MixedWindow::asking(cx);
        let host = window.target.host_id();
        window.vcx.update(|_, cx| RemoteLinks::disconnect(cx, host));
        assert!(was_let_go(&mut window.machines));
        window.answers_where_it_was_asked();
    }

    /// In a window on this computer the SSH tabs are part of what another
    /// client takes over.
    #[gpui::test]
    fn a_window_on_this_computer_lets_go_of_its_ssh_tabs_too(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let handle = vcx.window_handle();
        let weak = app.downgrade();
        let mut streams = app.update_in(&mut vcx, |app, window, cx| {
            WorkspaceStore::install_for_test(cx, crate::core::session::WindowViews::default());
            crate::ui::windows::WindowRegistry::init(cx);
            crate::ui::windows::WindowRegistry::register(cx, app.workspace, handle, weak);
            let panes = [
                quiet_test_pane(1, window, cx),
                quiet_test_ssh_pane(2, window, cx),
            ];
            panes.map(|(view, stream)| {
                app.tabs
                    .push(crate::ui::app::Tab::new(Pane::leaf(PaneSlot::Ready(view))));
                stream
            })
        });
        let workspace = app.read_with(&vcx, |app, _| app.workspace);
        vcx.update(|_, cx| release_panes(cx, workspace));
        assert_eq!(streams.each_mut().map(was_let_go), [true, true]);
    }
}
