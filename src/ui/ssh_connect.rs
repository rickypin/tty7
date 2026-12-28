use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::core::config::Config;
use crate::core::keychain::{
    CredentialStore, NoCredentials, OsCredentialStore, key_account_from_contents,
};
use crate::core::ssh_profile::{
    Algorithms, AuthMode, ForwardKind, ForwardRule, HostPort, SshProfile,
};
use crate::daemon::protocol::{
    NativeSshSpec, SshAlgorithms, SshAuthMode, SshForwardKind, SshForwardRule, SshProxy,
};

use super::app::{SpawnAs, SpawnWhere, Tty7App};
use super::i18n::{L10nKey, t, t_fmt};

impl Tty7App {
    pub(crate) fn native_ssh_spec_for_profile(
        &self,
        profile: &SshProfile,
        cx: &gpui::App,
    ) -> Result<NativeSshSpec, JumpError> {
        let cfg = cx.global::<Config>();
        build_native_ssh_spec(
            profile,
            &cfg.ssh_profiles,
            &OsCredentialStore,
            cfg.verify_host_keys,
        )
    }

    pub(crate) fn connect_ssh_profile(
        &mut self,
        profile_id: uuid::Uuid,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.connect_ssh_profile_at(profile_id, SpawnWhere::NewTab, window, cx);
    }

    /// A saved host opened where the caller asks for it — a tab of its own, or
    /// beside the pane in front of the user when the new-tab menu's row was
    /// taken with ⌥ held.
    pub(crate) fn connect_ssh_profile_at(
        &mut self,
        profile_id: uuid::Uuid,
        at: SpawnWhere,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(profile) = cx
            .global::<Config>()
            .ssh_profiles
            .iter()
            .find(|p| p.id == profile_id)
            .cloned()
        else {
            return;
        };
        let spec = match self.native_ssh_spec_for_profile(&profile, cx) {
            Ok(spec) => Box::new(spec),
            Err(e) => return report_refused(L10nKey::AppSshConnectionFailed, &e, window, cx),
        };
        self.bump_ssh_frecency(profile_id, cx);
        match at {
            SpawnWhere::NewTab => self.open_native_ssh_tab(spec, None, window, cx),
            SpawnWhere::Split => {
                self.split_into(gpui::Axis::Horizontal, Some(SpawnAs::Ssh(spec)), window, cx)
            }
        }
    }

    pub(crate) fn quick_connect(
        &mut self,
        qc: crate::core::ssh_profile::QuickConnect,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if let Some(resolved) = crate::core::ssh_config::resolve_alias_to_profile(&qc.host) {
            let mut profile = resolved.profile;
            if let Some(user) = qc.user {
                profile.user = user;
            }
            if let Some(port) = qc.port {
                profile.port = port;
            }
            let spec = native_spec_from_transient_profile(
                &profile,
                resolved.proxy_jump,
                &cx.global::<Config>().ssh_profiles,
                &OsCredentialStore,
                cx.global::<Config>().verify_host_keys,
                &config_alias_resolver,
            );
            match spec {
                Ok(spec) => self.open_native_ssh_tab(Box::new(spec), None, window, cx),
                Err(e) => report_refused(L10nKey::AppSshConnectionFailed, &e, window, cx),
            }
            return;
        }
        let port = qc.port_or_default();
        let mut profile = SshProfile::new(qc.host.clone());
        profile.host = qc.host;
        profile.port = port;
        if let Some(user) = qc.user {
            profile.user = user;
        }
        match self.native_ssh_spec_for_profile(&profile, cx) {
            Ok(spec) => self.open_native_ssh_tab(Box::new(spec), None, window, cx),
            Err(e) => report_refused(L10nKey::AppSshConnectionFailed, &e, window, cx),
        }
    }

    pub(crate) fn restart_ssh_session(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.leave_bot_page(window, cx);
        let Some(view) = self.focused_pane_view(window, cx) else {
            return;
        };
        let dead_spec = {
            let v = view.read(cx);
            if !v.ssh_disconnected() {
                return;
            }
            v.ssh_spec()
        };
        let Some(spec) = dead_spec else {
            return;
        };
        match resolve_persisted_ssh_spec(spec, cx) {
            Ok(resolved) => self.respawn_native_ssh_in_place(&view, resolved, window, cx),
            Err(e) => report_refused(L10nKey::AppSshReconnectFailed, &e, window, cx),
        }
    }

    fn focused_pane_view(
        &self,
        window: &gpui::Window,
        cx: &gpui::App,
    ) -> Option<gpui::Entity<crate::terminal::view::TerminalView>> {
        self.tabs
            .get(self.active)?
            .pane
            .focused_or_first(window, cx)
    }

    /// Open the host form on a blank profile — the "add a host" route for
    /// everywhere outside the settings list, which is where the only `+` used
    /// to live.
    pub(crate) fn open_new_ssh_host(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_ssh_profile_form(SshProfile::new(String::new()), window, cx);
    }

    /// The connection in the focused pane, when it was dialled by hand rather
    /// than opened from a saved host. What "Save Connection as Host" acts on,
    /// and what decides whether the command is offered at all.
    pub(crate) fn unsaved_ssh_session(
        &self,
        window: &gpui::Window,
        cx: &gpui::App,
    ) -> Option<Box<NativeSshSpec>> {
        let spec = self.focused_pane_view(window, cx)?.read(cx).ssh_spec()?;
        let profiles = &cx.global::<Config>().ssh_profiles;
        // A transient profile is handed a fresh uuid on its way to the daemon,
        // so an id alone does not mean a host was saved — only one that still
        // resolves does.
        let saved = spec
            .profile_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .is_some_and(|id| profiles.iter().any(|p| p.id == id));
        (!saved).then_some(spec)
    }

    /// Keep the connection in front of you: the form opens on everything the
    /// live session was dialled with, so a host proved by hand becomes a saved
    /// one without retyping it (#438).
    pub(crate) fn save_ssh_session_as_host(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(spec) = self.unsaved_ssh_session(window, cx) else {
            return;
        };
        self.save_ssh_spec_as_host(&spec, window, cx);
    }

