use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable as _, IntoElement, ParentElement as _,
    Styled as _, Subscription, Window, div, prelude::*, px, rems,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::core::keychain::{CredentialStore as _, OsCredentialStore};
use crate::daemon::protocol::{AuthPromptKind, AuthResponse, SshPhase};
use crate::terminal::view::TerminalView;
use crate::ui::own_window;

use super::app::Tty7App;
use super::dialog::{self, Tone};
use super::i18n::{L10nKey, t, t_fmt};
use super::right_panel::{META, META_MONO, TEXT};

/// The sheet's width, and the width of the banners stacked above it, so the
/// column reads as one.
const SHEET_W: f32 = 440.;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KiRow {
    pub text: String,
    pub echo: bool,
}

/// The connection a prompt belongs to, which is also the key the keychain
/// files its password under. A password prompt names its own user and host,
/// but nothing on the wire carries the port and a keyboard-interactive prompt
/// names none of the three — so whoever raises the sheet has to supply what it
/// knows about the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PromptEndpoint {
    pub user: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PromptModel {
    Password {
        user: String,
        host: String,
        port: u16,
        rejected: bool,
    },
    KeyPassphrase {
        key_path: String,
        comment: String,
        rejected: bool,
    },
    KeyboardInteractive {
        name: String,
        instructions: String,
        prompts: Vec<KiRow>,
        /// `None` when nothing told the sheet which connection is asking — a
        /// route the GUI could not resolve to an SSH hop. Without it there is
        /// no keychain entry to name, so a rejected stored password can only
        /// be re-typed, not forgotten.
        endpoint: Option<PromptEndpoint>,
        stored_rejected: bool,
    },
    HostKeyUnknown {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
        /// Set when the host is already on file under some other algorithm, so
        /// the sheet can say why a known host is offering an unseen key.
        previously_known_as: Option<String>,
    },
    HostKeyChanged {
        host: String,
        port: u16,
        algorithm: String,
        fingerprint: String,
        old_fingerprint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeychainWrite {
    None,
    SetPassword {
        user: String,
        host: String,
        port: u16,
        secret: String,
    },
    DeletePassword {
        user: String,
        host: String,
        port: u16,
    },
    SetKeyPassphrase {
        key_path: String,
        secret: String,
    },
    DeleteKeyPassphrase {
        key_path: String,
    },
}

impl PromptModel {
    pub(crate) fn from_prompt(
        kind: AuthPromptKind,
        endpoint: Option<PromptEndpoint>,
        auto_supplied_password: bool,
    ) -> Option<PromptModel> {
        let port = endpoint.as_ref().map(|e| e.port).unwrap_or(22);
        Some(match kind {
            AuthPromptKind::Password { user, host } => PromptModel::Password {
                user,
                host,
                port,
                rejected: auto_supplied_password,
            },
            AuthPromptKind::KeyPassphrase {
                key_path,
                comment,
                rejected,
            } => PromptModel::KeyPassphrase {
                key_path,
                comment,
                rejected,
            },
            AuthPromptKind::KeyboardInteractive {
                name,
                instructions,
                prompts,
                stored_rejected,
            } => PromptModel::KeyboardInteractive {
                name,
                instructions,
                prompts: prompts
                    .into_iter()
                    .map(|p| KiRow {
                        text: p.text,
                        echo: p.echo,
                    })
                    .collect(),
                endpoint,
                stored_rejected,
            },
            AuthPromptKind::HostKeyUnknown {
                host,
                port,
                algorithm,
                fingerprint_sha256,
                previously_known_as,
            } => PromptModel::HostKeyUnknown {
                host,
                port,
                algorithm,
                fingerprint: fingerprint_sha256,
                previously_known_as,
            },
            AuthPromptKind::HostKeyChanged {
                host,
                port,
                algorithm,
                fingerprint_sha256,
                old_fingerprint_sha256,
            } => PromptModel::HostKeyChanged {
                host,
                port,
                algorithm,
                fingerprint: fingerprint_sha256,
                old_fingerprint: old_fingerprint_sha256,
            },
            AuthPromptKind::Banner { .. } => return None,
        })
    }

    fn input_count(&self) -> usize {
        match self {
            PromptModel::Password { .. } | PromptModel::KeyPassphrase { .. } => 1,
            PromptModel::KeyboardInteractive { prompts, .. } => prompts.len(),
            PromptModel::HostKeyUnknown { .. } => 0,
            PromptModel::HostKeyChanged { .. } => 1,
        }
    }
}

pub(crate) fn password_submit(
    user: &str,
    host: &str,
    port: u16,
    secret: String,
    remember: bool,
    rejected: bool,
) -> (AuthResponse, KeychainWrite) {
    let write = if remember {
        KeychainWrite::SetPassword {
            user: user.to_string(),
            host: host.to_string(),
            port,
            secret: secret.clone(),
        }
    } else if rejected {
        KeychainWrite::DeletePassword {
            user: user.to_string(),
            host: host.to_string(),
            port,
        }
    } else {
        KeychainWrite::None
    };
    (AuthResponse::Secret(secret), write)
}

pub(crate) fn passphrase_submit(
    key_path: &str,
    secret: String,
    remember: bool,
    rejected: bool,
) -> (AuthResponse, KeychainWrite) {
    let write = if remember {
        KeychainWrite::SetKeyPassphrase {
            key_path: key_path.to_string(),
            secret: secret.clone(),
        }
    } else if rejected {
        // The stored passphrase is the reason this sheet is up, and the user
        // has just declined to save the replacement. Leaving the old one
        // behind would hand the same dead secret to the next connection.
        KeychainWrite::DeleteKeyPassphrase {
            key_path: key_path.to_string(),
        }
    } else {
        KeychainWrite::None
    };
    (AuthResponse::Secret(secret), write)
}

/// Keyboard-interactive answers are never saved — one of them is as likely to
/// be a one-time code as a password — so this side only ever *forgets*: the
/// stored password the daemon says the server just turned down.
pub(crate) fn ki_submit(
    endpoint: Option<&PromptEndpoint>,
    answers: Vec<String>,
    stored_rejected: bool,
) -> (AuthResponse, KeychainWrite) {
    let write = match endpoint.filter(|_| stored_rejected) {
        Some(e) => KeychainWrite::DeletePassword {
            user: e.user.clone(),
            host: e.host.clone(),
            port: e.port,
        },
        None => KeychainWrite::None,
    };
    (AuthResponse::Secrets(answers), write)
}

pub(crate) fn host_key_unknown_decision(trust: bool) -> AuthResponse {
    AuthResponse::HostKeyDecision {
        accept: trust,
        remember: trust,
    }
}

pub(crate) fn changed_confirmed(typed: &str) -> bool {
    typed.trim().eq_ignore_ascii_case("yes")
}

pub(crate) fn host_key_changed_decision(typed: &str) -> AuthResponse {
    if changed_confirmed(typed) {
        AuthResponse::HostKeyDecision {
            accept: true,
            remember: true,
        }
    } else {
        AuthResponse::HostKeyDecision {
            accept: false,
            remember: false,
        }
    }
}

/// A pane's question that is not on screen, because its pane is not the one in
/// front. It keeps the fields it is typed into, so what was half typed for one
/// question can only ever be sent as the answer to that one.
struct WaitingQuestion {
    pane: Entity<TerminalView>,
    request_id: u64,
    model: PromptModel,
    inputs: Vec<Entity<InputState>>,
    remember: bool,
    _subs: Vec<Subscription>,
}

/// How long the rest of a password may still be on its way after the sheet it
/// was being typed into went away by itself.
const STILL_TYPING: Duration = Duration::from_secs(3);

/// The sheet on screen, and the panes' questions behind it.
pub(crate) struct SshPromptState {
    pane: Option<Entity<TerminalView>>,
    request_id: u64,
    model: Option<PromptModel>,
    banners: Vec<String>,
    inputs: Vec<Entity<InputState>>,
    remember: bool,
    phase: Option<SshPhase>,
    routed: Option<crate::ui::remote_connect::PendingAuth>,
    routed_host: Option<tty7_core::host::HostId>,
    waiting: Vec<WaitingQuestion>,
    /// When a sheet last went away under someone typing in it.
    cut_short: Option<Instant>,
    /// What had the keyboard when a machine's sheet came up.
    came_from: Option<FocusHandle>,
    focus_handle: FocusHandle,
    _subs: Vec<Subscription>,
}

impl SshPromptState {
    pub(crate) fn new(cx: &mut Context<Tty7App>) -> Self {
        Self {
            pane: None,
            request_id: 0,
            model: None,
            banners: Vec::new(),
            inputs: Vec::new(),
            remember: false,
            phase: None,
            routed: None,
            routed_host: None,
            waiting: Vec::new(),
            cut_short: None,
            came_from: None,
            focus_handle: cx.focus_handle(),
            _subs: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.pane = None;
        self.request_id = 0;
        self.model = None;
        self.inputs.clear();
        self.remember = false;
        self._subs.clear();
        if let Some(pending) = self.routed.take() {
            pending.answer(AuthResponse::Cancelled);
        }
    }

    /// Take a pane's sheet off the screen with everything typed into it.
    fn set_aside(&mut self) {
        let (Some(pane), Some(model)) = (self.pane.take(), self.model.take()) else {
            return;
        };
        let question = WaitingQuestion {
            pane,
            request_id: self.request_id,
            model,
            inputs: std::mem::take(&mut self.inputs),
            remember: self.remember,
            _subs: std::mem::take(&mut self._subs),
        };
        // Ahead of anything its pane has asked since.
        self.waiting.insert(0, question);
        self.clear();
    }

    fn put_up(&mut self, question: WaitingQuestion) {
        self.pane = Some(question.pane);
        self.request_id = question.request_id;
        self.model = Some(question.model);
        self.inputs = question.inputs;
        self.remember = question.remember;
        self._subs = question._subs;
    }

    /// `pane` has asked something that is not on screen.
    pub(crate) fn is_waiting(&self, pane: &Entity<TerminalView>) -> bool {
        self.waiting.iter().any(|q| &q.pane == pane)
    }
}

impl Tty7App {
    pub(crate) fn on_auth_prompt_ready(
        &mut self,
        view: Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (endpoint, auto_supplied, phase, asked) = {
            let term = &view.read(cx).terminal;
            let endpoint = term.ssh_endpoint().map(|(host, port)| PromptEndpoint {
                user: term.ssh_user().unwrap_or_default(),
                host,
                port,
            });
            (
                endpoint,
                term.auto_supplied_password(),
                term.ssh_phase(),
                std::iter::from_fn(|| term.take_auth_prompt()).collect::<Vec<_>>(),
            )
        };

        if phase.is_some() {
            self.ssh_prompt.phase = phase;
        }
        for (request_id, kind) in asked {
            if let AuthPromptKind::Banner { text } = kind {
                self.push_ssh_banner(text, cx);
                continue;
            }
            let Some(model) = PromptModel::from_prompt(kind, endpoint.clone(), auto_supplied)
            else {
                continue;
            };
            let (inputs, subs) = build_inputs(&model, window, cx);
            self.ssh_prompt.waiting.push(WaitingQuestion {
                pane: view.clone(),
                request_id,
                model,
                inputs,
                remember: false,
                _subs: subs,
            });
        }
        self.sync_ssh_sheet(window, cx);
        cx.notify();
    }

    /// Bring the sheet into line with what is on screen now. A pane's question
    /// is shown while its pane is the one in front, kept while it is not, and
    /// answered with a cancel once the pane or its session is gone.
    ///
    /// Run on every frame rather than from each way a pane can close, a tab or
    /// a split can change and a workspace can be left: there are many, and the
    /// one that was missed held the sheet for good.
    pub(crate) fn sync_ssh_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ssh_prompt.model.is_none() && self.ssh_prompt.waiting.is_empty() {
            return;
        }
        let had_keyboard = self.ssh_sheet_has_keyboard(window, cx);
        self.settle_ssh_sheet(had_keyboard, window, cx);
    }

    /// `had_keyboard` is about the sheet that was up before this, which may be
    /// gone already.
    fn settle_ssh_sheet(
        &mut self,
        had_keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open: Vec<_> = self.tabs.iter().flat_map(|t| t.pane.terminals()).collect();
        let over = |pane: &Entity<TerminalView>, cx: &App| {
            !open.contains(pane) || pane.read(cx).terminal.child_exited()
        };
        self.ssh_prompt.waiting.retain(|q| {
            let over = over(&q.pane, cx);
            if over {
                cancel_question(&q.pane, q.request_id, cx);
            }
            !over
        });

        let front = self.pane_in_front(window, cx);
        if let Some(pane) = self.ssh_prompt.pane.clone() {
            if over(&pane, cx) {
                self.note_cut_short(had_keyboard, cx);
                self.respond_active(AuthResponse::Cancelled, cx);
                self.ssh_prompt.clear();
            } else if front.as_ref() != Some(&pane) {
                self.ssh_prompt.set_aside();
            }
        } else if let Some(host) = self.machine_with_the_sheet()
            && !self.answers_for(host, window, cx)
        {
            self.note_cut_short(had_keyboard, cx);
            self.hand_on_machines_question(cx);
        }

        // A prompt is drawn over the sheet, and has the keyboard.
        if crate::ui::prompt::is_open_in(window, cx) {
            return;
        }
        if self.ssh_prompt.model.is_none()
            && let Some(front) = &front
            && let Some(ix) = self
                .ssh_prompt
                .waiting
                .iter()
                .position(|q| &q.pane == front)
        {
            let question = self.ssh_prompt.waiting.remove(ix);
            self.ssh_prompt.put_up(question);
            // The keyboard is about to leave the pane, and the pane is what
            // the sheet goes by.
            self.remember_focused_leaf(front.entity_id());
            if had_keyboard || !typing_in_a_field(window, cx) {
                self.focus_ssh_sheet(window, cx);
            }
        }
        match &self.ssh_prompt.pane {
            None if self.ssh_prompt.model.is_none() && had_keyboard => {
                self.leave_ssh_sheet(window, cx)
            }
            // Back in the pane, by a click or by its tab coming to the front:
            // what is typed next is the answer.
            Some(pane) if pane.read(cx).focus_handle.is_focused(window) => {
                self.focus_ssh_sheet(window, cx)
            }
            _ => {}
        }
    }

    /// The last sheet is gone, and what had the keyboard before it has it
    /// again: the switcher, say, if it is still open under it.
    fn leave_ssh_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let came_from = self.ssh_prompt.came_from.take();
        let under = self.switcher.is_some() || self.search.is_some();
        match came_from.filter(|_| under || self.worktree_prompt.is_some()) {
            Some(field) => window.focus(&field, cx),
            None => self.focus_active(window, cx),
        }
    }

    /// The machine whose own question, not a pane's, has this window's sheet.
    pub(crate) fn machine_with_the_sheet(&self) -> Option<tty7_core::host::HostId> {
        self.ssh_prompt.routed.as_ref().map(|pending| pending.host)
    }

    fn hand_on_machines_question(&mut self, cx: &mut App) {
        if let Some(host) = self.ssh_prompt.routed_host.take() {
            crate::ui::remote_workspace::release_auth_sheet(host, cx);
        }
        if let Some(pending) = self.ssh_prompt.routed.take() {
            crate::ui::remote_workspace::hand_on_question(pending, cx);
        }
        self.ssh_prompt.clear();
    }

    /// The window is going, and the questions it has up or waiting with it.
    pub(crate) fn cancel_ssh_questions(&mut self, cx: &mut App) {
        if let Some(pane) = &self.ssh_prompt.pane {
            cancel_question(pane, self.ssh_prompt.request_id, cx);
        }
        self.hand_on_machines_question(cx);
        for question in self.ssh_prompt.waiting.drain(..) {
            cancel_question(&question.pane, question.request_id, cx);
        }
    }

    pub(crate) fn raise_routed_auth(
        &mut self,
        pending: crate::ui::remote_connect::PendingAuth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::ui::remote_workspace::SheetOutcome {
        use crate::ui::remote_workspace::SheetOutcome;
        self.sync_ssh_sheet(window, cx);
        if self.ssh_prompt.model.is_some() || crate::ui::prompt::is_open_in(window, cx) {
            return SheetOutcome::GiveBack(pending);
        }
        let Some(model) = PromptModel::from_prompt(
            pending.prompt.clone(),
            pending.endpoint.clone(),
            pending.auto_supplied_password,
        ) else {
            if let AuthPromptKind::Banner { text } = &pending.prompt {
                self.push_ssh_banner(text.clone(), cx);
            }
            pending.answer(AuthResponse::Cancelled);
            return SheetOutcome::Lost;
        };
        let (inputs, subs) = build_inputs(&model, window, cx);
        self.ssh_prompt.model = Some(model);
        self.ssh_prompt.inputs = inputs;
        self.ssh_prompt.remember = false;
        self.ssh_prompt._subs = subs;
        self.ssh_prompt.routed_host = Some(pending.host);
        self.ssh_prompt.routed = Some(pending);
        self.ssh_prompt.came_from = window.focused(cx);
        self.focus_ssh_sheet(window, cx);
        cx.notify();
        SheetOutcome::Raised
    }

    /// Call with the sheet still up, when it is about to go without the user
    /// having answered it.
    fn note_cut_short(&mut self, had_keyboard: bool, cx: &App) {
        let mut inputs = self.ssh_prompt.inputs.iter();
        if had_keyboard && inputs.any(|input| !input.read(cx).value().is_empty()) {
            self.ssh_prompt.cut_short = Some(cx.background_executor().now());
        }
    }

    /// Put the keyboard on the sheet just raised: its first field, or the
    /// card itself when it has none. The unknown-host sheet has no field, and
    /// focusing only fields left it with nothing — Escape never reached the
    /// card and every keystroke went to the terminal behind it.
    ///
    /// It is the card as well just after a sheet went away while it was being
    /// typed into. The rest of that password is still coming, and must not go
    /// into this one's field, let alone to its machine; on the card it does
    /// nothing. That holds for every sheet that comes up in the time.
    pub(crate) fn focus_ssh_sheet(&self, window: &mut Window, cx: &mut App) {
        let now = cx.background_executor().now();
        let cut_short = self.ssh_prompt.cut_short;
        let still_typing = cut_short.is_some_and(|at| now.duration_since(at) < STILL_TYPING);
        match self.ssh_prompt.inputs.first().filter(|_| !still_typing) {
            Some(first) => first.update(cx, |s, cx| s.focus(window, cx)),
            None => window.focus(&self.ssh_prompt.focus_handle, cx),
        }
    }

    /// A sheet is on screen, and a prompt raised now would cover it. A pane's
    /// question whose pane is not in front is not on screen.
    pub(crate) fn ssh_sheet_is_drawn(&self, window: &Window, cx: &App) -> bool {
        self.ssh_prompt.model.is_some()
            && match &self.ssh_prompt.pane {
                Some(pane) => self.pane_in_front(window, cx).as_ref() == Some(pane),
                None => true,
            }
    }

    pub(crate) fn ssh_sheet_has_keyboard(&self, window: &Window, cx: &App) -> bool {
        self.ssh_prompt.model.is_some()
            && (self.ssh_prompt.focus_handle.contains_focused(window, cx)
                || self
                    .ssh_prompt
                    .inputs
                    .iter()
                    .any(|input| input.focus_handle(cx).is_focused(window)))
    }

    /// Hand the keyboard from a pane's sheet to its pane, for a move between
    /// panes to start from. It goes back to the sheet if the move goes nowhere.
    pub(crate) fn step_out_of_ssh_sheet(&self, window: &mut Window, cx: &mut App) {
        if let Some(pane) = &self.ssh_prompt.pane
            && self.ssh_sheet_has_keyboard(window, cx)
        {
            let handle = pane.read(cx).focus_handle.clone();
            window.focus(&handle, cx);
        }
    }

    /// The routed sheet on screen belongs to an attempt that has stopped
    /// waiting for it.
    pub(crate) fn routed_auth_abandoned(&self) -> bool {
        self.ssh_prompt
            .routed
            .as_ref()
            .is_some_and(|pending| pending.is_abandoned())
    }

    /// Take down a routed sheet nobody is waiting on any more, and move on to
    /// whatever else is asking. Answering it would have sent the secret into a
    /// channel with no one on the other end, and closed it only to show the
    /// next dead one queued behind it.
    pub(crate) fn retract_abandoned_routed_auth(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.routed_auth_abandoned() {
            return;
        }
        self.note_cut_short(self.ssh_sheet_has_keyboard(window, cx), cx);
        self.dismiss_and_advance(window, cx);
    }

    pub(crate) fn submit_ssh_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = self.ssh_prompt.model.clone() else {
            return;
        };
        let remember = self.ssh_prompt.remember;
        let values: Vec<String> = self
            .ssh_prompt
            .inputs
            .iter()
            .map(|i| i.read(cx).value().to_string())
            .collect();

        // A changed host key is the one prompt where submitting the wrong thing
        // is indistinguishable from aborting: the decision it sends for
        // anything but "yes" is byte-for-byte what Abort sends, and the sheet
        // closed either way. So Enter on a half-typed answer looked like the
        // app had swallowed the connection. Leave the sheet up instead; the
        // rejection stays available on Abort, where the user meant it.
        if let PromptModel::HostKeyChanged { .. } = &model {
            if !changed_confirmed(values.first().map(String::as_str).unwrap_or_default()) {
                return;
            }
        }

        let (response, write) = match &model {
            PromptModel::Password {
                user,
                host,
                port,
                rejected,
            } => {
                let secret = values.first().cloned().unwrap_or_default();
                password_submit(user, host, *port, secret, remember, *rejected)
            }
            PromptModel::KeyPassphrase {
                key_path, rejected, ..
            } => {
                let secret = values.first().cloned().unwrap_or_default();
                passphrase_submit(key_path, secret, remember, *rejected)
            }
            PromptModel::KeyboardInteractive {
                endpoint,
                stored_rejected,
                ..
            } => ki_submit(endpoint.as_ref(), values, *stored_rejected),
            PromptModel::HostKeyUnknown { .. } => {
                (host_key_unknown_decision(true), KeychainWrite::None)
            }
            PromptModel::HostKeyChanged { .. } => {
                let typed = values.first().cloned().unwrap_or_default();
                (host_key_changed_decision(&typed), KeychainWrite::None)
            }
        };

        self.apply_keychain_write(write);
        self.respond_active(response, cx);
        self.dismiss_and_advance(window, cx);
    }

    pub(crate) fn cancel_ssh_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(model) = self.ssh_prompt.model.clone() else {
            return;
        };
        let response = match model {
            PromptModel::HostKeyUnknown { .. } => host_key_unknown_decision(false),
            PromptModel::HostKeyChanged { .. } => AuthResponse::HostKeyDecision {
                accept: false,
                remember: false,
            },
            _ => AuthResponse::Cancelled,
        };
        self.respond_active(response, cx);
        self.dismiss_and_advance(window, cx);
    }

    pub(crate) fn trust_ssh_host_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.respond_active(host_key_unknown_decision(true), cx);
        self.dismiss_and_advance(window, cx);
    }

    pub(crate) fn toggle_ssh_remember(&mut self, cx: &mut Context<Self>) {
        self.ssh_prompt.remember = !self.ssh_prompt.remember;
        cx.notify();
    }

    /// Shows a login banner, unless it is up already: the same one comes with
    /// every reconnect.
    pub(crate) fn push_ssh_banner(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.ssh_prompt.banners.contains(&text) {
            self.ssh_prompt.banners.push(text);
            cx.notify();
        }
    }

    pub(crate) fn push_ssh_connect_error(&mut self, reason: String, cx: &mut Context<Self>) {
        self.ssh_prompt.banners.push(reason);
        cx.notify();
    }

    pub(crate) fn dismiss_ssh_banner(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.ssh_prompt.banners.len() {
            self.ssh_prompt.banners.remove(ix);
            cx.notify();
        }
    }

    fn respond_active(&mut self, response: AuthResponse, cx: &Context<Self>) {
        if let Some(pending) = self.ssh_prompt.routed.take() {
            pending.answer(response);
            return;
        }
        if let (Some(pane), id) = (&self.ssh_prompt.pane, self.ssh_prompt.request_id) {
            pane.read(cx).terminal.respond_auth(id, response);
        }
    }

    fn dismiss_and_advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Every other overlay hands focus back on the way out; this one left it
        // on an element that was no longer there, and `submit_ssh_prompt` comes
        // through here too — so after a successful login, with the pane
        // connected and waiting, the next keystroke went nowhere until the user
        // clicked.
        let had_keyboard = self.ssh_sheet_has_keyboard(window, cx);
        if let Some(host) = self.ssh_prompt.routed_host.take() {
            crate::ui::remote_workspace::release_auth_sheet(host, cx);
        }
        self.ssh_prompt.clear();
        self.settle_ssh_sheet(had_keyboard, window, cx);
        cx.notify();
    }

    fn apply_keychain_write(&self, write: KeychainWrite) {
        let store = OsCredentialStore;
        match write {
            KeychainWrite::None => {}
            KeychainWrite::SetPassword {
                user,
                host,
                port,
                secret,
            } => {
                if let Err(e) = store.set_password(&user, &host, port, &secret) {
                    log::warn!("could not save password to keychain: {e}");
                }
            }
            KeychainWrite::DeletePassword { user, host, port } => {
                // The other three arms say when the keychain refuses them. A
                // delete that keeps failing leaves the rejected password in
                // place, so the same wrong secret is offered next connect and
                // nothing anywhere records why.
                if let Err(e) = store.delete_password(&user, &host, port) {
                    log::warn!("could not forget password in keychain: {e}");
                }
            }
            KeychainWrite::SetKeyPassphrase { key_path, secret } => {
                let path = crate::core::ssh_profile::expand_tilde(&key_path);
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let account = crate::core::keychain::key_account_from_contents(&bytes);
                        if let Err(e) = store.set_key_passphrase(&account, &secret) {
                            log::warn!("could not save key passphrase to keychain: {e}");
                        }
                    }
                    Err(e) => log::warn!("not remembering passphrase; cannot read {path}: {e}"),
                }
            }
            KeychainWrite::DeleteKeyPassphrase { key_path } => {
                // Keyed by the key file's contents, exactly as the set arm
                // above is — the keychain account for a passphrase is a hash
                // of the file, not its path. A delete that keeps failing
                // leaves the rejected passphrase in place, and the key stays
                // locked out on every later connection with nothing anywhere
                // recording why.
                let path = crate::core::ssh_profile::expand_tilde(&key_path);
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let account = crate::core::keychain::key_account_from_contents(&bytes);
                        if let Err(e) = store.delete_key_passphrase(&account) {
                            log::warn!("could not forget key passphrase in keychain: {e}");
                        }
                    }
                    Err(e) => log::warn!("not forgetting passphrase; cannot read {path}: {e}"),
                }
            }
        }
    }

    pub(crate) fn render_ssh_prompt_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let drawn = self.ssh_sheet_is_drawn(window, cx);
        if !drawn && self.ssh_prompt.banners.is_empty() {
            return None;
        }

        let mut stack = v_flex().gap(px(8.)).items_center();

        for (ix, banner) in self.ssh_prompt.banners.iter().enumerate() {
            stack = stack.child(self.render_ssh_banner(ix, banner, cx));
        }

        if let Some(model) = self.ssh_prompt.model.as_ref().filter(|_| drawn) {
            stack = stack.child(self.render_ssh_sheet(model, cx));
        }

        Some(
            div()
                .absolute()
                .inset_0()
                // This is the one modal that must not be dismissed by a stray
                // click — a mis-aimed click would abandon an authentication
                // attempt mid-handshake. It gets the scrim, so it reads as
                // modal, and Escape stays the only way out.
                .bg(crate::ui::presets::scrim_fill(cx))
                .flex()
                .flex_col()
                .items_center()
                .justify_start()
                // Window-level now, so the old 48px — measured from the top of
                // the terminal area — would ride up under the title bar. The
                // same drop the switcher, the palette and the worktree prompt
                // take.
                .pt(px(crate::ui::switcher::CARD_TOP))
                .child(stack)
                .into_any_element(),
        )
    }

    fn render_ssh_banner(&self, ix: usize, text: &str, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .occlude()
            .w(px(SHEET_W))
            .items_center()
            .gap(px(10.))
            .min_h(px(dialog::HEADER_H))
            .pl(px(dialog::INSET))
            .pr(px(10.))
            .py(px(6.))
            .map(|panel| crate::ui::theme::floating_surface(panel, cx))
            .rounded(px(dialog::CARD_RADIUS))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(rems(TEXT))
                    .child(text.to_string()),
            )
            .child(dialog::button(
                ("ssh-banner-dismiss", ix),
                t(L10nKey::Dismiss),
                Tone::Secondary,
                true,
                dialog::popover_rungs(cx),
                cx,
                cx.listener(move |this, _, _w, cx| this.dismiss_ssh_banner(ix, cx)),
            ))
            .into_any_element()
    }

    fn render_ssh_sheet(&self, model: &PromptModel, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (danger, muted, fg) = (theme.danger, theme.muted_foreground, theme.foreground);
        let rungs = dialog::popover_rungs(cx);
        let (title, danger_sheet) = match model {
            PromptModel::Password { user, host, .. } => (
                t_fmt(
                    L10nKey::SshPromptPasswordFor,
                    &[("user", user), ("host", host)],
                ),
                false,
            ),
            PromptModel::KeyPassphrase { key_path, .. } => (
                t_fmt(L10nKey::SshPromptPassphraseFor, &[("key_path", key_path)]),
                false,
            ),
            PromptModel::KeyboardInteractive { name, .. } => {
                let label = if name.is_empty() {
                    t(L10nKey::SshPromptTwoFactor).to_string()
                } else {
                    name.clone()
                };
                (label, false)
            }
            PromptModel::HostKeyUnknown { host, .. } => (
                t_fmt(L10nKey::SshPromptUnknownHost, &[("host", host)]),
                false,
            ),
            PromptModel::HostKeyChanged { .. } => {
                (t(L10nKey::SshPromptHostKeyChanged).to_string(), true)
            }
        };

        // One line of the sheet's prose: caption size, in the ink it is told.
        let line =
            |text: String, ink: gpui::Hsla| div().text_size(rems(META)).text_color(ink).child(text);
        // A host line or a fingerprint, set in mono inside the detail well.
        // The theme's mono family, not the CSS keyword: gpui resolves
        // `"monospace"` as a family name, finds none, and falls back to the
        // UI face — the fingerprint was being checked in proportional type.
        let mono_family = cx.theme().mono_font_family.clone();
        let mono = |text: String, ink: gpui::Hsla| {
            div()
                .text_size(rems(META_MONO))
                .font_family(mono_family.clone())
                .text_color(ink)
                .child(text)
        };

        let card = dialog::card("ssh-prompt-card", title.clone(), SHEET_W, cx)
            .track_focus(&self.ssh_prompt.focus_handle)
            .key_context("SshPrompt")
            // The changed-key sheet is the one card allowed a coloured edge:
            // it is what a man-in-the-middle looks like.
            .when(danger_sheet, |panel| panel.border_color(danger))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                // No Enter here on purpose. The unknown-host sheet takes focus
                // the moment it appears, so an Enter already on its way to the
                // terminal would trust and remember a key nobody has looked
                // at. Trust stays a click, as OpenSSH keeps it a typed "yes".
                if ev.keystroke.key == "escape" {
                    this.cancel_ssh_prompt(window, cx);
                }
            }))
            .child(dialog::header(
                div()
                    .when(danger_sheet, |d| d.text_color(danger))
                    .child(title),
                cx,
            ));

        let (body, footer) = match model {
            PromptModel::Password { rejected, .. } => {
                let body = dialog::body()
                    .when(*rejected, |c| {
                        c.child(line(t(L10nKey::StoredPasswordRejected).to_string(), danger))
                    })
                    .child(self.render_ssh_input(0, cx))
                    .child(self.render_ssh_remember(cx));
                (
                    body,
                    self.render_ssh_actions(t(L10nKey::SshPromptConnect), cx),
                )
            }
            PromptModel::KeyPassphrase {
                comment, rejected, ..
            } => {
                let body = dialog::body()
                    .when(*rejected, |c| {
                        c.child(line(
                            t(L10nKey::StoredPassphraseRejected).to_string(),
                            danger,
                        ))
                    })
                    .when(!comment.is_empty(), |c| {
                        c.child(line(comment.clone(), muted))
                    })
                    .child(self.render_ssh_input(0, cx))
                    .child(self.render_ssh_remember(cx));
                (
                    body,
                    self.render_ssh_actions(t(L10nKey::SshPromptUnlock), cx),
                )
            }
            PromptModel::KeyboardInteractive {
                instructions,
                prompts,
                stored_rejected,
                ..
            } => {
                let mut body = dialog::body()
                    .when(*stored_rejected, |c| {
                        c.child(line(t(L10nKey::StoredPasswordRejected).to_string(), danger))
                    })
                    .when(!instructions.is_empty(), |c| {
                        c.child(line(instructions.clone(), fg))
                    });
                // Each prompt is the name of the field under it.
                for (i, row) in prompts.iter().enumerate() {
                    body = body.child(
                        v_flex()
                            .gap(px(6.))
                            .child(dialog::label(row.text.clone(), cx))
                            .child(self.render_ssh_input(i, cx)),
                    );
                }
                (
                    body,
                    self.render_ssh_actions(t(L10nKey::SshPromptSubmit), cx),
                )
            }
            PromptModel::HostKeyUnknown {
                algorithm,
                fingerprint,
                port,
                host,
                previously_known_as,
            } => {
                let body = dialog::body()
                    .child(
                        dialog::well(cx)
                            .child(mono(format!("{host}:{port}  {algorithm}"), muted))
                            .child(mono(fingerprint.clone(), fg)),
                    )
                    // A host that already has an entry under another algorithm
                    // is the ordinary way a server grows an ed25519 key beside
                    // its old ssh-rsa one. Saying so is the difference between
                    // "who is this?" and "this is the host you know, with a
                    // second key".
                    .when_some(previously_known_as.as_ref(), |c, previous| {
                        c.child(line(
                            t_fmt(
                                L10nKey::SshPromptHostKeyNewAlgorithm,
                                &[("previous_algorithm", previous), ("algorithm", algorithm)],
                            ),
                            muted,
                        ))
                    });
                let footer = dialog::footer(cx)
                    .child(dialog::button(
                        "ssh-hk-abort",
                        t(L10nKey::Abort),
                        Tone::Secondary,
                        true,
                        rungs,
                        cx,
                        cx.listener(|this, _, window, cx| this.cancel_ssh_prompt(window, cx)),
                    ))
                    .child(dialog::button(
                        "ssh-hk-trust",
                        t(L10nKey::Trust),
                        Tone::Primary,
                        true,
                        rungs,
                        cx,
                        cx.listener(|this, _, window, cx| this.trust_ssh_host_key(window, cx)),
                    ))
                    .into_any_element();
                (body, footer)
            }
            PromptModel::HostKeyChanged {
                algorithm,
                fingerprint,
                old_fingerprint,
                port,
                host,
            } => {
                // Override without "yes" typed used to send the *rejection* —
                // the same bytes Abort sends — and close the sheet, so the
                // button read as a way through and behaved as a way out. It is
                // dead until the word is there, which is what the line above
                // the field has been claiming all along.
                let typed = self
                    .ssh_prompt
                    .inputs
                    .first()
                    .map(|i| i.read(cx).value().to_string())
                    .unwrap_or_default();
                let can_override = changed_confirmed(&typed);
                let body = dialog::body()
                    .child(line(
                        t(L10nKey::SshPromptHostKeyChangedBody).to_string(),
                        danger,
                    ))
                    .child(
                        dialog::well(cx)
                            .child(mono(format!("{host}:{port}  {algorithm}"), muted))
                            .child(mono(
                                t_fmt(L10nKey::SshPromptNewKey, &[("fingerprint", &fingerprint)]),
                                fg,
                            ))
                            .child(mono(
                                t_fmt(
                                    L10nKey::SshPromptOldKey,
                                    &[("old_fingerprint", &old_fingerprint)],
                                ),
                                muted,
                            )),
                    )
                    .child(
                        v_flex()
                            .gap(px(6.))
                            .child(line(t(L10nKey::HostKeyOverrideMessage).to_string(), fg))
                            .child(self.render_ssh_input(0, cx))
                            // Only once they have typed something: an empty
                            // field is not a mistake to be corrected, it is
                            // where everyone starts.
                            .when(!typed.trim().is_empty() && !can_override, |c| {
                                c.child(line(
                                    t(L10nKey::SshPromptTypeYesToOverride).to_string(),
                                    muted,
                                ))
                            }),
                    );
                // Abort stays the emphasized one and also sits where the eye
                // lands last: a changed host key is the one prompt where the
                // safe answer wants both.
                //
                // Override is the app's one `danger` button, and it is the
                // site that earns it: the sheet is what a man-in-the-middle
                // looks like, and this was the only control in the product
                // that could act on that with no colour on it at all. It is
                // inert until the word is typed, so it stays faint until armed
                // and then goes red — the emphasis arrives exactly when the
                // button does.
                let footer = dialog::footer(cx)
                    .child(dialog::button(
                        "ssh-hkc-override",
                        t(L10nKey::Override),
                        Tone::Danger,
                        can_override,
                        rungs,
                        cx,
                        cx.listener(|this, _, window, cx| this.submit_ssh_prompt(window, cx)),
                    ))
                    .child(dialog::button(
                        "ssh-hkc-abort",
                        t(L10nKey::Abort),
                        Tone::Primary,
                        true,
                        rungs,
                        cx,
                        cx.listener(|this, _, window, cx| this.cancel_ssh_prompt(window, cx)),
                    ))
                    .into_any_element();
                (body, footer)
            }
        };

        card.child(body).child(footer).into_any_element()
    }

    fn render_ssh_input(&self, ix: usize, cx: &App) -> AnyElement {
        match self.ssh_prompt.inputs.get(ix) {
            Some(state) => dialog::field(Input::new(state), cx).into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn render_ssh_remember(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .child(
                Checkbox::new("ssh-remember")
                    .label(t(L10nKey::RememberKeychain))
                    .small()
                    .checked(self.ssh_prompt.remember)
                    .on_click(cx.listener(|this, _, _w, cx| this.toggle_ssh_remember(cx))),
            )
            .into_any_element()
    }

    /// The action sits on the right, backing out on its left.
    ///
    /// `ui::confirm_answers` settled that arrangement for every native alert
    /// the app raises; a sheet the app draws itself has no reason to mirror it.
    fn render_ssh_actions(&self, submit_label: &str, cx: &mut Context<Self>) -> AnyElement {
        let rungs = dialog::popover_rungs(cx);
        dialog::footer(cx)
            .child(dialog::button(
                "ssh-cancel",
                t(L10nKey::Cancel),
                Tone::Secondary,
                true,
                rungs,
                cx,
                cx.listener(|this, _, window, cx| this.cancel_ssh_prompt(window, cx)),
            ))
            .child(dialog::button(
                "ssh-submit",
                submit_label.to_string(),
                Tone::Primary,
                true,
                rungs,
                cx,
                cx.listener(|this, _, window, cx| this.submit_ssh_prompt(window, cx)),
            ))
            .into_any_element()
    }
}

fn build_inputs(
    model: &PromptModel,
    window: &mut Window,
    cx: &mut Context<Tty7App>,
) -> (Vec<Entity<InputState>>, Vec<Subscription>) {
    let count = model.input_count();
    let inputs: Vec<_> = (0..count)
        .map(|i| {
            let masked = match model {
                PromptModel::Password { .. } | PromptModel::KeyPassphrase { .. } => true,
                PromptModel::KeyboardInteractive { prompts, .. } => {
                    prompts.get(i).map(|p| !p.echo).unwrap_or(true)
                }
                PromptModel::HostKeyUnknown { .. } | PromptModel::HostKeyChanged { .. } => false,
            };
            cx.new(|cx| InputState::new(window, cx).masked(masked))
        })
        .collect();
    let subs = inputs
        .iter()
        .map(|input| {
            own_window::subscribe(
                input,
                cx,
                |this, input, ev: &InputEvent, window, cx| match ev {
                    // Submitting sends the sheet on screen, which has to be the
                    // one this was typed into.
                    InputEvent::PressEnter { .. } if this.ssh_prompt.inputs.contains(input) => {
                        this.submit_ssh_prompt(window, cx)
                    }
                    // The changed-host sheet enables Override off the typed
                    // text, so the flag has to be recomputed between keystrokes
                    // rather than at whatever repaint happened to come along.
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            )
        })
        .collect();
    (inputs, subs)
}

/// Someone is typing in a file, a commit message or a tab's name, say. A pane
/// asking beside it shows its sheet, and gets the keyboard when that is over.
fn typing_in_a_field(window: &mut Window, cx: &mut App) -> bool {
    window
        .focused_input(cx)
        .is_some_and(|field| field.focus_handle(cx).is_focused(window))
}

fn cancel_question(pane: &Entity<TerminalView>, request_id: u64, cx: &App) {
    let terminal = &pane.read(cx).terminal;
    terminal.respond_auth(request_id, AuthResponse::Cancelled);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> PromptEndpoint {
        PromptEndpoint {
            user: "deploy".into(),
            host: "10.0.0.5".into(),
            port: 2222,
        }
    }

    #[test]
    fn password_prompt_carries_port_from_endpoint_and_marks_rejection() {
        let m = PromptModel::from_prompt(
            AuthPromptKind::Password {
                user: "deploy".into(),
                host: "10.0.0.5".into(),
            },
            Some(endpoint()),
            true,
        )
        .unwrap();
        assert_eq!(
            m,
            PromptModel::Password {
                user: "deploy".into(),
                host: "10.0.0.5".into(),
                port: 2222,
                rejected: true,
            }
        );
    }

    #[test]
    fn banner_is_not_a_blocking_model() {
        assert!(
            PromptModel::from_prompt(AuthPromptKind::Banner { text: "hi".into() }, None, false)
                .is_none()
        );
    }

    #[test]
    fn fr_a6_remember_overwrites() {
        let (resp, write) = password_submit("u", "h", 22, "new".into(), true, true);
        assert!(matches!(resp, AuthResponse::Secret(_)));
        assert_eq!(
            write,
            KeychainWrite::SetPassword {
                user: "u".into(),
                host: "h".into(),
                port: 22,
                secret: "new".into(),
            }
        );
    }

    #[test]
    fn fr_a6_rejected_without_remember_deletes_stale_entry() {
        let (_resp, write) = password_submit("u", "h", 22, "new".into(), false, true);
        assert_eq!(
            write,
            KeychainWrite::DeletePassword {
                user: "u".into(),
                host: "h".into(),
                port: 22,
            }
        );
    }

    #[test]
    fn non_rejection_without_remember_never_touches_keychain() {
        let (_resp, write) = password_submit("u", "h", 22, "pw".into(), false, false);
        assert_eq!(write, KeychainWrite::None);
    }

    #[test]
    fn passphrase_remember_stores_by_key_path() {
        let (_resp, write) = passphrase_submit("/home/u/.ssh/id_ed25519", "pp".into(), true, false);
        assert_eq!(
            write,
            KeychainWrite::SetKeyPassphrase {
                key_path: "/home/u/.ssh/id_ed25519".into(),
                secret: "pp".into(),
            }
        );
        let (_r, w) = passphrase_submit("/k", "pp".into(), false, false);
        assert_eq!(w, KeychainWrite::None);
    }

    /// The passphrase side of `fr_a6_rejected_without_remember_deletes_stale_entry`
    /// above. It matters more here than it does for a password: a key
    /// passphrase the daemon cannot use is not one wrong login, it is a key
    /// that never opens again, and before this the sheet had no way at all to
    /// let go of one.
    #[test]
    fn passphrase_rejected_without_remember_deletes_stale_entry() {
        let (resp, write) = passphrase_submit("~/.ssh/id_ed25519", "right".into(), false, true);
        assert!(matches!(resp, AuthResponse::Secret(_)));
        assert_eq!(
            write,
            KeychainWrite::DeleteKeyPassphrase {
                key_path: "~/.ssh/id_ed25519".into(),
            }
        );

        // Remembering still wins: the new secret replaces the old one, so
        // there is nothing left to delete.
        let (_r, w) = passphrase_submit("~/.ssh/id_ed25519", "right".into(), true, true);
        assert_eq!(
            w,
            KeychainWrite::SetKeyPassphrase {
                key_path: "~/.ssh/id_ed25519".into(),
                secret: "right".into(),
            }
        );
    }

    #[test]
    fn ki_submit_bundles_all_answers() {
        let (resp, write) = ki_submit(Some(&endpoint()), vec!["a".into(), "b".into()], false);
        assert_eq!(resp, AuthResponse::Secrets(vec!["a".into(), "b".into()]));
        assert_eq!(write, KeychainWrite::None);
    }

    /// Keyboard-interactive has no "remember" of its own — an answer may well
    /// be a one-time code — so the only keychain move it makes is letting go
    /// of the stored password the server just turned down. Without it that
    /// password was replayed into every later connection, and the prompt the
    /// user answered here never became the one the next attempt sent.
    #[test]
    fn ki_answer_forgets_the_stored_password_the_server_rejected() {
        let (resp, write) = ki_submit(Some(&endpoint()), vec!["typed".into()], true);
        assert_eq!(resp, AuthResponse::Secrets(vec!["typed".into()]));
        assert_eq!(
            write,
            KeychainWrite::DeletePassword {
                user: "deploy".into(),
                host: "10.0.0.5".into(),
                port: 2222,
            }
        );

        // A prompt nobody could tie to an endpoint has no entry to name, so it
        // must not guess one — deleting the wrong account is worse than
        // leaving the right one in place.
        let (_r, w) = ki_submit(None, vec!["typed".into()], true);
        assert_eq!(w, KeychainWrite::None);
    }

    /// The port has to come from the connection, not from the default: a
    /// prompt for `:2222` that files its keychain entry under `:22` writes a
    /// secret nothing ever reads back.
    #[test]
    fn keyboard_interactive_carries_the_endpoint_and_the_rejection_through() {
        let m = PromptModel::from_prompt(
            AuthPromptKind::KeyboardInteractive {
                name: "2FA".into(),
                instructions: "code please".into(),
                prompts: vec![],
                stored_rejected: true,
            },
            Some(endpoint()),
            false,
        )
        .unwrap();
        assert_eq!(
            m,
            PromptModel::KeyboardInteractive {
                name: "2FA".into(),
                instructions: "code please".into(),
                prompts: vec![],
                endpoint: Some(endpoint()),
                stored_rejected: true,
            }
        );
    }

    #[test]
    fn passphrase_prompt_carries_the_daemons_rejection() {
        let m = PromptModel::from_prompt(
            AuthPromptKind::KeyPassphrase {
                key_path: "~/.ssh/id_ed25519".into(),
                comment: String::new(),
                rejected: true,
            },
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            m,
            PromptModel::KeyPassphrase {
                key_path: "~/.ssh/id_ed25519".into(),
                comment: String::new(),
                rejected: true,
            }
        );
    }

    #[test]
    fn unknown_host_trust_accepts_and_remembers_abort_rejects() {
        assert_eq!(
            host_key_unknown_decision(true),
            AuthResponse::HostKeyDecision {
                accept: true,
                remember: true
            }
        );
        assert_eq!(
            host_key_unknown_decision(false),
            AuthResponse::HostKeyDecision {
                accept: false,
                remember: false
            }
        );
    }

    #[test]
    fn changed_host_never_auto_accepts() {
        assert!(changed_confirmed("yes"));
        assert!(changed_confirmed("  YES "));
        assert!(!changed_confirmed(""));
        assert!(!changed_confirmed("y"));
        assert!(!changed_confirmed("no"));
        assert_eq!(
            host_key_changed_decision(""),
            AuthResponse::HostKeyDecision {
                accept: false,
                remember: false
            }
        );
        assert_eq!(
            host_key_changed_decision("yes"),
            AuthResponse::HostKeyDecision {
                accept: true,
                remember: true
            }
        );
    }

    /// `changed_confirmed` is also what enables the Override button, so the
    /// button and the decision can never disagree about what "yes" means — the
    /// bug was a button that offered a way through and sent the rejection.
    #[test]
    fn override_is_enabled_by_exactly_what_accepts() {
        for typed in ["", " ", "y", "no", "yesss"] {
            assert!(
                !changed_confirmed(typed),
                "{typed:?} must leave Override disabled"
            );
            assert_eq!(
                host_key_changed_decision(typed),
                AuthResponse::HostKeyDecision {
                    accept: false,
                    remember: false
                }
            );
        }
        for typed in ["yes", "YES", " yes "] {
            assert!(changed_confirmed(typed), "{typed:?} must enable Override");
        }
    }

    /// The host is known, just not by this algorithm — the mild confirmation,
    /// carrying the algorithm it *is* known by, and never the danger sheet.
    #[test]
    fn a_new_algorithm_raises_the_unknown_host_sheet_not_the_changed_one() {
        let m = PromptModel::from_prompt(
            AuthPromptKind::HostKeyUnknown {
                host: "example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:new".into(),
                previously_known_as: Some("ssh-rsa".into()),
            },
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            m,
            PromptModel::HostKeyUnknown {
                host: "example.com".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint: "SHA256:new".into(),
                previously_known_as: Some("ssh-rsa".into()),
            }
        );
        assert_eq!(m.input_count(), 0);
    }
}

#[cfg(test)]
mod focus_tests {
    use super::*;
    use crate::core::config::Config;
    use crate::core::session::Session;
    use gpui::{TestAppContext, VisualTestContext, WindowHandle};

    fn harness(cx: &mut TestAppContext) -> (WindowHandle<Tty7App>, VisualTestContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_component::init(cx);
            cx.set_global(Config::default());
        });
        let window = cx.add_window(|window, cx| {
            Tty7App::with_session(None, Some(Session::default()), window, cx)
        });
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.background_executor.run_until_parked();
        let vcx = VisualTestContext::from_window(window.into(), cx);
        (window, vcx)
    }

    fn host_key_sheet() -> PromptModel {
        PromptModel::HostKeyUnknown {
            host: "example".into(),
            port: 22,
            algorithm: "ssh-ed25519".into(),
            fingerprint: "SHA256:zzz".into(),
            previously_known_as: None,
        }
    }

    /// #820. A routed sheet whose attempt has stopped waiting is taken down
    /// rather than left for the user to type a password into nothing — and a
    /// sheet somebody is still waiting on is left exactly where it is.
    #[gpui::test]
    fn an_abandoned_routed_sheet_is_taken_down(cx: &mut TestAppContext) {
        let (window, _vcx) = harness(cx);
        let host = tty7_core::host::HostId(0x820);
        let prompt = AuthPromptKind::Password {
            user: "me".into(),
            host: "example".into(),
        };
        let (pending, _rx, asker) = crate::ui::remote_connect::PendingAuth::for_test(host, prompt);

        window
            .update(cx, |app, window, cx| {
                // Host-key model for the same reason as the test below: no
                // `InputState` in this harness.
                app.ssh_prompt.model = Some(host_key_sheet());
                app.ssh_prompt.routed_host = Some(host);
                app.ssh_prompt.routed = Some(pending);
                app.retract_abandoned_routed_auth(window, cx);
                assert!(
                    app.ssh_prompt.model.is_some(),
                    "somebody is still waiting on this one"
                );
            })
            .unwrap();

        drop(asker);
        window
            .update(cx, |app, window, cx| {
                assert!(app.routed_auth_abandoned());
                app.retract_abandoned_routed_auth(window, cx);
                assert!(
                    app.ssh_prompt.model.is_none(),
                    "an answer to this sheet would go nowhere, so it is gone"
                );
                assert!(app.ssh_prompt.routed.is_none());
            })
            .unwrap();
    }

    /// The sheet takes focus into an input it owns, and dismissing it drops
    /// that input. Every other overlay in the app hands focus back on the way
    /// out; this one left it on a handle whose element had stopped rendering.
    /// `submit_ssh_prompt` shares the path, so the same thing happened after a
    /// *successful* login, where the pane is alive and waiting — and the next
    /// keystroke went nowhere until the user clicked.
    #[gpui::test]
    fn dismissing_the_last_prompt_hands_focus_back(cx: &mut TestAppContext) {
        let (window, _vcx) = harness(cx);

        let pane_focus = window
            .update(cx, |app, window, cx| {
                // The host-key sheet is the one model with no text fields, so
                // it stands in for a raised sheet without needing an
                // `InputState` — which this harness cannot build, its window
                // root being the app rather than gpui-component's `Root`.
                app.ssh_prompt.model = Some(PromptModel::HostKeyUnknown {
                    host: "example".into(),
                    port: 22,
                    algorithm: "ssh-ed25519".into(),
                    fingerprint: "SHA256:zzz".into(),
                    previously_known_as: None,
                });
                window.focus(&app.ssh_prompt.focus_handle, cx);
                // A headless harness has no live pane, so `focus_active`
                // falls through to the home screen's handle. Which target it
                // picks is not what is under test — that it picks one is.
                app.home_focus.clone()
            })
            .expect("the app window stays open");
        cx.background_executor.run_until_parked();

        // Sanity: the sheet holds focus while it is up.
        assert!(
            !window
                .update(cx, |_, window, _| pane_focus.is_focused(window))
                .unwrap(),
            "the sheet should hold focus while it is up"
        );

        window
            .update(cx, |app, window, cx| app.cancel_ssh_prompt(window, cx))
            .expect("the app window stays open");
        cx.background_executor.run_until_parked();

        assert!(
            window
                .update(cx, |_, window, _| pane_focus.is_focused(window))
                .unwrap(),
            "dismissing the last prompt must hand focus back to the app"
        );
    }

    /// Raise the unknown-host sheet the way a routed connect does, and hand
    /// back the channel its answer goes down.
    fn raise_unknown_host(
        window: WindowHandle<Tty7App>,
        cx: &mut TestAppContext,
    ) -> (std::sync::mpsc::Receiver<AuthResponse>, std::sync::Arc<()>) {
        let prompt = AuthPromptKind::HostKeyUnknown {
            host: "example".into(),
            port: 22,
            algorithm: "ssh-ed25519".into(),
            fingerprint_sha256: "SHA256:zzz".into(),
            previously_known_as: None,
        };
        let (pending, rx, asker) =
            crate::ui::remote_connect::PendingAuth::for_test(tty7_core::host::HostId(7), prompt);
        window
            .update(cx, |app, window, cx| {
                app.raise_routed_auth(pending, window, cx);
            })
            .unwrap();
        cx.background_executor.run_until_parked();
        (rx, asker)
    }

    /// The unknown-host sheet has no field, and focus only ever went to a
    /// field, so the card never had the keyboard: Escape did nothing and
    /// keystrokes landed in the terminal behind the scrim.
    #[gpui::test]
    fn the_unknown_host_sheet_takes_focus_and_escape_aborts(cx: &mut TestAppContext) {
        let (window, mut vcx) = harness(cx);
        let (rx, _asker) = raise_unknown_host(window, cx);

        assert!(
            window
                .update(cx, |app, window, _| app
                    .ssh_prompt
                    .focus_handle
                    .is_focused(window))
                .unwrap(),
            "the card must hold focus when it has no field to give it to"
        );

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(
            rx.try_recv().ok(),
            Some(host_key_unknown_decision(false)),
            "Escape on the unknown-host sheet is Abort"
        );
        window
            .update(cx, |app, _, _| assert!(app.ssh_prompt.model.is_none()))
            .unwrap();
    }

    /// The sheet grabs focus as it appears, so an Enter meant for the
    /// terminal can land on it. That must not trust and remember a key the
    /// user never looked at: Enter answers nothing and the sheet stays up,
    /// still holding focus.
    #[gpui::test]
    fn enter_on_the_unknown_host_sheet_answers_nothing(cx: &mut TestAppContext) {
        let (window, mut vcx) = harness(cx);
        let (rx, _asker) = raise_unknown_host(window, cx);

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(rx.try_recv().is_err(), "Enter must not answer this sheet");
        window
            .update(cx, |app, window, _| {
                assert!(app.ssh_prompt.model.is_some());
                assert!(app.ssh_prompt.focus_handle.is_focused(window));
            })
            .unwrap();
    }

    /// The changed-key sheet's primary is Abort and its Override waits for a
    /// typed "yes"; Enter reaching the card must answer neither.
    #[gpui::test]
    fn enter_on_the_changed_host_card_answers_nothing(cx: &mut TestAppContext) {
        let (window, mut vcx) = harness(cx);
        let prompt = AuthPromptKind::Password {
            user: "me".into(),
            host: "example".into(),
        };
        let (pending, rx, _asker) =
            crate::ui::remote_connect::PendingAuth::for_test(tty7_core::host::HostId(8), prompt);
        window
            .update(cx, |app, window, cx| {
                // Set directly: the real sheet carries an `InputState` this
                // harness cannot build. The card is what is under test.
                app.ssh_prompt.model = Some(PromptModel::HostKeyChanged {
                    host: "example".into(),
                    port: 22,
                    algorithm: "ssh-ed25519".into(),
                    fingerprint: "SHA256:new".into(),
                    old_fingerprint: "SHA256:old".into(),
                });
                app.ssh_prompt.routed = Some(pending);
                window.focus(&app.ssh_prompt.focus_handle, cx);
            })
            .unwrap();
        vcx.run_until_parked();

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(rx.try_recv().is_err(), "Enter must not answer this sheet");
        window
            .update(cx, |app, _, _| assert!(app.ssh_prompt.model.is_some()))
            .unwrap();
    }
}