    /// The same form, for a connection named by the caller rather than by the
    /// focus — the tab menu's row offers it for the tab it was opened on.
    pub(crate) fn save_ssh_spec_as_host(
        &mut self,
        spec: &NativeSshSpec,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let profile = profile_from_live_spec(spec);
        let jumped = spec.jump.is_some();
        self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
            this.open_ssh_profile_form(profile, window, cx);
            if jumped {
                use gpui_component::WindowExt as _;
                // Silently dropping the hop would leave a host that saves fine and
                // then cannot be reached.
                window.push_notification(t(L10nKey::SshSaveDroppedJumpHost), cx);
            }
        });
    }

    /// The host form for a machine you are looking at somewhere else: its own
    /// profile when it has one, otherwise a new profile prefilled from the
    /// address it was reached by. A hostname or password typed wrong used to
    /// be fixable only by finding the same host again in Settings (#438).
    pub(crate) fn edit_ssh_host_of_target(
        &mut self,
        target: &crate::core::session::RemoteTarget,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::core::session::RemoteTarget;
        match &host_form_target(target, cx) {
            RemoteTarget::Profile { id } => self.open_ssh_profile_in_settings(*id, window, cx),
            // An alias is read out of `~/.ssh/config`, which this form does not
            // write back to. Saving one lands a profile of our own carrying
            // everything the alias resolved to, under the alias's name.
            RemoteTarget::Alias { alias } => match config_alias_resolver(alias) {
                Some((resolved, proxy_jump)) => {
                    let profile = profile_of_alias(
                        alias,
                        resolved,
                        proxy_jump,
                        &cx.global::<Config>().ssh_profiles,
                    );
                    self.open_ssh_profile_form(profile, window, cx);
                }
                None => self.open_ssh_profile_new_from_target(alias.clone(), window, cx),
            },
            RemoteTarget::Direct { user, host, port } => {
                let mut profile = SshProfile::new(String::new());
                profile.user = user.clone();
                profile.host = host.clone();
                profile.port = *port;
                let target = crate::core::ssh_profile::to_connect_string(&profile);
                self.open_ssh_profile_new_from_target(target, window, cx);
            }
            RemoteTarget::Wsl { .. } | RemoteTarget::LocalStdio { .. } => {}
        }
    }

    /// The host form a tab's own context menu offers, and what the row calls
    /// it — read off the tab the menu was opened on rather than off whichever
    /// pane happens to be focused, so right-clicking a background tab reaches
    /// that tab's connection.
    ///
    /// `None` for a tab there is no host form to open: a local shell and a
    /// remote workspace pane were never dialled with an SSH spec of their own,
    /// and a WSL distro is configured nowhere this form could edit. The label
    /// comes from the same [`host_form_label`] the switcher's machine menu
    /// uses, so the two rows cannot drift apart.
    ///
    /// [`host_form_label`]: crate::ui::switcher::host_form_label
    pub(crate) fn tab_ssh_host_form(
        &self,
        index: usize,
        window: &gpui::Window,
        cx: &gpui::App,
    ) -> Option<(TabHostForm, &'static str)> {
        let leaf = self.tabs.get(index)?.pane.focused_or_first(window, cx)?;
        let spec = leaf.read(cx).ssh_spec()?;
        let target = ssh_host_target_of_spec(&spec, &cx.global::<Config>().ssh_profiles);
        let label = crate::ui::switcher::host_form_label(&target)?;
        let form = match target {
            crate::core::session::RemoteTarget::Profile { .. } => TabHostForm::Saved(target),
            _ => TabHostForm::Unsaved(spec),
        };
        Some((form, label))
    }

    /// Open what the row offered. A saved host goes to its own record; an
    /// unsaved one goes through the same "save this connection" path the
    /// command already uses, so the proxy, the identity files and the forwards
    /// the session was dialled with land in the draft rather than being
    /// thrown away with everything that does not fit in `user@host:port`.
    pub(crate) fn open_tab_ssh_host_form(
        &mut self,
        form: &TabHostForm,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        match form {
            TabHostForm::Saved(target) => self.edit_ssh_host_of_target(target, window, cx),
            TabHostForm::Unsaved(spec) => self.save_ssh_spec_as_host(spec, window, cx),
        }
    }

    fn bump_ssh_frecency(&mut self, profile_id: uuid::Uuid, cx: &mut gpui::Context<Self>) {
        self.update_config(cx, |cfg| {
            let entry = cfg.ssh_profile_frecency.entry(profile_id).or_default();
            entry.count = entry.count.saturating_add(1);
            entry.last_used = crate::core::config::unix_now();
        });
    }
}

/// Saved hosts, most likely first: whatever has been connected to often and
/// recently, then alphabetically for everything nobody has used yet. Shared by
/// the palette and the new-tab menu so the same host leads both lists.
pub(crate) fn ssh_profiles_by_frecency(cx: &gpui::App) -> Vec<SshProfile> {
    let cfg = cx.global::<Config>();
    let now = crate::core::config::unix_now();
    let mut profiles = cfg.ssh_profiles.clone();
    profiles.sort_by(|a, b| {
        let score = |p: &SshProfile| {
            cfg.ssh_profile_frecency
                .get(&p.id)
                .map(|u| u.score(now))
                .unwrap_or(0.0)
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    profiles
}

/// Why a host was not connected to: the jump host it is reached through cannot
/// be worked out. Going there directly instead would show the network, and
/// perhaps the host's password, to a machine the user meant to keep behind the
/// jump, so there is no spec at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JumpError {
    /// `host` is linked to a saved host that is not there any more.
    Missing { host: String },
    /// `host` has a `ProxyJump` value whose `hop` names no machine.
    Unreadable { host: String, hop: String },
}

impl std::fmt::Display for JumpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&match self {
            Self::Missing { host } => t_fmt(L10nKey::SshJumpMissing, &[("host", host)]),
            Self::Unreadable { host, hop } => {
                t_fmt(L10nKey::SshJumpUnreadable, &[("host", host), ("hop", hop)])
            }
        })
    }
}

impl std::error::Error for JumpError {}

/// Say that a connection was not made. `key` is the sentence for what was
/// tried, with a place for the reason.
pub(crate) fn report_refused(
    key: L10nKey,
    why: &JumpError,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) {
    use gpui_component::WindowExt as _;
    let said = t_fmt(key, &[("error", &why.to_string())]);
    #[cfg(test)]
    super::app::spawn_probe::record_refusal(said.clone());
    window.push_notification(crate::ui::host_ops::failure(said, why), cx);
}

pub(crate) fn resolve_persisted_ssh_spec(
    spec: Box<crate::daemon::protocol::NativeSshSpec>,
    cx: &gpui::App,
) -> Result<Box<crate::daemon::protocol::NativeSshSpec>, JumpError> {
    let cfg = cx.global::<Config>();
    match saved_host_of(&spec, cfg) {
        Some(p) => build_native_ssh_spec(
            p,
            &cfg.ssh_profiles,
            &OsCredentialStore,
            cfg.verify_host_keys,
        )
        .map(Box::new),
        None => {
            let mut spec = spec;
            ask_saved_host(&mut spec, &cfg.ssh_profiles);
            Ok(spec)
        }
    }
}

/// Why [`resolve_persisted_ssh_spec`] would refuse `spec`, for a caller that
/// has to know before it begins. No secret is looked up for the answer.
pub(crate) fn why_not_redialled(spec: &NativeSshSpec, cx: &gpui::App) -> Option<JumpError> {
    let cfg = cx.global::<Config>();
    let profile = saved_host_of(spec, cfg)?;
    build_native_ssh_spec(
        profile,
        &cfg.ssh_profiles,
        &NoCredentials,
        cfg.verify_host_keys,
    )
    .err()
}

/// The machine whose form `target` opens: the saved host that is the same login,
/// where there is one. It is also the one that says what the machine may do.
pub(crate) fn host_form_target(
    target: &crate::core::session::RemoteTarget,
    cx: &gpui::App,
) -> crate::core::session::RemoteTarget {
    use crate::core::session::RemoteTarget;
    if matches!(target, RemoteTarget::Profile { .. }) {
        return target.clone();
    }
    match super::remote_connect::public_spec_for(target, cx) {
        Ok(spec) => saved_host_reached_as(&spec, &cx.global::<Config>().ssh_profiles)
            .map_or_else(|| target.clone(), |p| RemoteTarget::Profile { id: p.id }),
        Err(_) => target.clone(),
    }
}

fn saved_host_of<'a>(spec: &NativeSshSpec, cfg: &'a Config) -> Option<&'a SshProfile> {
    let id = Uuid::parse_str(spec.profile_id.as_deref()?).ok()?;
    cfg.ssh_profiles.iter().find(|p| p.id == id)
}