/// Panes that ask, played from the daemon's end of the socket.
#[cfg(test)]
pub(crate) mod test_questions {
    use super::*;
    use crate::daemon::protocol::{ClientMsg, DaemonMsg};
    use crate::daemon::transport::Stream;
    use crate::terminal::view::quiet_test_ssh_pane;
    use crate::ui::pane::{Pane, PaneSlot};
    use gpui::VisualTestContext;
    use std::io::ErrorKind;
    use std::time::{Duration, Instant};

    pub(crate) struct AskingPane {
        pub view: Entity<TerminalView>,
        daemon: Stream,
    }

    pub(crate) fn password(host: &str) -> AuthPromptKind {
        AuthPromptKind::Password {
            user: "me".into(),
            host: host.into(),
        }
    }

    pub(crate) fn ssh_pane(
        pane_id: u64,
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> AskingPane {
        app.update_in(vcx, |_, window, cx| {
            let (view, daemon) = quiet_test_ssh_pane(pane_id, window, cx);
            AskingPane { view, daemon }
        })
    }

    /// A tab of its own for a pane that has not asked anything yet.
    pub(crate) fn ssh_tab(
        pane_id: u64,
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> AskingPane {
        let pane = ssh_pane(pane_id, app, vcx);
        app.update_in(vcx, |app, window, cx| {
            app.tabs
                .push(crate::ui::app::Tab::new(Pane::leaf(PaneSlot::Ready(
                    pane.view.clone(),
                ))));
            app.focus_active(window, cx);
            cx.notify();
        });
        vcx.run_until_parked();
        pane
    }

    impl AskingPane {
        /// The pane has a new link, and this is the daemon's end of it.
        pub(super) fn put_daemon(&mut self, daemon: Stream) {
            self.daemon = daemon;
        }

        pub(crate) fn tell(&mut self, msg: DaemonMsg) {
            msg.encode(&mut self.daemon).expect("the pane is attached");
        }

        /// The far end asks, and the window hears of it.
        pub(crate) fn ask(
            &mut self,
            request_id: u64,
            prompt: AuthPromptKind,
            app: &Entity<Tty7App>,
            vcx: &mut VisualTestContext,
        ) {
            self.tell(DaemonMsg::AuthPrompt { request_id, prompt });
            let view = self.view.clone();
            self.wait_until(vcx, "the question arrives", |v| {
                v.terminal.has_pending_auth()
            });
            app.update_in(vcx, |app, window, cx| {
                app.on_auth_prompt_ready(view, window, cx)
            });
            vcx.run_until_parked();
        }

        pub(crate) fn wait_until(
            &self,
            vcx: &mut VisualTestContext,
            what: &str,
            done: impl Fn(&TerminalView) -> bool,
        ) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.view.read_with(vcx, |v, _| done(v)) {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// The next answer the window sends, or `None` if none comes.
        pub(crate) fn answer(&mut self) -> Option<(u64, AuthResponse)> {
            self.answer_within(Duration::from_secs(5))
        }

        pub(crate) fn no_answer(&mut self) -> bool {
            self.answer_within(Duration::from_millis(150)).is_none()
        }

        fn answer_within(&mut self, limit: Duration) -> Option<(u64, AuthResponse)> {
            self.daemon.set_read_timeout(Some(limit)).unwrap();
            loop {
                match ClientMsg::read(&mut self.daemon) {
                    Ok(ClientMsg::AuthResponse {
                        request_id,
                        response,
                    }) => return Some((request_id, response)),
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        return None;
                    }
                    Err(e) => panic!("the window's end of the pane is gone: {e}"),
                }
            }
        }
    }

    /// The pane whose sheet is on screen, as opposed to merely held.
    pub(crate) fn sheet_on_screen(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
    ) -> Option<gpui::EntityId> {
        app.update_in(vcx, |app, window, cx| {
            let drawn = app.ssh_sheet_is_drawn(window, cx);
            app.ssh_prompt
                .pane
                .as_ref()
                .filter(|_| drawn)
                .map(|pane| pane.entity_id())
        })
    }

    /// Return in the field. Not as a keystroke: the test platform types the
    /// newline as well, which no real one does.
    pub(crate) fn submit(vcx: &mut VisualTestContext) {
        vcx.dispatch_action(gpui_component::input::Enter {
            secondary: false,
            shift: false,
        });
    }

    pub(crate) fn banners(app: &Entity<Tty7App>, cx: &mut gpui::TestAppContext) -> Vec<String> {
        app.read_with(cx, |app, _| app.ssh_prompt.banners.clone())
    }

    pub(crate) fn typed(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> String {
        app.read_with(vcx, |app, cx| {
            app.ssh_prompt
                .inputs
                .first()
                .map(|input| input.read(cx).value().to_string())
                .unwrap_or_default()
        })
    }
}

#[cfg(test)]
mod pane_sheet_tests {
    use super::test_questions::*;
    use super::*;
    use crate::core::actions::{CloseActiveTab, FocusNextPane, FocusPaneLeft, FocusPaneRight};
    use crate::daemon::protocol::DaemonMsg;
    use crate::ui::app::MainSelection;
    use crate::ui::app::test_window::harness;
    use crate::ui::pane::{Pane, PaneSlot};
    use gpui::{TestAppContext, VisualTestContext};
    use tty7_core::core::agent_session::AgentSessionId;

    fn secret(s: &str) -> AuthResponse {
        AuthResponse::Secret(s.into())
    }

    fn activate(index: usize, app: &Entity<Tty7App>, vcx: &mut VisualTestContext) {
        app.update_in(vcx, |app, window, cx| app.activate(index, window, cx));
        vcx.run_until_parked();
    }

    fn has_keyboard(pane: &AskingPane, vcx: &mut VisualTestContext) -> bool {
        let handle = pane.view.read_with(vcx, |v, _| v.focus_handle.clone());
        vcx.update(|window, _| handle.is_focused(window))
    }

    #[gpui::test]
    fn closing_the_asking_pane_cancels_its_question_and_frees_the_sheet(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut first = ssh_tab(1, &app, &mut vcx);
        let mut second = ssh_tab(2, &app, &mut vcx);

        first.ask(7, password("a"), &app, &mut vcx);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(first.view.entity_id())
        );

        app.update_in(&mut vcx, |app, window, cx| app.close_tab(0, window, cx));
        vcx.run_until_parked();
        assert_eq!(first.answer(), Some((7, AuthResponse::Cancelled)));
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(has_keyboard(&second, &mut vcx));

        second.ask(8, password("b"), &app, &mut vcx);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(second.view.entity_id())
        );
        vcx.simulate_input("beta");
        submit(&mut vcx);
        assert_eq!(second.answer(), Some((8, secret("beta"))));
    }

    /// The question that was already queued behind the closed one has nobody
    /// left to call it up but the window itself.
    #[gpui::test]
    fn closing_the_asking_pane_shows_the_question_behind_it(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut first = ssh_tab(1, &app, &mut vcx);
        let mut second = ssh_tab(2, &app, &mut vcx);
        first.ask(7, password("a"), &app, &mut vcx);
        second.ask(8, password("b"), &app, &mut vcx);

        app.update_in(&mut vcx, |app, window, cx| app.close_tab(0, window, cx));
        vcx.run_until_parked();
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(second.view.entity_id())
        );
        vcx.simulate_input("beta");
        assert_eq!(typed(&app, &mut vcx), "beta");
        assert!(second.no_answer(), "nobody has answered it yet");
    }

    #[gpui::test]
    fn a_background_tabs_question_waits_for_its_tab(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let front = ssh_tab(1, &app, &mut vcx);
        let mut back = ssh_tab(2, &app, &mut vcx);
        assert!(has_keyboard(&front, &mut vcx));

        back.ask(3, password("b"), &app, &mut vcx);
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(
            has_keyboard(&front, &mut vcx),
            "the pane being typed in keeps the keyboard"
        );
        app.read_with(&vcx, |app, cx| {
            assert_eq!(
                app.tab_ssh_dot(&app.tabs[1], cx),
                Some(0xF59E0B),
                "its tab says it is waiting"
            );
            assert_eq!(app.tab_ssh_dot(&app.tabs[0], cx), None);
        });

        activate(1, &app, &mut vcx);
        assert_eq!(sheet_on_screen(&app, &mut vcx), Some(back.view.entity_id()));
        vcx.simulate_input("beta");
        submit(&mut vcx);
        assert_eq!(back.answer(), Some((3, secret("beta"))));
        assert!(has_keyboard(&back, &mut vcx));
    }

    #[gpui::test]
    fn half_typed_text_stays_with_the_question_it_was_typed_for(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut first = ssh_tab(1, &app, &mut vcx);
        let mut second = ssh_tab(2, &app, &mut vcx);
        first.ask(1, password("a"), &app, &mut vcx);
        second.ask(2, password("b"), &app, &mut vcx);

        vcx.simulate_input("alp");
        activate(1, &app, &mut vcx);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(second.view.entity_id())
        );
        assert_eq!(typed(&app, &mut vcx), "");
        assert!(first.no_answer(), "looking away is not an answer");
        app.update(&mut vcx, |app, cx| {
            let field = app.ssh_prompt.waiting[0].inputs[0].clone();
            field.update(cx, |_, cx| {
                cx.emit(InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                })
            });
        });
        assert!(
            second.no_answer(),
            "Return in one question's field does not answer another"
        );

        vcx.simulate_input("beta");
        activate(0, &app, &mut vcx);
        assert_eq!(typed(&app, &mut vcx), "alp");
        vcx.simulate_input("ha");
        submit(&mut vcx);
        assert_eq!(first.answer(), Some((1, secret("alpha"))));
        assert!(second.no_answer());

        activate(1, &app, &mut vcx);
        assert_eq!(typed(&app, &mut vcx), "beta");
        submit(&mut vcx);
        assert_eq!(second.answer(), Some((2, secret("beta"))));
    }

    fn give_keyboard(pane: &AskingPane, vcx: &mut VisualTestContext) {
        let handle = pane.view.read_with(vcx, |v, _| v.focus_handle.clone());
        vcx.update(|window, cx| window.focus(&handle, cx));
        vcx.run_until_parked();
    }

    /// Two panes side by side in one tab, the right one with the keyboard.
    fn split(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> (AskingPane, AskingPane) {
        let left = ssh_tab(1, app, vcx);
        let right = ssh_pane(2, app, vcx);
        app.update_in(vcx, |app, _, cx| {
            let first = std::mem::replace(&mut app.tabs[0].pane, Pane::Empty);
            app.tabs[0].pane = Pane::split_node(
                gpui::Axis::Horizontal,
                0.5,
                first,
                Pane::leaf(PaneSlot::Ready(right.view.clone())),
            );
            cx.notify();
        });
        vcx.run_until_parked();
        give_keyboard(&right, vcx);
        (left, right)
    }

    #[gpui::test]
    fn the_sheet_follows_the_focus_between_the_panes_of_a_split(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let (left, mut right) = split(&app, &mut vcx);

        right.ask(5, password("b"), &app, &mut vcx);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(right.view.entity_id())
        );
        vcx.simulate_input("be");
        assert_eq!(typed(&app, &mut vcx), "be");

        give_keyboard(&left, &mut vcx);
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(has_keyboard(&left, &mut vcx));
        assert!(right.no_answer());

        give_keyboard(&right, &mut vcx);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(right.view.entity_id())
        );
        vcx.simulate_input("ta");
        submit(&mut vcx);
        assert_eq!(right.answer(), Some((5, secret("beta"))));
    }

    /// The keys that move between panes start from the pane with the keyboard,
    /// which its sheet has taken.
    #[gpui::test]
    fn the_pane_keys_work_from_a_panes_sheet(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let (left, mut right) = split(&app, &mut vcx);
        right.ask(5, password("b"), &app, &mut vcx);
        vcx.simulate_input("be");

        vcx.dispatch_action(FocusNextPane);
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(has_keyboard(&left, &mut vcx));

        vcx.dispatch_action(FocusNextPane);
        assert_eq!(typed(&app, &mut vcx), "be");
        vcx.dispatch_action(FocusPaneRight);
        assert_eq!(
            sheet_on_screen(&app, &mut vcx),
            Some(right.view.entity_id()),
            "there is nothing to the right of it to move to"
        );
        vcx.simulate_input("ta");
        assert_eq!(typed(&app, &mut vcx), "beta");

        vcx.dispatch_action(FocusPaneLeft);
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(has_keyboard(&left, &mut vcx));
        assert!(right.no_answer());
    }

    /// The pane that is asking is the one to close, though its sheet has the
    /// keyboard.
    #[gpui::test]
    fn the_close_key_closes_the_half_of_a_split_that_asks(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let (left, mut right) = split(&app, &mut vcx);
        right.ask(5, password("b"), &app, &mut vcx);

        vcx.dispatch_action(CloseActiveTab);
        assert_eq!(right.answer(), Some((5, AuthResponse::Cancelled)));
        assert!(has_keyboard(&left, &mut vcx));
        let left_open = app.read_with(&vcx, |app, _| app.tabs[0].pane.terminals());
        assert_eq!(left_open, std::slice::from_ref(&left.view));
    }

    /// A machine's own sheet belongs to the window, whichever tab is in front.
    #[gpui::test]
    fn a_machines_sheet_keeps_the_keyboard_as_the_tab_changes(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let _first = ssh_tab(1, &app, &mut vcx);
        let second = ssh_tab(2, &app, &mut vcx);
        let (pending, rx, _asker) = crate::ui::remote_connect::PendingAuth::for_test(
            tty7_core::host::HostId(7),
            password("a"),
        );
        app.update_in(&mut vcx, |app, window, cx| {
            app.raise_routed_auth(pending, window, cx);
        });
        vcx.run_until_parked();

        vcx.simulate_input("al");
        activate(1, &app, &mut vcx);
        vcx.simulate_input("pha");
        submit(&mut vcx);
        assert_eq!(rx.try_recv().ok(), Some(secret("alpha")));
        assert!(has_keyboard(&second, &mut vcx));
    }

    #[gpui::test]
    fn a_question_does_not_take_the_keyboard_from_a_field(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        app.update_in(&mut vcx, |app, window, cx| app.start_rename(0, window, cx));
        vcx.run_until_parked();

        pane.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("prod");
        assert_eq!(typed(&app, &mut vcx), "");
        submit(&mut vcx);
        assert!(pane.no_answer());
        app.read_with(&vcx, |app, _| {
            let name = app.tabs[0].name.as_deref();
            assert!(name.is_some_and(|name| name.ends_with("prod")), "{name:?}")
        });

        vcx.simulate_input("alpha");
        submit(&mut vcx);
        assert_eq!(pane.answer(), Some((1, secret("alpha"))));
    }

    #[gpui::test]
    fn a_pane_behind_something_else_in_its_place_is_not_in_front(cx: &mut TestAppContext) {
        type Step = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>);
        let covers: [(&str, Step, Step); 3] = [
            (
                "a file filling the tab",
                |app, window, cx| {
                    app.toggle_code_panel(window, cx);
                    app.toggle_document_fill(cx);
                },
                |app, window, cx| app.toggle_code_panel(window, cx),
            ),
            (
                "the settings page",
                |app, window, cx| app.open_settings_then(window, cx, |_, _, _| ()),
                |app, window, cx| app.close_settings(window, cx),
            ),
            (
                "an agent's session",
                |app, _, cx| {
                    app.main_selection = MainSelection::AgentSession(AgentSessionId::new());
                    cx.notify();
                },
                |app, window, cx| app.activate(0, window, cx),
            ),
        ];
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        pane.ask(1, password("a"), &app, &mut vcx);
        for (what, cover, uncover) in covers {
            let on_screen = Some(pane.view.entity_id());
            assert_eq!(sheet_on_screen(&app, &mut vcx), on_screen, "before {what}");
            app.update_in(&mut vcx, cover);
            vcx.run_until_parked();
            assert_eq!(sheet_on_screen(&app, &mut vcx), None, "behind {what}");
            app.update_in(&mut vcx, uncover);
            vcx.run_until_parked();
            assert_eq!(sheet_on_screen(&app, &mut vcx), on_screen, "after {what}");
        }
    }

    #[gpui::test]
    fn a_panes_sheet_steps_aside_for_the_switcher(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        pane.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("al");

        app.update_in(&mut vcx, |app, window, cx| app.open_switcher(window, cx));
        vcx.run_until_parked();
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        vcx.simulate_input("box");
        assert!(pane.no_answer());

        app.update_in(&mut vcx, |app, window, cx| app.close_switcher(window, cx));
        vcx.run_until_parked();
        vcx.simulate_input("pha");
        submit(&mut vcx);
        assert_eq!(pane.answer(), Some((1, secret("alpha"))));
    }

    #[gpui::test]
    fn leaving_the_workspace_cancels_its_questions(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut shown = ssh_tab(1, &app, &mut vcx);
        let mut waiting = ssh_tab(2, &app, &mut vcx);
        shown.ask(1, password("a"), &app, &mut vcx);
        waiting.ask(2, password("b"), &app, &mut vcx);

        app.update_in(&mut vcx, |app, window, cx| {
            app.adopt_workspace(
                crate::core::session::WorkspaceId::new(),
                Default::default(),
                window,
                cx,
            )
        });
        vcx.run_until_parked();
        assert_eq!(shown.answer(), Some((1, AuthResponse::Cancelled)));
        assert_eq!(waiting.answer(), Some((2, AuthResponse::Cancelled)));

        let mut next = ssh_tab(3, &app, &mut vcx);
        next.ask(9, password("c"), &app, &mut vcx);
        assert_eq!(sheet_on_screen(&app, &mut vcx), Some(next.view.entity_id()));
    }

    #[gpui::test]
    fn closing_the_window_cancels_its_questions(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut shown = ssh_tab(1, &app, &mut vcx);
        let mut waiting = ssh_tab(2, &app, &mut vcx);
        shown.ask(1, password("a"), &app, &mut vcx);
        waiting.ask(2, password("b"), &app, &mut vcx);

        drop(app);
        vcx.update(|window, _| window.remove_window());
        vcx.run_until_parked();
        assert_eq!(shown.answer(), Some((1, AuthResponse::Cancelled)));
        assert_eq!(waiting.answer(), Some((2, AuthResponse::Cancelled)));
    }

    /// A native SSH pane whose session ended stays on screen, offering to
    /// reconnect; the question it had up went with the session.
    #[gpui::test]
    fn a_question_ends_with_the_session_that_asked_it(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        pane.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("alp");

        pane.tell(DaemonMsg::Exited { code: None });
        pane.wait_until(&mut vcx, "the session ends", |v| v.terminal.child_exited());
        app.update_in(&mut vcx, |_, _, cx| cx.notify());
        vcx.run_until_parked();
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        assert!(has_keyboard(&pane, &mut vcx));
    }

    #[gpui::test]
    fn a_question_does_not_take_the_keyboard_from_a_prompt(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        vcx.update(|_, cx| crate::ui::prompt::install(cx));
        let mut pane = ssh_tab(1, &app, &mut vcx);
        let mut answer = vcx.update(|window, cx| {
            window.prompt(
                gpui::PromptLevel::Info,
                "Close it?",
                None,
                &crate::ui::confirm_answers("Close", "Cancel"),
                cx,
            )
        });
        vcx.run_until_parked();

        pane.ask(1, password("a"), &app, &mut vcx);
        assert_eq!(sheet_on_screen(&app, &mut vcx), None);
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(
            answer.try_recv(),
            Ok(Some(0)),
            "the prompt still had the keyboard"
        );
        assert_eq!(sheet_on_screen(&app, &mut vcx), Some(pane.view.entity_id()));
        vcx.simulate_input("alpha");
        assert_eq!(typed(&app, &mut vcx), "alpha");
    }

    /// A sheet can go away between two keystrokes of a password. What is still
    /// being typed is not for whoever asks next.
    #[gpui::test]
    fn the_rest_of_a_password_does_not_land_in_the_next_question(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        pane.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("alp");

        pane.tell(DaemonMsg::Exited { code: None });
        pane.wait_until(&mut vcx, "the session ends", |v| v.terminal.child_exited());
        let (pending, rx, _asker) = crate::ui::remote_connect::PendingAuth::for_test(
            tty7_core::host::HostId(7),
            password("elsewhere"),
        );
        app.update_in(&mut vcx, |app, window, cx| {
            app.raise_routed_auth(pending, window, cx);
        });
        vcx.run_until_parked();
        app.read_with(&vcx, |app, _| assert!(app.ssh_prompt.routed.is_some()));

        vcx.simulate_input("ha");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(typed(&app, &mut vcx), "");
        assert!(rx.try_recv().is_err(), "nobody answered this one");
    }

    /// The one that came up in its place may go the same way, with nothing
    /// typed into it. The password is still the first one's.
    #[gpui::test]
    fn the_rest_of_a_password_does_not_land_in_the_question_after_next(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut pane = ssh_tab(1, &app, &mut vcx);
        pane.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("al");
        pane.tell(DaemonMsg::Exited { code: None });
        pane.wait_until(&mut vcx, "the session ends", |v| v.terminal.child_exited());

        let ask = |host: &str, vcx: &mut VisualTestContext| {
            let (pending, rx, asker) = crate::ui::remote_connect::PendingAuth::for_test(
                tty7_core::host::HostId(7),
                password(host),
            );
            app.update_in(vcx, |app, window, cx| {
                app.raise_routed_auth(pending, window, cx);
            });
            vcx.run_until_parked();
            app.read_with(vcx, |app, _| assert!(app.ssh_prompt.routed.is_some()));
            (rx, asker)
        };
        let (_, gave_up) = ask("next", &mut vcx);
        vcx.simulate_input("p");
        drop(gave_up);
        app.update_in(&mut vcx, |app, window, cx| {
            app.retract_abandoned_routed_auth(window, cx)
        });
        let (rx, _asker) = ask("after-next", &mut vcx);
        vcx.simulate_input("h");
        assert_eq!(typed(&app, &mut vcx), "");
        // As when a tab in the background closes.
        app.update_in(&mut vcx, |app, window, cx| app.focus_active(window, cx));
        vcx.simulate_input("a");
        submit(&mut vcx);
        vcx.run_until_parked();
        assert_eq!(typed(&app, &mut vcx), "");
        assert!(rx.try_recv().is_err(), "nobody answered this one");
    }

    /// The other side of the tests above: a question that comes later is one
    /// to type into.
    #[gpui::test]
    fn a_question_long_after_one_cut_short_has_the_keyboard(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut gone = ssh_tab(1, &app, &mut vcx);
        gone.ask(1, password("a"), &app, &mut vcx);
        vcx.simulate_input("alp");
        gone.tell(DaemonMsg::Exited { code: None });
        gone.wait_until(&mut vcx, "the session ends", |v| v.terminal.child_exited());
        app.update_in(&mut vcx, |app, window, cx| app.sync_ssh_sheet(window, cx));
        vcx.executor().advance_clock(STILL_TYPING);

        let mut pane = ssh_tab(2, &app, &mut vcx);
        activate(1, &app, &mut vcx);
        pane.ask(2, password("b"), &app, &mut vcx);
        vcx.simulate_input("beta");
        assert_eq!(typed(&app, &mut vcx), "beta");
    }
}