/// Everything the daemon needs to dial `profile`, or why it must not be dialled.
///
/// Every connection to a saved host is built here, so this is where a jump host
/// that is not there stops it.
pub(crate) fn build_native_ssh_spec(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
) -> Result<NativeSshSpec, JumpError> {
    let mut spec = build_spec(
        profile,
        profiles,
        store,
        global_verify_host_keys,
        &config_alias_resolver,
    )?;
    if !profiles.iter().any(|p| p.id == profile.id) {
        ask_saved_host(&mut spec, profiles);
    }
    Ok(spec)
}

/// A connection made by an alias or an address, or kept from a host that has
/// been removed, may write the clipboard where a saved host says so: the switch
/// is in the host form and nowhere else.
fn ask_saved_host(spec: &mut NativeSshSpec, profiles: &[SshProfile]) {
    spec.remote_clipboard_write =
        saved_host_reached_as(spec, profiles).is_some_and(|p| p.remote_clipboard_write);
}

/// The saved host that is the login `spec` leads to, by the way it goes there.
/// An address alone does not say what machine it is: behind another jump host
/// or proxy it can be another one.
fn saved_host_reached_as<'a>(
    spec: &NativeSshSpec,
    profiles: &'a [SshProfile],
) -> Option<&'a SshProfile> {
    fn same_login(a: &NativeSshSpec, b: &NativeSshSpec) -> bool {
        a.host == b.host
            && a.port == b.port
            && a.user == b.user
            && a.proxy == b.proxy
            && match (&a.jump, &b.jump) {
                (Some(a), Some(b)) => same_login(a, b),
                (None, None) => true,
                _ => false,
            }
    }
    profiles
        .iter()
        // What the way there is can take a look at the ssh config.
        .filter(|p| p.port == spec.port && p.host == spec.host)
        .find(|p| {
            build_spec(p, profiles, &NoCredentials, true, &config_alias_resolver)
                .is_ok_and(|saved| same_login(&saved, spec))
        })
}

fn build_spec(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
    resolve_alias: &AliasResolver<'_>,
) -> Result<NativeSshSpec, JumpError> {
    let mut visited = HashSet::new();
    visited.insert(profile.id);
    build_spec_inner(
        profile,
        profiles,
        store,
        global_verify_host_keys,
        resolve_alias,
        &mut visited,
    )
}

fn build_spec_inner(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
    resolve_alias: &AliasResolver<'_>,
    visited: &mut HashSet<Uuid>,
) -> Result<NativeSshSpec, JumpError> {
    // Before the keychain is asked for anything: a host that is not going to
    // be dialled has no use for its password.
    let jump = match (profile.jump_host, &profile.proxy_jump) {
        // A loop is cut where it closes.
        (Some(id), _) if visited.contains(&id) => None,
        (Some(id), _) => {
            let jump = profiles
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| JumpError::Missing {
                    host: profile.title(),
                })?;
            visited.insert(id);
            Some(Box::new(build_spec_inner(
                jump,
                profiles,
                store,
                global_verify_host_keys,
                resolve_alias,
                visited,
            )?))
        }
        (None, Some(raw)) => resolve_jump_chain(
            raw,
            &profile.title(),
            store,
            global_verify_host_keys,
            resolve_alias,
            &mut HashSet::from([Stop::of(profile)]),
        )?,
        (None, None) => None,
    };

    let identity_files = profile.expanded_identity_files();

    let password = if matches!(profile.auth, AuthMode::Auto | AuthMode::Password) {
        store
            .password_for(&profile.user, &profile.host, profile.port)
            .ok()
            .flatten()
    } else {
        None
    };

    let mut key_passphrases: HashMap<String, String> = HashMap::new();
    if matches!(profile.auth, AuthMode::Auto | AuthMode::PublicKey) && !store.is_none() {
        // Whichever list the daemon will actually offer (#484, #513): the
        // profile's own files, or — only when it names none — the same
        // `~/.ssh` defaults, from the one shared candidate list. The daemon
        // looks passphrases up by the candidate string, so both sides must
        // spell them identically.
        let owned = identity_files.clone();
        let probed = if owned.is_empty() {
            crate::core::ssh_profile::default_identity_candidates()
        } else {
            owned
        };
        for path in &probed {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let account = key_account_from_contents(&bytes);
            if let Ok(Some(passphrase)) = store.passphrase_for_key(&account) {
                key_passphrases.insert(path.clone(), passphrase);
            }
        }
    }

    Ok(NativeSshSpec {
        host: profile.host.clone(),
        port: profile.port,
        user: crate::core::ssh_profile::login_user(&profile.user),
        auth_mode: map_auth_mode(profile.auth),
        identity_files,
        agent_forward: profile.agent_forward,
        password,
        key_passphrases: (!key_passphrases.is_empty()).then_some(key_passphrases),
        proxy: map_proxy(profile),
        jump,
        forwards: profile.forwards.iter().map(map_forward).collect(),
        keepalive_interval_s: profile.keepalive_interval_s,
        keepalive_count_max: profile.keepalive_count_max,
        connect_timeout_s: profile.connect_timeout_s,
        algorithms: map_algorithms(&profile.algorithms),
        x11: profile.x11,
        term: "xterm-256color".to_string(),
        verify_host_keys: profile.verify_host_keys.unwrap_or(global_verify_host_keys),
        accept_unchecked_link: false,
        skip_banner: profile.skip_banner,
        shell_integration: profile.shell_integration,
        remote_clipboard_write: profile.remote_clipboard_write,
        login_script: profile.login_scripts.clone(),
        // What the pane calls itself before the remote shell says anything.
        // A nameless profile falls back to its address rather than to nothing,
        // which is what left ad-hoc connections all sharing the name "tty7"
        // (#438).
        display_name: Some(profile.title()),
        profile_id: Some(profile.id.to_string()),
    })
}

/// What a tab's host row opens when it is taken.
///
/// The two halves are not the same form. A saved host is already a record, so
/// it is addressed by the target that names it and nothing about the live
/// session is needed. An unsaved one is only ever the session, and it goes to
/// the form whole: an address dialled by hand carries a proxy, a jump host,
/// identity files and forwards, and a draft built from `user@host:port` alone
/// would save fine and then not connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TabHostForm {
    Saved(crate::core::session::RemoteTarget),
    Unsaved(Box<NativeSshSpec>),
}

/// Which host form a live connection belongs to: the saved host it was opened
/// from, or the address it was dialled by.
///
/// A transient profile is handed a fresh uuid on its way to the daemon, so an
/// id alone does not mean a host was saved — only one that still resolves
/// against the saved list does, or the login it leads to when that is saved.
/// Anything else is an address worth keeping.
///
/// The `Direct` this hands back is the gate and the label, not the draft:
/// [`host_form_label`] reads it to decide the row exists and what it says,
/// while the form itself opens on the whole live spec, which carries far more
/// than an address does.
///
/// [`host_form_label`]: crate::ui::switcher::host_form_label
pub(crate) fn ssh_host_target_of_spec(
    spec: &NativeSshSpec,
    profiles: &[SshProfile],
) -> crate::core::session::RemoteTarget {
    use crate::core::session::RemoteTarget;
    let saved = spec
        .profile_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| profiles.iter().any(|p| p.id == *id))
        .or_else(|| saved_host_reached_as(spec, profiles).map(|p| p.id));
    match saved {
        Some(id) => RemoteTarget::Profile { id },
        None => RemoteTarget::direct(spec.user.clone(), spec.host.clone(), spec.port),
    }
}