/// What the daemon of another machine asks over the pane it runs there.
#[cfg(test)]
mod another_machines_pane_tests {
    use super::test_questions::*;
    use super::*;
    use crate::daemon::protocol::{DaemonMsg, KiPrompt};
    use crate::daemon::router::RouteHeader;
    use crate::terminal::PaneRoute;
    use crate::ui::app::test_window::harness;
    use gpui::{TestAppContext, VisualTestContext};

    /// `pane`, reached on another machine from now on.
    fn moved_to_a_machine(pane: &mut AskingPane, vcx: &mut VisualTestContext) {
        let spec = r#"{"host":"build-box","port":22,"user":"me","auth_mode":"auto"}"#;
        let route = PaneRoute::Remote {
            header: Box::new(RouteHeader::ssh(serde_json::from_str(spec).unwrap()).for_pane()),
            resize_echo: false,
            size_lease: false,
        };
        let (link, daemon) = crate::terminal::view::test_stream_pair();
        pane.view.update(vcx, |view, cx| {
            let size = crate::terminal::TermSize::new(80, 24);
            view.adopt_relink(link, Vec::new(), &route, size, 8, 17, cx)
                .expect("the machine has the pane");
        });
        pane.put_daemon(daemon);
    }

    fn every_question() -> [AuthPromptKind; 5] {
        let key = || "/home/me/.ssh/id_ed25519".to_string();
        [
            password("build-box"),
            AuthPromptKind::KeyPassphrase {
                key_path: key(),
                comment: String::new(),
                rejected: true,
            },
            AuthPromptKind::KeyboardInteractive {
                name: "Password for me@bank".into(),
                instructions: String::new(),
                prompts: vec![KiPrompt {
                    text: "Password".into(),
                    echo: false,
                }],
                stored_rejected: true,
            },
            AuthPromptKind::HostKeyUnknown {
                host: "bank".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:new".into(),
                previously_known_as: None,
            },
            AuthPromptKind::HostKeyChanged {
                host: "bank".into(),
                port: 22,
                algorithm: "ssh-ed25519".into(),
                fingerprint_sha256: "SHA256:new".into(),
                old_fingerprint_sha256: "SHA256:old".into(),
            },
        ]
    }