/// A live connection read back as a profile someone could keep — the return
/// leg of [`build_native_ssh_spec`], for a session that was dialled by hand
/// and turned out to be worth saving.
///
/// Secrets are not among the fields: the spec a pane holds has been through
/// `without_secrets`, and a password belongs in the keychain the form writes
/// to, not in a draft. Neither is `verify_host_keys`, which the spec carries
/// already resolved against the global setting — copying it in would pin a
/// per-host override nobody asked for. The jump host is the one thing that
/// cannot come along: a profile names its jump by the id of another profile,
/// and an ad-hoc `-J` hop is not one. Callers say so out loud.
pub(crate) fn profile_from_live_spec(spec: &NativeSshSpec) -> SshProfile {
    let mut profile = SshProfile::new(String::new());
    profile.host = spec.host.clone();
    profile.port = spec.port;
    profile.user = spec.user.clone();
    profile.auth = unmap_auth_mode(spec.auth_mode);
    profile.identity_files = spec.identity_files.clone();
    profile.agent_forward = spec.agent_forward;
    match &spec.proxy {
        SshProxy::None => {}
        SshProxy::Command(cmd) => profile.proxy_command = Some(cmd.clone()),
        SshProxy::Socks { host, port } => {
            profile.socks_proxy = Some(HostPort::new(host.clone(), *port))
        }
        SshProxy::Http { host, port } => {
            profile.http_proxy = Some(HostPort::new(host.clone(), *port))
        }
    }
    profile.forwards = spec.forwards.iter().map(unmap_forward).collect();
    profile.keepalive_interval_s = spec.keepalive_interval_s;
    profile.keepalive_count_max = spec.keepalive_count_max;
    profile.connect_timeout_s = spec.connect_timeout_s;
    profile.skip_banner = spec.skip_banner;
    profile.shell_integration = spec.shell_integration;
    profile.remote_clipboard_write = spec.remote_clipboard_write;
    profile.login_scripts = spec.login_script.clone();
    profile.x11 = spec.x11;
    profile.algorithms = Algorithms {
        kex: spec.algorithms.kex.clone(),
        cipher: spec.algorithms.cipher.clone(),
        mac: spec.algorithms.mac.clone(),
        hostkey: spec.algorithms.host_key.clone(),
        compression: spec.algorithms.compression.clone(),
    };
    profile.name = crate::core::ssh_profile::to_connect_string(&profile);
    profile
}

/// A profile of our own for an ssh config alias, ready to be saved: what the
/// alias resolved to, under its name, reached the way an import would have it.
fn profile_of_alias(
    alias: &str,
    resolved: SshProfile,
    proxy_jump: Option<String>,
    profiles: &[SshProfile],
) -> SshProfile {
    let mut profile = resolved;
    profile.id = Uuid::new_v4();
    profile.name = alias.to_string();
    profile.group = None;
    if let Some(raw) = proxy_jump {
        (profile.jump_host, profile.proxy_jump) =
            crate::core::ssh_config::jump_from_config(profile.id, &raw, profiles);
    }
    profile
}

fn unmap_auth_mode(auth: SshAuthMode) -> AuthMode {
    match auth {
        SshAuthMode::Auto => AuthMode::Auto,
        SshAuthMode::Gssapi => AuthMode::Gssapi,
        SshAuthMode::Password => AuthMode::Password,
        SshAuthMode::PublicKey => AuthMode::PublicKey,
        SshAuthMode::Agent => AuthMode::Agent,
        SshAuthMode::KeyboardInteractive => AuthMode::KeyboardInteractive,
    }
}

fn unmap_forward(rule: &SshForwardRule) -> ForwardRule {
    ForwardRule {
        kind: match rule.kind {
            SshForwardKind::Local => ForwardKind::Local,
            SshForwardKind::Remote => ForwardKind::Remote,
            SshForwardKind::Dynamic => ForwardKind::Dynamic,
        },
        bind: HostPort::new(rule.bind_host.clone(), rule.bind_port),
        target: HostPort::new(rule.target_host.clone(), rule.target_port),
        description: rule.description.clone().unwrap_or_default(),
        enabled: rule.enabled,
    }
}

fn map_auth_mode(auth: AuthMode) -> SshAuthMode {
    match auth {
        AuthMode::Auto => SshAuthMode::Auto,
        AuthMode::Gssapi => SshAuthMode::Gssapi,
        AuthMode::Password => SshAuthMode::Password,
        AuthMode::PublicKey => SshAuthMode::PublicKey,
        AuthMode::Agent => SshAuthMode::Agent,
        AuthMode::KeyboardInteractive => SshAuthMode::KeyboardInteractive,
    }
}

fn map_proxy(profile: &SshProfile) -> SshProxy {
    if let Some(cmd) = &profile.proxy_command {
        if !cmd.trim().is_empty() {
            return SshProxy::Command(cmd.clone());
        }
    }
    // Port 0 is not somewhere a proxy listens. The settings form used to write
    // it whenever the address had no port or an unparseable one, so configs
    // carrying it are already on disk; connecting direct is the honest reading
    // of an address that names nowhere.
    if let Some(HostPort { host, port }) = &profile.socks_proxy {
        if !host.is_empty() && *port != 0 {
            return SshProxy::Socks {
                host: host.clone(),
                port: *port,
            };
        }
    }
    if let Some(HostPort { host, port }) = &profile.http_proxy {
        if !host.is_empty() && *port != 0 {
            return SshProxy::Http {
                host: host.clone(),
                port: *port,
            };
        }
    }
    SshProxy::None
}

pub(crate) fn map_forward(rule: &ForwardRule) -> SshForwardRule {
    SshForwardRule {
        kind: match rule.kind {
            ForwardKind::Local => SshForwardKind::Local,
            ForwardKind::Remote => SshForwardKind::Remote,
            ForwardKind::Dynamic => SshForwardKind::Dynamic,
        },
        bind_host: rule.bind.host.clone(),
        bind_port: rule.bind.port,
        target_host: rule.target.host.clone(),
        target_port: rule.target.port,
        description: (!rule.description.is_empty()).then(|| rule.description.clone()),
        enabled: rule.enabled,
    }
}

fn map_algorithms(a: &Algorithms) -> SshAlgorithms {
    SshAlgorithms {
        kex: a.kex.clone(),
        cipher: a.cipher.clone(),
        mac: a.mac.clone(),
        host_key: a.hostkey.clone(),
        compression: a.compression.clone(),
    }
}

pub(crate) type AliasResolver<'a> = dyn Fn(&str) -> Option<(SshProfile, Option<String>)> + 'a;

pub(crate) fn config_alias_resolver(alias: &str) -> Option<(SshProfile, Option<String>)> {
    crate::core::ssh_config::resolve_alias_to_profile(alias).map(|r| (r.profile, r.proxy_jump))
}

/// `profiles` are only asked for what they say of the machine this leads to: an
/// alias goes the way the ssh config says.
pub(crate) fn native_spec_from_transient_profile(
    profile: &SshProfile,
    proxy_jump: Option<String>,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
    resolve_alias: &AliasResolver<'_>,
) -> Result<NativeSshSpec, JumpError> {
    let profile = SshProfile {
        proxy_jump,
        ..profile.clone()
    };
    let mut spec = build_spec(&profile, &[], store, global_verify_host_keys, resolve_alias)?;
    ask_saved_host(&mut spec, profiles);
    Ok(spec)
}

/// A login a chain of jumps leads through, or to. The same name with another
/// user or port is another one: a host can run a second server, and be reached
/// through the first.
#[derive(PartialEq, Eq, Hash)]
struct Stop {
    name: String,
    user: String,
    port: u16,
}