    /// The sheet is the one this computer's own logins ask in. Nothing another
    /// machine says brings it up, so nothing is typed into it for that machine
    /// and nothing in the keychain here is saved or forgotten for it. The
    /// login over there hears at once that nobody answered.
    #[gpui::test]
    fn another_machine_does_not_get_to_ask(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut theirs = ssh_tab(1, &app, &mut vcx);
        moved_to_a_machine(&mut theirs, &mut vcx);

        for (id, question) in (1..).zip(every_question()) {
            theirs.ask(id, question.clone(), &app, &mut vcx);
            assert_eq!(sheet_on_screen(&app, &mut vcx), None, "{question:?}");
            app.read_with(&vcx, |app, _| assert!(app.ssh_prompt.waiting.is_empty()));
            assert_eq!(
                theirs.answer(),
                Some((id, AuthResponse::Cancelled)),
                "{question:?}"
            );
        }

        let text = "Your session has expired".to_string();
        theirs.ask(0, AuthPromptKind::Banner { text }, &app, &mut vcx);
        assert!(banners(&app, &mut vcx).is_empty());
        assert!(theirs.no_answer(), "a banner is not a question");

        // Two at once: neither is left for the next look at the pane.
        for request_id in [6, 7] {
            let prompt = password("build-box");
            theirs.tell(DaemonMsg::AuthPrompt { request_id, prompt });
        }
        let phase = SshPhase::Connected;
        theirs.tell(DaemonMsg::SshStatus { phase });
        theirs.wait_until(&mut vcx, "all of it arrives", |v| v.ssh_phase().is_some());
        let taken = theirs
            .view
            .read_with(&vcx, |v, _| v.terminal.take_auth_prompt());
        assert_eq!(taken, None);
        for id in [6, 7] {
            assert_eq!(theirs.answer(), Some((id, AuthResponse::Cancelled)));
        }
    }

    /// The same number on both, as each daemon counts for itself.
    #[gpui::test]
    fn a_pane_of_this_computer_still_asks_beside_it(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let mut ours = ssh_tab(1, &app, &mut vcx);
        let mut theirs = ssh_tab(2, &app, &mut vcx);
        moved_to_a_machine(&mut theirs, &mut vcx);

        ours.ask(1, password("a"), &app, &mut vcx);
        theirs.ask(1, password("a"), &app, &mut vcx);
        assert_eq!(theirs.answer(), Some((1, AuthResponse::Cancelled)));
        vcx.simulate_input("alpha");
        submit(&mut vcx);
        assert_eq!(
            ours.answer(),
            Some((1, AuthResponse::Secret("alpha".into())))
        );
        assert!(theirs.no_answer());
    }
}