impl Stop {
    fn of(profile: &SshProfile) -> Self {
        Self {
            name: profile.name.clone(),
            user: crate::core::ssh_profile::login_user(&profile.user),
            port: profile.port,
        }
    }
}

/// The connection that carries the one to `host`, from its `ProxyJump` value.
///
/// A hop that is in `visited` closes a loop, and the loop is cut there: with
/// `Host *` sending everything through the bastion, that is how the bastion
/// itself is reached. It is also what ends the walk, because a file names only
/// so many hosts and each is followed once.
fn resolve_jump_chain(
    raw: &str,
    host: &str,
    store: &dyn CredentialStore,
    verify: bool,
    resolve_alias: &AliasResolver<'_>,
    visited: &mut HashSet<Stop>,
) -> Result<Option<Box<NativeSshSpec>>, JumpError> {
    let hops = crate::core::ssh_profile::proxy_jump_hops(raw);
    // A blank between two commas is a hop somebody meant to fill in, and there
    // is nothing of it to show but the value it is missing from.
    if hops.contains(&"") {
        return Err(JumpError::Unreadable {
            host: host.to_string(),
            hop: raw.to_string(),
        });
    }
    build_jump_from_hops(&hops, host, store, verify, resolve_alias, visited)
}

fn build_jump_from_hops(
    hops: &[&str],
    host: &str,
    store: &dyn CredentialStore,
    verify: bool,
    resolve_alias: &AliasResolver<'_>,
    visited: &mut HashSet<Stop>,
) -> Result<Option<Box<NativeSshSpec>>, JumpError> {
    let Some((last, earlier)) = hops.split_last() else {
        return Ok(None);
    };
    let hop = crate::core::ssh_profile::parse_quick_connect(last).ok_or_else(|| {
        JumpError::Unreadable {
            host: host.to_string(),
            hop: last.to_string(),
        }
    })?;
    // The alias is only the host part of a hop. A user or port written with it
    // wins over the ones in the file, as it does for `ssh`.
    let (mut profile, own_jump) = resolve_alias(&hop.host).unwrap_or_else(|| {
        let mut profile = SshProfile::new(hop.host.clone());
        profile.host = hop.host.clone();
        (profile, None)
    });
    if let Some(user) = hop.user {
        profile.user = user;
    }
    if let Some(port) = hop.port {
        profile.port = port;
    }
    if !visited.insert(Stop::of(&profile)) {
        // Only this hop is left out. What is written before it still leads here.
        return build_jump_from_hops(earlier, host, store, verify, resolve_alias, visited);
    }
    let jump = if !earlier.is_empty() {
        build_jump_from_hops(earlier, host, store, verify, resolve_alias, visited)?
    } else if let Some(own_jump) = own_jump {
        resolve_jump_chain(&own_jump, &hop.host, store, verify, resolve_alias, visited)?
    } else {
        None
    };
    let mut spec = build_spec(&profile, &[], store, verify, resolve_alias)?;
    spec.jump = jump;
    Ok(Some(Box::new(spec)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::keychain::{CredentialResult, InMemoryCredentialStore};

    /// The spec of a host whose way there is known, without looking at the
    /// `~/.ssh/config` of the machine the test runs on.
    fn build_native_ssh_spec(
        profile: &SshProfile,
        profiles: &[SshProfile],
        store: &dyn CredentialStore,
        verify: bool,
    ) -> NativeSshSpec {
        build_spec(profile, profiles, store, verify, &|_| None).expect("the host can be reached")
    }

    fn native_spec_from_transient_profile(
        profile: &SshProfile,
        proxy_jump: Option<String>,
        store: &dyn CredentialStore,
        verify: bool,
        resolve_alias: &AliasResolver<'_>,
    ) -> NativeSshSpec {
        super::native_spec_from_transient_profile(
            profile,
            proxy_jump,
            &[],
            store,
            verify,
            resolve_alias,
        )
        .expect("the host can be reached")
    }

    fn profile(name: &str, host: &str, user: &str) -> SshProfile {
        let mut p = SshProfile::new(name);
        p.host = host.into();
        p.user = user.into();
        p
    }

    #[test]
    fn resolves_stored_password_for_auto_and_password_modes() {
        let store = InMemoryCredentialStore::new();
        store
            .set_password("deploy", "10.0.0.5", 22, "hunter2")
            .unwrap();
        let mut p = profile("web", "10.0.0.5", "deploy");

        p.auth = AuthMode::Auto;
        let spec = build_native_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password.as_deref(), Some("hunter2"));

        p.auth = AuthMode::Password;
        let spec = build_native_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password.as_deref(), Some("hunter2"));

        p.auth = AuthMode::PublicKey;
        let spec = build_native_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password, None);
    }

    /// A pane's route is built on the UI thread with the keychain left out of
    /// it; that must describe the same connection as the full spec with its
    /// secrets stripped, jump host and all.
    #[test]
    fn a_spec_built_without_credentials_is_the_full_one_stripped() {
        let store = InMemoryCredentialStore::new();
        store
            .set_password("deploy", "10.0.0.5", 22, "hunter2")
            .unwrap();
        store.set_password("ops", "bastion", 22, "s3cret").unwrap();
        let jump = profile("bastion", "bastion", "ops");
        let mut p = profile("web", "10.0.0.5", "deploy");
        p.jump_host = Some(jump.id);
        let profiles = [p.clone(), jump];

        let full = build_native_ssh_spec(&p, &profiles, &store, true);
        assert_eq!(full.password.as_deref(), Some("hunter2"));
        assert_eq!(
            build_native_ssh_spec(&p, &profiles, &crate::core::keychain::NoCredentials, true),
            full.without_secrets()
        );
    }

    /// The pane wears this until the remote shell titles itself, so a host
    /// nobody bothered to name still says where it went (#438). Every host
    /// imported from `~/.ssh/config` used to arrive nameless, and every one
    /// of them opened a tab called "tty7".
    #[test]
    fn a_spec_names_itself_after_the_profile_or_its_address() {
        let store = InMemoryCredentialStore::new();

        let named = profile("prod-web", "10.0.0.5", "deploy");
        let spec = build_native_ssh_spec(&named, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("prod-web"));

        let mut nameless = profile("", "10.0.0.5", "deploy");
        let spec = build_native_ssh_spec(&nameless, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("deploy@10.0.0.5"));

        nameless.port = 2222;
        let spec = build_native_ssh_spec(&nameless, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("deploy@10.0.0.5:2222"));
    }

    /// "Save Connection as Host" opens the form on this, so anything it drops
    /// is something the user typed once and has to type again. The jump host
    /// is the one exception, and the caller says so out loud.
    #[test]
    fn a_live_connection_reads_back_as_the_profile_it_was_dialled_from() {
        let store = InMemoryCredentialStore::new();
        let mut p = profile("prod-web", "10.0.0.5", "deploy");
        p.port = 2222;
        p.auth = AuthMode::PublicKey;
        p.identity_files = vec!["/keys/id_ed25519".into()];
        p.agent_forward = true;
        p.x11 = true;
        p.skip_banner = true;
        p.remote_clipboard_write = true;
        p.socks_proxy = Some(HostPort::new("127.0.0.1", 1080));
        p.keepalive_interval_s = Some(30);
        p.connect_timeout_s = Some(9);
        p.login_scripts = vec!["tmux attach".into()];
        p.algorithms.cipher = vec!["aes256-gcm@openssh.com".into()];
        p.forwards = vec![ForwardRule {
            kind: ForwardKind::Local,
            bind: HostPort::new("localhost", 8080),
            target: HostPort::new("127.0.0.1", 80),
            description: "web".into(),
            enabled: true,
        }];
        // A switched-off rule survives the trip through a live spec switched
        // off, or reopening a host from its connection would turn it back on.
        p.forwards.push(ForwardRule {
            bind: HostPort::new("localhost", 8080),
            target: HostPort::new("10.0.0.7", 80),
            enabled: false,
            ..ForwardRule::default()
        });

        let spec = build_native_ssh_spec(&p, &[], &store, true);
        let back = profile_from_live_spec(&spec);

        assert_eq!(back.host, p.host);
        assert_eq!(back.port, p.port);
        assert_eq!(back.user, p.user);
        assert_eq!(back.auth, p.auth);
        assert_eq!(back.identity_files, p.identity_files);
        assert!(back.agent_forward && back.x11 && back.skip_banner && back.remote_clipboard_write);
        assert_eq!(back.socks_proxy, p.socks_proxy);
        assert_eq!(back.keepalive_interval_s, p.keepalive_interval_s);
        assert_eq!(back.connect_timeout_s, p.connect_timeout_s);
        assert_eq!(back.login_scripts, p.login_scripts);
        assert_eq!(back.algorithms.cipher, p.algorithms.cipher);
        assert_eq!(back.forwards, p.forwards);
        assert_eq!(
            back.name, "deploy@10.0.0.5:2222",
            "a connection dialled by hand was never named, so the form opens on its address"
        );
        assert_ne!(back.id, p.id, "saving it makes a host of its own");
        assert_eq!(
            back.verify_host_keys, None,
            "the spec carries the global setting resolved; copying it back would pin an override"
        );
    }

    /// Both halves of "remember passphrase" key the keychain entry off the
    /// *contents* of the key file, so the read-back here and the write in
    /// `ui::ssh_prompt` only ever meet if both expand a leading `~/` first.
    /// They do — `expanded_identity_files` runs the path through
    /// `expand_tilde` — and this pins that down from the outside: whichever
    /// way the profile spells the path, the spec lists it expanded and files
    /// the passphrase under that same string, which is the key the daemon's
    /// `spec.key_passphrases` lookup uses.
    #[test]
    fn a_tilde_and_an_absolute_identity_path_resolve_the_same_stored_passphrase() {
        let home = crate::core::ssh_profile::expand_tilde("~");
        let dir = tempfile::Builder::new()
            .prefix("tty7-key-test")
            .tempdir_in(&home)
            .expect("the home directory is writable");
        let key = dir.path().join("id_ed25519");
        std::fs::write(&key, b"-----BEGIN OPENSSH PRIVATE KEY-----\nencrypted\n")
            .expect("the temp directory is writable");

        let store = InMemoryCredentialStore::new();
        let account = key_account_from_contents(&std::fs::read(&key).unwrap());
        store.set_key_passphrase(&account, "pp").unwrap();

        let leaf = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut p = profile("web", "10.0.0.5", "deploy");
        p.auth = AuthMode::PublicKey;

        for spelling in [
            format!("~/{leaf}/id_ed25519"),
            key.to_string_lossy().to_string(),
        ] {
            p.identity_files = vec![spelling.clone()];
            let spec = build_native_ssh_spec(&p, &[], &store, true);
            let listed = spec
                .identity_files
                .first()
                .expect("the profile lists one key");
            assert!(!listed.starts_with('~'), "{spelling} was left unexpanded");
            assert_eq!(
                spec.key_passphrases
                    .as_ref()
                    .and_then(|m| m.get(listed))
                    .map(String::as_str),
                Some("pp"),
                "{spelling} should resolve its stored passphrase"
            );
        }

        // A mode that will never offer the key does not go looking for its
        // secret either.
        p.auth = AuthMode::Password;
        assert!(
            build_native_ssh_spec(&p, &[], &store, true)
                .key_passphrases
                .is_none()
        );
    }

    #[test]
    fn resolves_jump_chain_into_nested_specs() {
        let bastion = profile("bastion", "bastion.example.com", "jump");
        let mut web = profile("web", "10.0.0.5", "deploy");
        web.jump_host = Some(bastion.id);

        let profiles = vec![bastion.clone(), web.clone()];
        let store = InMemoryCredentialStore::new();
        let spec = build_native_ssh_spec(&web, &profiles, &store, true);

        let jump = spec.jump.expect("jump host should resolve");
        assert_eq!(jump.host, "bastion.example.com");
        assert_eq!(jump.user, "jump");
        assert!(jump.jump.is_none());
    }

    /// The switch for the clipboard is in the host form only. An alias or an
    /// address goes by it where the same login has been saved, by whatever name.
    #[test]
    fn what_is_dialled_unsaved_writes_the_clipboard_where_the_saved_host_may() {
        let web = |allowed: bool| {
            let mut web = profile("web", "10.0.0.5", "deploy");
            web.remote_clipboard_write = allowed;
            web
        };
        let but = |change: fn(&mut SshProfile)| {
            let mut other = web(false);
            change(&mut other);
            other
        };
        let bastion = profile("bastion", "bastion.example.com", "jump");
        let behind = SshProfile {
            jump_host: Some(bastion.id),
            ..web(true)
        };
        let dialled = |to: &SshProfile, jump: Option<&str>, saved: &[SshProfile]| {
            let resolve = |alias: &str| {
                let found = saved.iter().find(|p| p.name == alias)?;
                Some((found.clone(), None))
            };
            let jump = jump.map(str::to_string);
            super::native_spec_from_transient_profile(
                to,
                jump,
                saved,
                &NoCredentials,
                true,
                &resolve,
            )
            .expect("the host can be reached")
            .remote_clipboard_write
        };

        assert!(!dialled(&web(false), None, &[]));
        assert!(!dialled(&web(false), None, &[web(false)]));
        assert!(dialled(&web(false), None, &[bastion.clone(), web(true)]));
        assert!(dialled(
            &but(|p| p.name = "me@web".into()),
            None,
            &[web(true)]
        ));
        for other in [
            but(|p| p.host = "10.0.0.6".into()),
            but(|p| p.port = 2222),
            but(|p| p.user = "root".into()),
            but(|p| p.proxy_command = Some("nc %h %p".into())),
        ] {
            assert!(!dialled(&other, None, &[web(true)]), "{other:?}");
        }

        // A proxy command is given the name as it is written, and may mind.
        let mut named = web(true);
        named.host = "Web".into();
        assert!(dialled(&named, None, std::slice::from_ref(&named)));
        assert!(!dialled(&but(|p| p.host = "web".into()), None, &[named]));

        // The address is another machine on the other side of the jump host.
        let both = [bastion.clone(), behind.clone()];
        assert!(dialled(&web(false), Some("bastion"), &both));
        assert!(!dialled(&web(false), None, &both));
        let direct = [bastion.clone(), web(true)];
        assert!(!dialled(&web(false), Some("bastion"), &direct));

        // By its address, and as a saved host, which has a switch of its own.
        let may = |to: &SshProfile, saved: &[SshProfile]| {
            super::build_native_ssh_spec(to, saved, &NoCredentials, true)
                .expect("the host can be reached")
                .remote_clipboard_write
        };
        assert!(may(&web(false), &[web(true)]));
        let off = web(false);
        assert!(!may(&off, &[web(true), off.clone()]));
    }

    /// The same for the two that are not dialled from the host form or the
    /// connect box: a remote workspace, and a pane that is connected again.
    #[gpui::test]
    fn a_workspace_and_a_kept_pane_go_by_the_saved_host_too(cx: &mut gpui::TestAppContext) {
        use crate::core::session::RemoteTarget;
        crate::core::config::pin_test_config_dir();
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        let file = "Host box\n  HostName 10.0.0.5\n  User deploy\n";
        std::fs::write(home.path().join(".ssh/config"), file).unwrap();
        for var in ["HOME", "USERPROFILE"] {
            // SAFETY: nextest runs each test in a process of its own, and
            // nothing else here reads the environment meanwhile.
            unsafe { std::env::set_var(var, home.path()) };
        }

        let alias = "box".to_string();
        let targets = [
            RemoteTarget::Alias { alias },
            RemoteTarget::direct("deploy", "10.0.0.5", 22),
        ];
        let mut web = profile("web", "10.0.0.5", "deploy");
        for allowed in [false, true] {
            web.remote_clipboard_write = allowed;
            // As a host that has been removed since left it, and as it was
            // before the host was saved.
            let kept = |was: bool| {
                let mut gone = profile("web", "10.0.0.5", "deploy");
                gone.remote_clipboard_write = was;
                let saved = std::slice::from_ref(&gone);
                Box::new(build_native_ssh_spec(&gone, saved, &NoCredentials, true))
            };
            assert!(kept(true).remote_clipboard_write);
            for (saved, may) in [(vec![web.clone()], allowed), (Vec::new(), false)] {
                cx.update(|cx| {
                    let mut config = Config::default();
                    config.ssh_profiles = saved;
                    cx.set_global(config);
                    for target in &targets {
                        let spec = crate::ui::remote_connect::public_spec_for(target, cx).unwrap();
                        assert_eq!(spec.host, "10.0.0.5");
                        assert_eq!(spec.remote_clipboard_write, may, "{target:?}");
                    }
                    for was in [false, true] {
                        let spec = resolve_persisted_ssh_spec(kept(was), cx).unwrap();
                        assert_eq!(spec.remote_clipboard_write, may);
                    }
                });
            }
        }
    }

    #[test]
    fn jump_cycle_is_broken_not_infinite() {
        let mut a = profile("a", "a.example.com", "u");
        let mut b = profile("b", "b.example.com", "u");
        a.jump_host = Some(b.id);
        b.jump_host = Some(a.id);
        let profiles = vec![a.clone(), b.clone()];
        let store = InMemoryCredentialStore::new();

        let spec = build_native_ssh_spec(&a, &profiles, &store, true);
        let jump = spec.jump.expect("first hop resolves");
        assert_eq!(jump.host, "b.example.com");
        assert!(jump.jump.is_none(), "cycle back to `a` is cut");
    }

    /// A store that must not be asked: a host that is not going to be dialled
    /// has no use for its password.
    struct Untouched;

    impl CredentialStore for Untouched {
        fn get(&self, _: &str, account: &str) -> CredentialResult<Option<String>> {
            panic!("the keychain was asked for {account}");
        }
        fn set(&self, _: &str, _: &str, _: &str) -> CredentialResult<()> {
            unreachable!()
        }
        fn delete(&self, _: &str, _: &str) -> CredentialResult<()> {
            unreachable!()
        }
    }

    fn refusal(profile: &SshProfile, profiles: &[SshProfile]) -> JumpError {
        build_spec(profile, profiles, &Untouched, true, &|_| None)
            .expect_err("there is no way to this host")
    }

    #[test]
    fn a_host_whose_jump_host_is_gone_gets_no_spec_and_no_password() {
        let mut web = profile("web", "10.0.0.5", "deploy");
        web.jump_host = Some(Uuid::new_v4());
        let e = refusal(&web, std::slice::from_ref(&web));
        assert_eq!(e, JumpError::Missing { host: "web".into() });
        assert!(e.to_string().contains("web"), "the host is named: {e}");

        web.name = String::new();
        let e = refusal(&web, std::slice::from_ref(&web));
        assert!(e.to_string().contains("deploy@10.0.0.5"), "{e}");
    }

    #[test]
    fn a_jump_missing_further_along_stops_the_connection_too() {
        let mut bastion = profile("bastion", "bastion.example.com", "jump");
        bastion.jump_host = Some(Uuid::new_v4());
        let mut web = profile("web", "10.0.0.5", "deploy");
        web.jump_host = Some(bastion.id);
        assert_eq!(
            refusal(&web, &[web.clone(), bastion]),
            JumpError::Missing {
                host: "bastion".into()
            },
            "the host to mend is the one whose jump is missing"
        );
    }

    /// Every hop, first to last, as `user@host:port`.
    fn hops(spec: &NativeSshSpec) -> Vec<String> {
        let mut hops = Vec::new();
        let mut at = spec.jump.as_deref();
        while let Some(hop) = at {
            hops.insert(0, format!("{}@{}:{}", hop.user, hop.host, hop.port));
            at = hop.jump.as_deref();
        }
        hops
    }

    #[test]
    fn an_imported_chain_is_followed_hop_by_hop() {
        let store = InMemoryCredentialStore::new();
        let mut web = profile("web", "10.0.0.5", "deploy");
        web.proxy_jump = Some("a@outer.example.com, b@inner.example.com:2222".into());
        let spec = build_native_ssh_spec(&web, &[web.clone()], &store, true);
        assert_eq!(
            hops(&spec),
            ["a@outer.example.com:22", "b@inner.example.com:2222"]
        );

        // Under a host it is the jump of, the chain comes along.
        let mut db = profile("db", "10.0.0.9", "deploy");
        db.jump_host = Some(web.id);
        let spec = build_native_ssh_spec(&db, &[db.clone(), web], &store, true);
        assert_eq!(
            hops(&spec),
            [
                "a@outer.example.com:22",
                "b@inner.example.com:2222",
                "deploy@10.0.0.5:22"
            ]
        );
    }

    /// A hop is looked up by its host part. The user and port written with it
    /// are not part of the name, and win over the alias's own.
    #[test]
    fn a_hop_is_looked_up_by_its_alias_and_keeps_its_own_user_and_port() {
        let store = InMemoryCredentialStore::new();
        let web = profile("web", "10.0.0.5", "deploy");
        // A `Host *` block makes every name resolve, to itself at worst.
        let resolve = |alias: &str| {
            let host = match alias {
                "bastion" => "bastion.example.com",
                other => other,
            };
            Some((profile(alias, host, "jump"), None))
        };
        let via = |jump: &str| {
            hops(&native_spec_from_transient_profile(
                &web,
                Some(jump.to_string()),
                &store,
                true,
                &resolve,
            ))
        };
        assert_eq!(via("bastion"), ["jump@bastion.example.com:22"]);
        assert_eq!(via("me@bastion:2222"), ["me@bastion.example.com:2222"]);
    }

    #[test]
    fn a_proxy_jump_that_names_no_machine_is_refused() {
        let mut web = profile("web", "10.0.0.5", "deploy");
        for (jump, hop) in [
            ("bastion:99999", "bastion:99999"),
            ("bad:port,bastion", "bad:port"),
            (",", ","),
            ("outer,,inner", "outer,,inner"),
            ("bad:port,bastion,bastion", "bad:port"),
            ("bastion,", "bastion,"),
            (", bastion", ", bastion"),
        ] {
            web.proxy_jump = Some(jump.into());
            let e = refusal(&web, &[]);
            assert_eq!(
                e,
                JumpError::Unreadable {
                    host: "web".into(),
                    hop: hop.into()
                }
            );
            let said = e.to_string();
            assert!(said.contains("web") && said.contains(hop), "{said}");
        }
    }

    #[test]
    fn an_alias_kept_as_a_host_keeps_its_jump() {
        let bastion = profile("bastion", "bastion.example.com", "jump");
        let kept = |jump: &str| {
            let alias = profile("web", "10.0.0.5", "deploy");
            let saved = std::slice::from_ref(&bastion);
            let kept = profile_of_alias("web", alias, Some(jump.into()), saved);
            (kept.jump_host, kept.proxy_jump)
        };
        assert_eq!(
            kept("bastion"),
            (Some(bastion.id), Some("bastion".to_string()))
        );
        assert_eq!(kept("a,b"), (None, Some("a,b".to_string())));
    }

    /// The hops on the way to `target`, where the file has `Host *` with
    /// `ProxyJump jump`, `User u`, and port 2200 for `gw`.
    fn through(target: &str, jump: &str) -> Vec<String> {
        let resolve = |alias: &str| {
            let mut p = profile(alias, alias, "u");
            if alias == "gw" {
                p.port = 2200;
            }
            Some((p, Some(jump.to_string())))
        };
        let typed = crate::core::ssh_profile::parse_quick_connect(target).unwrap();
        let mut target = resolve(&typed.host).unwrap().0;
        target.user = typed.user.unwrap_or(target.user);
        target.port = typed.port.unwrap_or(target.port);
        hops(&native_spec_from_transient_profile(
            &target,
            Some(jump.to_string()),
            &InMemoryCredentialStore::new(),
            true,
            &resolve,
        ))
    }

    /// `Host *` with a `ProxyJump` sends the bastion through itself, and that
    /// is where the chain has to end, however the hop is spelled.
    #[test]
    fn a_chain_ends_where_it_meets_a_machine_it_already_followed() {
        assert_eq!(through("web", "bastion"), ["u@bastion:22"]);
        for hop in ["bastion", "u@bastion", "bastion:22", "u@bastion:22"] {
            assert!(through("bastion", hop).is_empty(), "{hop}");
        }
        assert!(through("gw", "gw:2200").is_empty());
        assert_eq!(through("web", "gw:2200,gw"), ["u@gw:2200"]);
        assert_eq!(
            through("web", "a,gw:2200,gw"),
            ["u@a:22", "u@gw:2200"],
            "a hop named twice does not take the ones before it along"
        );
        assert_eq!(through("web", "a,b"), ["u@a:22", "u@b:22"]);
    }

    /// The same name with another port or user is another machine, whichever
    /// of the two is the one that is written out.
    #[test]
    fn a_hop_with_another_port_or_user_is_not_a_loop() {
        assert_eq!(through("web", "web:2222"), ["u@web:2222"]);
        assert_eq!(through("web:2222", "u@web"), ["u@web:22"]);
        assert_eq!(through("web:2222", "web"), ["u@web:22"]);
        assert_eq!(through("gw:22", "gw"), ["u@gw:2200"]);
        assert_eq!(through("me@web", "web"), ["u@web:22"]);
        assert_eq!(through("web", "me@web"), ["me@web:22"]);
        assert_eq!(through("web", "gw,gw:2222"), ["u@gw:2200", "u@gw:2222"]);
    }

    /// Left blank, the user is this machine's, so naming it changes nothing.
    #[test]
    fn a_loop_is_seen_through_a_user_left_blank() {
        let me = crate::core::ssh_profile::login_user("");
        let resolve = |_: &str| None;
        let spec = native_spec_from_transient_profile(
            &profile("bastion", "bastion", ""),
            Some(format!("{me}@bastion")),
            &InMemoryCredentialStore::new(),
            true,
            &resolve,
        );
        assert!(spec.jump.is_none());
    }

    #[test]
    fn global_verify_host_keys_is_the_fallback() {
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");

        p.verify_host_keys = None;
        assert!(!build_native_ssh_spec(&p, &[], &store, false).verify_host_keys);
        assert!(build_native_ssh_spec(&p, &[], &store, true).verify_host_keys);

        p.verify_host_keys = Some(false);
        assert!(!build_native_ssh_spec(&p, &[], &store, true).verify_host_keys);
    }

    #[test]
    fn transient_profile_maps_and_resolves_alias_jump_chain() {
        let store = InMemoryCredentialStore::new();
        let mut prod = profile("prod", "10.0.0.5", "deploy");
        prod.port = 2222;
        let resolve = |a: &str| -> Option<(SshProfile, Option<String>)> {
            match a {
                "bastion" => Some((profile("bastion", "bastion.example.com", "jump"), None)),
                _ => None,
            }
        };
        let spec = native_spec_from_transient_profile(
            &prod,
            Some("bastion".to_string()),
            &store,
            true,
            &resolve,
        );
        assert_eq!(spec.host, "10.0.0.5");
        assert_eq!(spec.port, 2222);
        let jump = spec.jump.expect("jump resolves from alias");
        assert_eq!(jump.host, "bastion.example.com");
        assert_eq!(jump.user, "jump");
        assert!(jump.jump.is_none());
    }

    #[test]
    fn transient_profile_jump_falls_back_to_user_host_port() {
        let store = InMemoryCredentialStore::new();
        let prod = profile("prod", "10.0.0.5", "deploy");
        let resolve = |_: &str| None;
        let spec = native_spec_from_transient_profile(
            &prod,
            Some("me@jump.example.com:2200".to_string()),
            &store,
            true,
            &resolve,
        );
        let jump = spec.jump.expect("jump parses as target");
        assert_eq!(jump.host, "jump.example.com");
        assert_eq!(jump.user, "me");
        assert_eq!(jump.port, 2200);
    }

    #[test]
    fn transient_profile_jump_cycle_is_broken() {
        let store = InMemoryCredentialStore::new();
        let prod = profile("prod", "10.0.0.5", "deploy");
        let resolve = |a: &str| -> Option<(SshProfile, Option<String>)> {
            match a {
                "bastion" => Some((
                    profile("bastion", "bastion.example.com", "jump"),
                    Some("prod".to_string()),
                )),
                "prod" => Some((prod.clone(), Some("bastion".to_string()))),
                _ => None,
            }
        };
        let spec = native_spec_from_transient_profile(
            &prod,
            Some("bastion".to_string()),
            &store,
            true,
            &resolve,
        );
        let jump = spec.jump.expect("first hop resolves");
        assert_eq!(jump.host, "bastion.example.com");
        assert!(jump.jump.is_none(), "cycle back to prod is cut");
    }

    #[test]
    fn maps_proxy_precedence_command_over_socks_over_http() {
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");
        p.socks_proxy = Some(HostPort::new("socks", 1080));
        p.http_proxy = Some(HostPort::new("http", 8080));
        assert!(matches!(
            build_native_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Socks { .. }
        ));
        p.proxy_command = Some("nc %h %p".into());
        assert!(matches!(
            build_native_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Command(_)
        ));
    }

    #[test]
    fn a_proxy_on_port_zero_is_no_proxy() {
        // What the settings form wrote for `proxy.example.com` before it
        // checked the port, and what is still sitting in configs saved then.
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");
        p.socks_proxy = Some(HostPort::new("socks", 0));
        assert!(matches!(
            build_native_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::None
        ));
        p.http_proxy = Some(HostPort::new("http", 8080));
        assert!(matches!(
            build_native_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Http { .. }
        ));
    }
}
