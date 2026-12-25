pub mod broker;
pub mod forward;
pub mod known_hosts;
pub mod session;
pub mod sftp;
pub mod workspace;

mod agent;
mod auth;
mod connect;
mod handler;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
pub(crate) mod test_files;

#[cfg(test)]
mod dial_tests;

#[cfg(test)]
mod host_key_trust_tests;

pub use connect::ProcessStream;

pub use auth::{AUTH_DECLINED, is_auth_declined};
pub use broker::PromptBroker;
pub use forward::SshForwardRegistry;
pub use session::{ChannelCmd, SharedConnection, SshConnection, SshSessionHandle};

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use russh::{ChannelMsg, Pty};

use crate::daemon::protocol::{
    AuthPromptKind, AuthResponse, LoopbackForward, ManagedForward, NativeSshSpec, SshForwardRule,
    SshPhase, SshTestNeed, SshTestReport, WinSize,
};
use crate::daemon::remote_link::{self, RemoteEntry, RemoteLink};
use crate::daemon::router::{RouteChannel, RouteSetup};
use crate::daemon::shell_integration::remote;

use agent::AgentForwarding;
use auth::AuthLimits;
use forward::{AgentOnLoan, OpenPane, RemoteForwardTable};
use handler::ClientHandler;
use session::{CommandChannel, PaneCommands, drive_channel};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Which machine a spec leads to, and by what way. Not how its host key is
/// checked, which is what [`HostKeyChecks`] is for: links are listed, compared
/// and routed to by this, and two profiles for one machine are one link there.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ConnectionKey(String);

impl ConnectionKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn from_spec(spec: &NativeSshSpec) -> Self {
        use crate::daemon::protocol::SshProxy;
        let mut s = format!("{}@{}:{}", spec.user, spec.host, spec.port);
        match &spec.proxy {
            SshProxy::None => {}
            SshProxy::Command(c) => s.push_str(&format!("|cmd:{c}")),
            SshProxy::Socks { host, port } => s.push_str(&format!("|socks:{host}:{port}")),
            SshProxy::Http { host, port } => s.push_str(&format!("|http:{host}:{port}")),
        }
        if let Some(jump) = &spec.jump {
            s.push_str("|jump:");
            s.push_str(&ConnectionKey::from_spec(jump).0);
        }
        ConnectionKey(s)
    }
}

/// For the machine a connection leads to, and then for each jump host on the
/// way there, whether its host key is checked: as a spec asks for it, or as it
/// was done for a connection that is up.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct HostKeyChecks(Vec<bool>);

impl HostKeyChecks {
    /// What a connection has to have been checked for to do for `spec`.
    fn asked_by(spec: &NativeSshSpec) -> Self {
        let mut asked = Self::with_way(spec, jump_of(spec).map(Self::asked_by));
        if spec.accept_unchecked_link {
            asked.0.fill(false);
        }
        asked
    }

    /// `way` is that of the connection `spec` is dialled through.
    fn with_way(spec: &NativeSshSpec, way: Option<Self>) -> Self {
        let mut checks = vec![spec.verify_host_keys];
        checks.extend(way.into_iter().flat_map(|way| way.0));
        Self(checks)
    }

    /// Whether a connection made with these will do for a spec that asks for
    /// `asked`: a host checked without being asked to is fine, one left
    /// unchecked against its profile is not.
    fn cover(&self, asked: &Self) -> bool {
        self.0.len() == asked.0.len()
            && self
                .0
                .iter()
                .zip(&asked.0)
                .all(|(done, asked)| *done || !*asked)
    }
}

/// The jump host `spec` is dialled through. A ProxyCommand takes its place.
fn jump_of(spec: &NativeSshSpec) -> Option<&NativeSshSpec> {
    match &spec.proxy {
        crate::daemon::protocol::SshProxy::Command(_) => None,
        _ => spec.jump.as_deref(),
    }
}

/// Every connection held open to one destination, oldest first.
///
/// Usually one. A second appears when the first is at the server's session
/// limit: sshd allows ten sessions per connection by default and each remote
/// pane is one of them, so a workspace with more panes than that spans several
/// connections. Or when the first was made without checking a host key, and a
/// profile asks for that. Weak, like the single connection this used to be — a
/// link lives as long as something is using it, not as long as the cache.
#[derive(Default)]
struct ConnPool {
    conns: Vec<Weak<SshConnection>>,
}

impl ConnPool {
    fn live(&self) -> impl Iterator<Item = Arc<SshConnection>> + '_ {
        self.conns
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|conn| conn.is_alive())
    }

    /// The live ones that will do for a spec that asks for `asked`.
    fn checked(&self, asked: &HostKeyChecks) -> impl Iterator<Item = Arc<SshConnection>> {
        self.live().filter(|conn| conn.host_keys().cover(asked))
    }

    /// A connection that can take another session, as far as anyone knows.
    fn usable(&self, asked: &HostKeyChecks) -> Option<Arc<SshConnection>> {
        self.checked(asked).find(|conn| !conn.is_saturated())
    }

    fn any_live(&self) -> bool {
        self.live().next().is_some()
    }

    /// Why none is `usable`: how many of those that are up are full, and how
    /// many were not checked as `asked`.
    fn unusable(&self, asked: &HostKeyChecks) -> (usize, usize) {
        let (full, unchecked): (Vec<_>, Vec<_>) =
            self.live().partition(|conn| conn.host_keys().cover(asked));
        (full.len(), unchecked.len())
    }

    fn add(&mut self, conn: &Arc<SshConnection>) {
        self.prune();
        self.conns.push(Arc::downgrade(conn));
    }

    fn prune(&mut self) {
        self.conns
            .retain(|weak| weak.upgrade().is_some_and(|conn| conn.is_alive()));
    }
}

/// What the cache has for one [`ConnectionKey`]. The two locks are apart so
/// that a dial, which can wait for a person, keeps nobody from the connections
/// that are up.
#[derive(Default)]
struct HostSlot {
    /// Held for the whole of a dial: one at a time per key, and the next in
    /// line looks for what the last one made before it dials.
    dial: tokio::sync::Mutex<()>,
    /// Held to look or to file, and not while waiting for anything.
    pool: Mutex<ConnPool>,
}

impl HostSlot {
    fn pool(&self) -> std::sync::MutexGuard<'_, ConnPool> {
        self.pool.lock().unwrap()
    }
}

type ConnSlot = Arc<HostSlot>;

/// What a host answers is the program its later sessions are started with. So
/// an answer over a connection without a host key check is kept apart: it may
/// not have been the host's.
type ProbedOver = (ConnectionKey, HostKeyChecks);

/// How many times one open goes back to the cache after a connection turned
/// out to be full. Each refusal takes that connection out of rotation for a
/// while, so this only bounds a pathological server, not ordinary use.
const MAX_SATURATED_RETRIES: usize = 8;

pub struct SshManager {
    runtime: tokio::runtime::Runtime,
    conns: Mutex<HashMap<ConnectionKey, ConnSlot>>,
    forwards: SshForwardRegistry,
    probes: Mutex<HashMap<ProbedOver, Option<(remote::RemoteShell, String)>>>,
    auth_limits: AuthLimits,
}

impl SshManager {
    pub fn global() -> &'static SshManager {
        static MANAGER: OnceLock<SshManager> = OnceLock::new();
        MANAGER.get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("tty7-ssh-rt")
                .build()
                .expect("build tty7 ssh runtime");
            SshManager {
                runtime,
                conns: Mutex::new(HashMap::new()),
                forwards: SshForwardRegistry::default(),
                probes: Mutex::new(HashMap::new()),
                auth_limits: AuthLimits::default(),
            }
        })
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    pub fn add_forward(
        &self,
        pane_id: u64,
        conn: Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> Vec<ManagedForward> {
        self.runtime.block_on(async {
            self.forwards.establish(pane_id, conn, rule).await;
            self.forwards.list(pane_id)
        })
    }

    pub fn remove_forward(&self, pane_id: u64, forward_id: u64) -> Vec<ManagedForward> {
        self.runtime
            .block_on(self.forwards.remove(pane_id, forward_id))
    }

    pub fn set_forward_enabled(
        &self,
        pane_id: u64,
        conn: Option<Arc<SshConnection>>,
        forward_id: u64,
        enabled: bool,
    ) -> Result<Vec<ManagedForward>, String> {
        self.runtime.block_on(
            self.forwards
                .set_enabled(pane_id, conn, forward_id, enabled),
        )
    }

    pub fn list_forwards(&self, pane_id: u64) -> Vec<ManagedForward> {
        self.forwards.list(pane_id)
    }

    /// The pane is closed: ends the dial still under way for it, and stops
    /// its forwards. Nothing is started for it once this returns.
    pub fn close_pane(&self, pane_id: u64) {
        self.runtime.spawn(self.forwards.teardown_pane(pane_id));
    }

    pub fn ensure_loopback_forward(
        &self,
        pane_id: u64,
        conn: Arc<SshConnection>,
        target: &str,
        remote_host: &str,
        remote_port: u16,
    ) -> std::io::Result<LoopbackForward> {
        self.runtime.block_on(self.forwards.ensure_loopback(
            pane_id,
            conn,
            target,
            remote_host,
            remote_port,
        ))
    }

    /// Dial `spec` and bridge its shell channel into the pane's pipes.
    ///
    /// `remote_start_dir` is a directory on the far host for the shell to
    /// start in — see [`remote::bootstrap_command`] for how it gets there and
    /// why a session without shell integration ignores it.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_native_session(
        &'static self,
        pane_id: u64,
        spec: Box<NativeSshSpec>,
        remote_start_dir: Option<String>,
        size: WinSize,
        broker: Arc<PromptBroker>,
        data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        cmd_rx: PaneCommands,
        conn_slot: SharedConnection,
    ) {
        let pane = self.forwards.open_pane(pane_id);
        self.runtime.spawn(async move {
            if let Err((reason, data_tx)) = self
                .run_session(
                    pane_id,
                    &pane,
                    &spec,
                    remote_start_dir.as_deref(),
                    size,
                    &broker,
                    data_tx,
                    cmd_rx,
                    &conn_slot,
                )
                .await
            {
                broker.status(SshPhase::Failed {
                    reason: reason.clone(),
                });
                let line = format!("\r\n\x1b[31mtty7: SSH connection failed: {reason}\x1b[0m\r\n");
                let _ = data_tx.send(line.into_bytes()).await;
            }
        });
    }

    /// Open the connection this spec describes, report what happened, and let
    /// it go. The whole path is the real one — proxy, jump host, host-key
    /// check, authentication — so a pass means the next Connect will work and a
    /// failure carries the same message the pane would have printed.
    ///
    /// Anything the handshake would have *asked* a person is refused on the
    /// spot and reported as what it asked for: a form is nowhere to answer a
    /// password prompt, and hanging on one for two minutes would be a worse
    /// answer than "it got that far and wants your password".
    pub fn test_connection(&'static self, spec: &NativeSshSpec) -> SshTestReport {
        let budget = spec
            .connect_timeout_s
            .filter(|v| *v > 0)
            .map(|v| Duration::from_secs(u64::from(v)))
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
        let asked: Arc<Mutex<Option<SshTestNeed>>> = Arc::new(Mutex::new(None));
        let broker = declining_broker(Arc::clone(&asked));
        let started = std::time::Instant::now();

        let outcome = self.runtime.block_on(async {
            let dial = self.open_connection_reusing(spec, &broker, false);
            match tokio::time::timeout(budget, dial).await {
                Ok(result) => result.map_err(|e| format!("{e}")),
                Err(_) => Err("connection timed out".to_string()),
            }
        });
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;

        // A test holds nothing open and leaves nothing behind: it never entered
        // the connection cache, so dropping the only `Arc` closes it.
        match outcome {
            Ok((conn, _reused)) => {
                drop(conn);
                SshTestReport::Authenticated { elapsed_ms }
            }
            Err(reason) => match asked.lock().ok().and_then(|a| *a) {
                Some(need) => SshTestReport::NeedsInput { need, elapsed_ms },
                None => SshTestReport::Failed { reason },
            },
        }
    }

    /// Starts the pane's shell and runs its channel to the end. Without a shell
    /// `data_tx` comes back with the reason, to say it there. Nobody keeps it
    /// otherwise: the pane has ended once it is gone.
    #[allow(clippy::too_many_arguments)]
    async fn run_session(
        &'static self,
        pane_id: u64,
        pane: &OpenPane,
        spec: &NativeSshSpec,
        remote_start_dir: Option<&str>,
        size: WinSize,
        broker: &Arc<PromptBroker>,
        data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        cmd_rx: PaneCommands,
        conn_slot: &SharedConnection,
    ) -> Result<(), (String, tokio::sync::mpsc::Sender<Vec<u8>>)> {
        let started = self
            .start_shell(
                pane_id,
                pane,
                spec,
                remote_start_dir,
                size,
                broker,
                conn_slot,
            )
            .await;
        let (channel, conn, agent) = match started {
            Ok(Some(shell)) => shell,
            Ok(None) => return Ok(()),
            Err(reason) => return Err((reason, data_tx)),
        };
        let agent = match agent {
            Ok(agent) => agent,
            Err(reason) => {
                let line = format!(
                    "\r\n\x1b[33mtty7: no SSH agent to forward to this host: {reason}\x1b[0m\r\n"
                );
                let _ = data_tx.send(line.into_bytes()).await;
                None
            }
        };
        let mut login = Vec::new();
        for line in &spec.login_script {
            login.extend_from_slice(line.as_bytes());
            login.push(b'\n');
        }
        let channel = channel.into_inner();
        let closed = pane.closed();
        drive_channel(channel, login, data_tx, cmd_rx, conn, agent, closed).await;
        Ok(())
    }

    /// A shell for `pane`, the connection it is on, and the agent it lends to
    /// the host, if it is to, or why there is none. `None` when the pane is
    /// closed first.
    #[allow(clippy::too_many_arguments)]
    async fn start_shell(
        &'static self,
        pane_id: u64,
        pane: &OpenPane,
        spec: &NativeSshSpec,
        remote_start_dir: Option<&str>,
        size: WinSize,
        broker: &Arc<PromptBroker>,
        conn_slot: &SharedConnection,
    ) -> Result<Option<StartedShell>, String> {
        broker.status(SshPhase::Connecting);

        let Some(dialled) = self.dial_for(pane, spec, broker).await else {
            return Ok(None);
        };
        let (mut conn, reused) = dialled?;

        *conn_slot.lock().unwrap() = Arc::downgrade(&conn);

        broker.status(SshPhase::Connected);

        // Closed on every way out of the setup below, which can be on a
        // connection other panes use.
        let mut channel = conn.open_command_channel().await;
        let mut retries = 0;
        while channel.is_err() && conn.is_saturated() && reused && retries < MAX_SATURATED_RETRIES {
            retries += 1;
            let Some(dialled) = self.dial_for(pane, spec, broker).await else {
                return Ok(None);
            };
            (conn, _) = dialled?;
            *conn_slot.lock().unwrap() = Arc::downgrade(&conn);
            channel = conn.open_command_channel().await;
        }
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) if conn.is_saturated() => {
                return Err(format!(
                    "open shell channel failed: the server refused another session ({e})"
                ));
            }
            Err(e) if reused => {
                log::info!(
                    "reused ssh connection to {}:{} was dead ({e}); reconnecting",
                    spec.host,
                    spec.port
                );
                conn.mark_dead();
                self.evict_connection(conn.key());
                // Back through `open_connection`, which gets in line for this
                // key again. Every other pane that was riding the same dead
                // link is arriving here at the same moment — one dropped TCP
                // connection kills all of them together — and that line is the
                // only thing that stops each of them dialling, and prompting,
                // on its own.
                let Some(dialled) = self.dial_for(pane, spec, broker).await else {
                    return Ok(None);
                };
                (conn, _) = dialled?;
                *conn_slot.lock().unwrap() = Arc::downgrade(&conn);
                conn.open_command_channel()
                    .await
                    .map_err(|e| format!("open shell channel failed: {e}"))?
            }
            Err(e) => return Err(format!("open shell channel failed: {e}")),
        };

        // The steps below are finished and then found to be too late, not cut
        // short: a forward or a channel the server has been asked for would be
        // left open on a connection others may use.
        for rule in &spec.forwards {
            if pane.is_closed() {
                return Ok(None);
            }
            self.forwards.establish(pane_id, conn.clone(), rule).await;
        }

        let (pw, ph) = (
            u32::from(size.cols).saturating_mul(u32::from(size.cell_w)),
            u32::from(size.rows).saturating_mul(u32::from(size.cell_h)),
        );
        channel
            .request_pty(
                false,
                &spec.term,
                u32::from(size.cols),
                u32::from(size.rows),
                pw,
                ph,
                &sane_terminal_modes(),
            )
            .await
            .map_err(|e| format!("pty-req failed: {e}"))?;

        // Not asked for when there is none, as `ssh` does it: programs over
        // there would try the agent they were promised, not other keys.
        let agent = if !spec.agent_forward {
            Ok(None)
        } else if let Err(reason) = conn.agent().is_there().await {
            Err(reason)
        } else {
            let Some(lent) = self.forwards.lend_agent(pane_id, conn.agent()) else {
                return Ok(None);
            };
            let _ = channel.agent_forward(false).await;
            Ok(Some(lent))
        };

        // Only a bootstrap can carry the start directory. A bare shell request
        // has nowhere to put it short of typing a `cd` at the prompt, which
        // would show on screen, land in history, and go to whatever answers
        // first — a jump host's menu as readily as a shell.
        let bootstrap = match spec.shell_integration {
            true => self.remote_bootstrap(&conn, remote_start_dir).await,
            false => None,
        };
        if pane.is_closed() {
            return Ok(None);
        }
        match bootstrap {
            Some(script) => channel
                .exec(true, script)
                .await
                .map_err(|e| format!("shell request failed: {e}"))?,
            None => channel
                .request_shell(true)
                .await
                .map_err(|e| format!("shell request failed: {e}"))?,
        }

        Ok(Some((channel, conn, agent)))
    }

    /// A connection for `pane`, or `None` when it is closed first. The dial is
    /// dropped then, and the host with it: a pane in line for the same host
    /// dials for itself.
    async fn dial_for(
        &self,
        pane: &OpenPane,
        spec: &NativeSshSpec,
        broker: &Arc<PromptBroker>,
    ) -> Option<Result<(Arc<SshConnection>, bool), String>> {
        tokio::select! {
            biased;
            () = pane.closed() => None,
            dialled = self.open_connection(spec, broker) => {
                Some(dialled.map_err(|e| format!("{e}")))
            }
        }
    }

    pub async fn open_remote_link(
        &self,
        spec: &NativeSshSpec,
        setup: &RouteSetup,
        server_command: Option<&str>,
    ) -> anyhow::Result<(RemoteLink, Arc<SshConnection>)> {
        let mut retries = 0;
        loop {
            let (conn, reused) = self.open_connection(spec, &setup.broker).await?;
            match self.open_remote_link_on(&conn, setup, server_command).await {
                // Full, not broken: the cache passes this one over now, so
                // asking again lands on a connection with room, or a new one.
                // A connection dialled just for this that refuses its very
                // first sessions will refuse the next one too.
                Err(e) if conn.is_saturated() && reused && retries < MAX_SATURATED_RETRIES => {
                    retries += 1;
                    log::info!(
                        "ssh {:?}: this connection is at the server's session limit ({e}); \
                         trying another",
                        conn.key()
                    );
                }
                result => return result.map(|link| (link, conn)),
            }
        }
    }

    async fn open_remote_link_on(
        &self,
        conn: &Arc<SshConnection>,
        setup: &RouteSetup,
        server_command: Option<&str>,
    ) -> anyhow::Result<RemoteLink> {
        // Whether the server below comes from this connection's note rather
        // than from asking: the note outlives the server it names when that
        // server dies with the link still up.
        let from_note = conn.remembered_server().is_some();
        let installed = {
            let install_conn = conn.clone();
            setup
                .blocking(move || crate::daemon::install::ensure_remote_server(&install_conn))
                .await??
        };

        let base = match server_command {
            Some(explicit) => explicit.to_string(),
            None => crate::daemon::install::server_stdio_command(&installed),
        };
        let command = setup.channel.bridge_command(&base);

        let entry = match setup.channel {
            RouteChannel::Pane => RemoteEntry::SessionExec {
                command: command.clone(),
            },
            RouteChannel::Control => match remote_link::fixed_entry(&installed, &command) {
                Some(entry) => entry,
                None => {
                    conn.remote_entry_or_init(|| async {
                        let env = probe_remote_env(conn).await;
                        let socket = env.as_ref().and_then(remote_link::remote_control_socket);
                        remote_link::choose_entry(socket.as_deref(), true, &command)
                    })
                    .await
                }
            },
        };

        if let RemoteEntry::StreamLocal { socket } = &entry {
            let mut opened = conn.open_direct_streamlocal(socket).await;
            if from_note && matches!(opened, Err(russh::Error::ChannelOpenFailure(_))) {
                // Nothing is listening where the note said a server was: it
                // exited, or the host rebooted, while this connection stayed
                // up. Asking again starts it; falling straight back to a
                // per-link `--stdio` server would leave the machine without
                // the daemon that keeps its panes alive.
                log::info!(
                    "ssh {:?}: nothing answers on {socket}; proving the server again",
                    conn.key()
                );
                let install_conn = conn.clone();
                let reproved = setup
                    .blocking(move || {
                        crate::daemon::install::forget_remote_server(&install_conn);
                        crate::daemon::install::ensure_remote_server(&install_conn)
                    })
                    .await
                    .and_then(|proved| proved);
                // A re-prove that fails still leaves the `--stdio` fallback
                // below, which is where this link went before it asked at all.
                match reproved {
                    Ok(_) => opened = conn.open_direct_streamlocal(socket).await,
                    Err(e) => log::warn!(
                        "ssh {:?}: proving the server again failed ({e})",
                        conn.key()
                    ),
                }
            }
            match opened {
                Ok(channel) => return Ok(RemoteLink::stream_local(channel)),
                Err(e) => {
                    log::info!(
                        "ssh {:?}: direct-streamlocal to {socket} refused ({e}); \
                         falling back to `{command}`",
                        conn.key()
                    );
                    conn.set_remote_entry(remote_link::choose_entry(Some(socket), false, &command))
                        .await;
                }
            }
        }

        let channel = conn
            .open_session_channel()
            .await
            .map_err(|e| anyhow::anyhow!("open remote workspace channel failed: {e}"))?;
        channel
            .exec(false, command.as_bytes())
            .await
            .map_err(|e| anyhow::anyhow!("exec `{command}` on the remote failed: {e}"))?;
        Ok(RemoteLink::session_exec(channel))
    }

    pub async fn restart_remote_server(
        &self,
        spec: &NativeSshSpec,
        setup: &RouteSetup,
    ) -> anyhow::Result<()> {
        let (conn, _reused) = self.open_connection(spec, &setup.broker).await?;
        setup
            .blocking(move || crate::daemon::install::restart_remote_daemon(&conn))
            .await??;
        Ok(())
    }

    pub async fn replace_remote_server(
        &self,
        spec: &NativeSshSpec,
        setup: &RouteSetup,
    ) -> anyhow::Result<()> {
        let (conn, _reused) = self.open_connection(spec, &setup.broker).await?;
        setup
            .blocking(move || crate::daemon::install::replace_remote_server(&conn))
            .await??;
        Ok(())
    }

    pub async fn update_remote_server(
        &self,
        spec: &NativeSshSpec,
        setup: &RouteSetup,
    ) -> anyhow::Result<()> {
        let (conn, _reused) = self.open_connection(spec, &setup.broker).await?;
        setup
            .blocking(move || crate::daemon::install::update_remote_server(&conn))
            .await??;
        Ok(())
    }

    pub fn open_remote_link_blocking(
        &self,
        spec: &NativeSshSpec,
        setup: &RouteSetup,
        server_command: Option<&str>,
    ) -> anyhow::Result<(RemoteLink, Arc<SshConnection>)> {
        self.runtime
            .block_on(self.open_remote_link(spec, setup, server_command))
    }

    /// Forget the connection this key was serving, keeping the slot that
    /// serves it.
    ///
    /// The slot is not bookkeeping: it has the lock every dial to this host
    /// queues on, and that is what makes one reconnect ask for a
    /// password once instead of once per pane. Removing the entry threw that
    /// away. A dropped link takes every pane on it down together, so all of
    /// them reach the dead-reuse branch in `run_session` at the same moment;
    /// the first to evict left the map empty, the next `open_connection`
    /// inserted a brand-new mutex, and the pane behind it evicted *that* one —
    /// the one a dial was already holding — and inserted another. Each pane
    /// ended up queueing on a mutex of its own, so each ran its own handshake
    /// and raised its own password prompt: answer one, the connection comes up,
    /// and the next prompt is still on screen with more behind it (#820).
    ///
    /// So the entry stays for the life of the process and only what it points
    /// at is dropped. That is what the map already looks like in the ordinary
    /// case — nothing else has ever removed an entry, and `routes()` reports a
    /// slot whose connection is gone as disconnected rather than omitting it.
    ///
    /// A dial that is under way is not disturbed: it has the slot's other lock,
    /// and files the connection it makes once it has one.
    fn evict_connection(&self, key: &ConnectionKey) {
        let slot = self.conns.lock().unwrap().get(key).cloned();
        if let Some(slot) = slot {
            slot.pool().prune();
        }
    }

    pub fn routes(&self) -> Vec<crate::daemon::control::RouteInfo> {
        let conns = self.conns.lock().unwrap();
        let mut routes: Vec<_> = conns
            .iter()
            .map(|(key, slot)| {
                // A dial holds the lock right now. Busy is not down — and
                // callers act on this: the CLI's `-m <machine>` refuses to
                // route over a link it is told is down, while one that is
                // being made is there for whoever queues behind the dial. The
                // lock is kept for the look at the pool, so that a dial cannot
                // end in between and its connection be missed.
                let connected = match slot.dial.try_lock() {
                    Ok(_nobody_dials) => slot.pool().any_live(),
                    Err(_) => true,
                };
                crate::daemon::control::RouteInfo {
                    key: key.as_str().to_string(),
                    kind: "ssh".to_string(),
                    connected,
                }
            })
            .collect();
        routes.sort_by(|a, b| a.key.cmp(&b.key));
        routes
    }

    /// The bootstrap for a new session on `conn`, starting in `start_dir` on
    /// the far host. What is cached per connection is the probed shell only:
    /// the start directory belongs to the pane being dialled, not the host.
    async fn remote_bootstrap(
        &self,
        conn: &Arc<SshConnection>,
        start_dir: Option<&str>,
    ) -> Option<String> {
        let key = conn.key();
        let over = (key.clone(), conn.host_keys().clone());
        let cached = { self.probes.lock().unwrap().get(&over).cloned() };
        let probed = match cached {
            Some(hit) => hit,
            None => {
                let probed = probe_remote_shell(conn).await;
                match &probed {
                    Some((shell, path)) => {
                        log::debug!("ssh {key:?}: remote shell {shell:?} at {path}")
                    }
                    None => log::debug!("ssh {key:?}: no remote shell integration"),
                }
                // A probe the link would not carry says nothing about the
                // shell. Remembered, its nothing would keep integration off
                // this host for the rest of the run, fresh links included.
                if probed.is_some() || (conn.is_alive() && !conn.is_saturated()) {
                    self.probes.lock().unwrap().insert(over, probed.clone());
                }
                probed
            }
        };
        probed.map(|(shell, path)| remote::bootstrap_command(shell, &path, start_dir))
    }

    fn open_connection<'a>(
        &'a self,
        spec: &'a NativeSshSpec,
        broker: &'a Arc<PromptBroker>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<(Arc<SshConnection>, bool)>> + Send + 'a>> {
        self.open_connection_reusing(spec, broker, true)
    }

    /// `reuse` is what separates opening a session from testing one. A session
    /// is glad to ride an existing connection; a test that did would report on
    /// the credentials that connection was made with, not the ones in the form
    /// — a password typed wrong would come back green. So a test dials its own
    /// and leaves the cache to the sessions.
    ///
    /// It leaves the lock on dialling alone too. That is held for the whole
    /// handshake, so a test that took it would stall every Connect to the same
    /// host behind a connection it is not going to leave them — and, waiting
    /// its turn behind a session already dialling, would spend its own budget
    /// on the queue and come back "connection timed out" about a host that
    /// answers fine.
    fn open_connection_reusing<'a>(
        &'a self,
        spec: &'a NativeSshSpec,
        broker: &'a Arc<PromptBroker>,
        reuse: bool,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<(Arc<SshConnection>, bool)>> + Send + 'a>> {
        Box::pin(async move {
            let key = ConnectionKey::from_spec(spec);
            let slot: Option<ConnSlot> = reuse.then(|| {
                let mut map = self.conns.lock().unwrap();
                map.entry(key.clone()).or_default().clone()
            });
            // Until this returns, however it does: what it dials is filed by
            // then, for whoever is next.
            let _dialling = match &slot {
                Some(slot) => {
                    let asked = HostKeyChecks::asked_by(spec);
                    // Before it gets in line: the dial that is under way may be
                    // for a profile that has no use for one that is there.
                    let usable = || slot.pool().usable(&asked);
                    if let Some(conn) = usable() {
                        return Ok((conn, true));
                    }
                    let dialling = slot.dial.lock().await;
                    if let Some(conn) = usable() {
                        return Ok((conn, true));
                    }
                    let (full, unchecked) = slot.pool().unusable(&asked);
                    if full + unchecked > 0 {
                        log::info!(
                            "ssh {key:?}: dialling another connection beside {full} at the \
                             server's session limit and {unchecked} without a host key check \
                             that is asked for"
                        );
                    }
                    Some(dialling)
                }
                None => None,
            };

            let jump = match jump_of(spec) {
                Some(jump_spec) => {
                    let hop = connect::jump_hop(jump_spec);
                    Some(self.open_connection(&hop, broker).await?.0)
                }
                None => None,
            };
            let host_keys =
                HostKeyChecks::with_way(spec, jump.as_ref().map(|conn| conn.host_keys().clone()));

            let _questions = EndsWithDial(broker);
            let budget = spec
                .connect_timeout_s
                .filter(|v| *v > 0)
                .map(|v| Duration::from_secs(u64::from(v)))
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
            let remote_forwards = RemoteForwardTable::default();
            let agent = AgentForwarding::new(self.auth_limits.agent_connect);
            let host_key_rejection = Arc::new(Mutex::new(None));
            let handler = ClientHandler {
                host: spec.host.clone(),
                port: spec.port,
                verify_host_keys: spec.verify_host_keys,
                skip_banner: spec.skip_banner,
                broker: broker.clone(),
                remote_forwards: remote_forwards.clone(),
                agent: agent.clone(),
                host_key_rejection: Arc::clone(&host_key_rejection),
            };
            // Set once the transport is up, so a timeout can say whether the
            // host never answered or answered and then stalled mid-handshake
            // (a path that drops large packets looks exactly like that).
            let transport_up = std::sync::atomic::AtomicBool::new(false);
            let handshake = async {
                let transport = connect::build_transport(spec, jump).await?;
                transport_up.store(true, std::sync::atomic::Ordering::Relaxed);
                // Dropping this future before the handshake finishes drops
                // `cut`, which ends the session russh has already spawned.
                let (transport, cut) = connect::cuttable(transport);
                let config = connect::build_config(spec);
                let handle = russh::client::connect_stream(config, transport, handler)
                    .await
                    .map_err(
                        |e| match host_key_rejection.lock().ok().and_then(|r| r.clone()) {
                            Some(reason) => anyhow::anyhow!(reason),
                            None => anyhow::anyhow!("ssh handshake failed: {e}"),
                        },
                    )?;
                cut.keep();
                Ok::<_, anyhow::Error>(handle)
            };
            let mut handle = match broker.within(budget, handshake).await {
                Some(handshake) => handshake?,
                None if transport_up.load(std::sync::atomic::Ordering::Relaxed) => {
                    return Err(anyhow::anyhow!(
                        "connection timed out: {}:{} accepted the connection \
                         but the SSH handshake never finished",
                        spec.host,
                        spec.port
                    ));
                }
                None => return Err(anyhow::anyhow!("connection timed out")),
            };

            broker.status(SshPhase::Authenticating);
            auth::authenticate(&mut handle, spec, broker, &self.auth_limits)
                .await
                .map_err(anyhow::Error::msg)?;

            let conn = SshConnection::new(handle, key, host_keys, remote_forwards, agent);
            if let Some(slot) = &slot {
                slot.pool().add(&conn);
            }
            Ok((conn, false))
        })
    }
}

type StartedShell = (
    CommandChannel,
    Arc<SshConnection>,
    Result<Option<AgentOnLoan<'static>>, String>,
);

/// Takes back what a dial asked when the dial ends without an answer. The
/// question about the host key is asked by the session task russh spawned,
/// which outlives a dropped dial and holds the connection open while it waits.
struct EndsWithDial<'a>(&'a PromptBroker);

impl Drop for EndsWithDial<'_> {
    fn drop(&mut self) {
        self.0.cancel_pending();
    }
}

/// A broker that answers every prompt with "cancelled" the moment it is asked,
/// and remembers what the first ask was for.
///
/// It answers from inside its own emit closure, which works because
/// [`PromptBroker::prompt`] files the waiting sender before it emits — so the
/// reply lands on a channel that is already there, and nothing waits out the
/// two-minute prompt timeout or the fifteen-second delivery window.
fn declining_broker(asked: Arc<Mutex<Option<SshTestNeed>>>) -> Arc<PromptBroker> {
    let back: Arc<OnceLock<Weak<PromptBroker>>> = Arc::new(OnceLock::new());
    let emit_back = Arc::clone(&back);
    let broker = PromptBroker::new(Box::new(move |msg| {
        let crate::daemon::protocol::DaemonMsg::AuthPrompt { request_id, prompt } = msg else {
            // Status and banner frames are not questions; drop them.
            return true;
        };
        let need = match prompt {
            AuthPromptKind::Password { .. } => SshTestNeed::Password,
            AuthPromptKind::KeyPassphrase { .. } => SshTestNeed::KeyPassphrase,
            AuthPromptKind::KeyboardInteractive { .. } => SshTestNeed::KeyboardInteractive,
            AuthPromptKind::HostKeyUnknown { .. } => SshTestNeed::HostKeyDecision,
            AuthPromptKind::HostKeyChanged { .. } => SshTestNeed::HostKeyChanged,
            // Delivered with request_id 0 and never waited on.
            AuthPromptKind::Banner { .. } => return true,
        };
        if let Ok(mut slot) = asked.lock() {
            slot.get_or_insert(need);
        }
        if let Some(broker) = emit_back.get().and_then(Weak::upgrade) {
            broker.deliver(request_id, AuthResponse::Cancelled);
        }
        true
    }));
    let _ = back.set(Arc::downgrade(&broker));
    broker
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const PROBE_OUTPUT_LIMIT: usize = 8 * 1024;

async fn probe_remote_shell(conn: &SshConnection) -> Option<(remote::RemoteShell, String)> {
    let mut channel = conn.open_command_channel().await.ok()?;
    tokio::time::timeout(PROBE_TIMEOUT, channel.exec(true, remote::PROBE_COMMAND))
        .await
        .ok()?
        .ok()?;

    let mut out: Vec<u8> = Vec::new();
    let collect = async {
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    out.extend_from_slice(&data);
                    if out.len() >= PROBE_OUTPUT_LIMIT {
                        break;
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(PROBE_TIMEOUT, collect).await;

    let out = String::from_utf8_lossy(&out);
    if remote::probe_answered_by_cmd(&out) {
        log::debug!(
            "ssh {:?}: default shell is cmd.exe, left as it is",
            conn.key()
        );
    }
    remote::parse_probe(&out)
}

async fn probe_remote_env(conn: &SshConnection) -> Option<remote_link::RemoteEnv> {
    let mut channel = conn.open_command_channel().await.ok()?;
    tokio::time::timeout(
        PROBE_TIMEOUT,
        channel.exec(true, remote_link::REMOTE_ENV_PROBE),
    )
    .await
    .ok()?
    .ok()?;

    let mut out: Vec<u8> = Vec::new();
    let collect = async {
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                    out.extend_from_slice(&data);
                    if out.len() >= PROBE_OUTPUT_LIMIT {
                        break;
                    }
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
    };
    let _ = tokio::time::timeout(PROBE_TIMEOUT, collect).await;

    let env = remote_link::RemoteEnv::parse_probe(&String::from_utf8_lossy(&out));
    (env != remote_link::RemoteEnv::default()).then_some(env)
}

fn sane_terminal_modes() -> Vec<(Pty, u32)> {
    vec![
        (Pty::ISIG, 1),
        (Pty::ICANON, 1),
        (Pty::ECHO, 1),
        (Pty::ECHOE, 1),
        (Pty::ECHOK, 1),
        (Pty::ICRNL, 1),
        (Pty::OPOST, 1),
        (Pty::ONLCR, 1),
        (Pty::TTY_OP_ISPEED, 38400),
        (Pty::TTY_OP_OSPEED, 38400),
    ]
}

#[cfg(test)]
mod tests {
    use super::test_support::{Exec, FakeSshd, base_spec};
    use super::*;
    use crate::daemon::protocol::{SshAuthMode, SshProxy};

    /// A manager of its own, so nothing here touches the global cache. Its
    /// runtime hosts the fake server and the connection under test.
    fn manager() -> SshManager {
        SshManager {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test runtime"),
            conns: Mutex::new(HashMap::new()),
            forwards: SshForwardRegistry::default(),
            probes: Mutex::new(HashMap::new()),
            auth_limits: AuthLimits::default(),
        }
    }

    fn remembers(mgr: &SshManager, conn: &SshConnection) -> bool {
        let over = (conn.key().clone(), conn.host_keys().clone());
        mgr.probes.lock().unwrap().contains_key(&over)
    }

    #[test]
    fn a_probe_the_link_would_not_carry_is_not_remembered() {
        let mgr = manager();
        mgr.runtime.block_on(async {
            let sshd = FakeSshd::connect(Exec::Hangs, Some(0)).await;
            assert!(mgr.remote_bootstrap(&sshd.conn, None).await.is_none());
            assert!(
                sshd.conn.is_saturated(),
                "a refused session marks the link full"
            );
            assert!(
                !remembers(&mgr, &sshd.conn),
                "the next session, on a fresh link, must ask again"
            );
        });
    }

    #[test]
    fn a_probe_answered_with_no_integration_is_remembered() {
        let mgr = manager();
        mgr.runtime.block_on(async {
            let sshd = FakeSshd::connect(Exec::Exits, None).await;
            assert!(mgr.remote_bootstrap(&sshd.conn, None).await.is_none());
            assert!(sshd.conn.is_alive());
            assert!(remembers(&mgr, &sshd.conn));
            sshd.wait_for_closed(1).await;
            assert_eq!(sshd.opened(), 1);
        });
    }

    #[test]
    fn connection_key_distinguishes_user_host_port_and_proxy() {
        let a = ConnectionKey::from_spec(&base_spec());
        let mut b = base_spec();
        b.user = "other".into();
        assert_ne!(a, ConnectionKey::from_spec(&b));

        let mut c = base_spec();
        c.proxy = SshProxy::Socks {
            host: "p".into(),
            port: 1080,
        };
        assert_ne!(a, ConnectionKey::from_spec(&c));

        assert_eq!(a, ConnectionKey::from_spec(&base_spec()));
    }

    #[test]
    fn the_key_string_names_the_whole_chain() {
        assert_eq!(ConnectionKey::from_spec(&base_spec()).as_str(), "u@h:22");

        let mut jumped = base_spec();
        let mut bastion = base_spec();
        bastion.host = "bastion".into();
        jumped.jump = Some(Box::new(bastion));
        assert_eq!(
            ConnectionKey::from_spec(&jumped).as_str(),
            "u@h:22|jump:u@bastion:22"
        );
    }

    /// What a profile that has the check turned off asks for.
    fn no_check() -> HostKeyChecks {
        HostKeyChecks(vec![false])
    }

    /// Nothing in here but the machine and the way to it: links are listed and
    /// told apart by this text, also by an app or a CLI of another version.
    #[test]
    fn the_key_does_not_say_whether_the_host_key_is_checked() {
        let mut unchecked = base_spec();
        unchecked.verify_host_keys = false;
        assert_eq!(
            ConnectionKey::from_spec(&unchecked),
            ConnectionKey::from_spec(&base_spec())
        );
    }

    #[test]
    fn a_connection_will_do_when_each_host_was_checked_that_has_to_be() {
        let checks = |of: &[bool]| HostKeyChecks(of.to_vec());
        for (done, asked, will_do) in [
            (&[true][..], &[true][..], true),
            (&[true], &[false], true),
            (&[false], &[false], true),
            (&[false], &[true], false),
            (&[true, false], &[true, false], true),
            (&[true, false], &[true, true], false),
            (&[false, true], &[true, true], false),
            (&[false, true], &[true, false], false),
            (&[true, true], &[false, true], true),
        ] {
            assert_eq!(
                checks(done).cover(&checks(asked)),
                will_do,
                "{done:?} for {asked:?}"
            );
        }
    }

    /// The dial leaves the jump host out behind a ProxyCommand, and behind
    /// nothing else.
    #[test]
    fn only_the_hosts_that_are_dialled_count() {
        let mut spec = base_spec();
        let mut bastion = base_spec();
        bastion.verify_host_keys = false;
        spec.jump = Some(Box::new(bastion));
        let asked = |proxy: SshProxy| {
            let mut spec = spec.clone();
            spec.proxy = proxy;
            HostKeyChecks::asked_by(&spec).0
        };
        let (host, port) = ("p".to_string(), 1080);
        assert_eq!(asked(SshProxy::None), [true, false]);
        assert_eq!(asked(SshProxy::Command("nc %h %p".into())), [true]);
        let http = SshProxy::Http {
            host: host.clone(),
            port,
        };
        assert_eq!(asked(http), [true, false]);
        assert_eq!(asked(SshProxy::Socks { host, port }), [true, false]);
    }

    fn bare_manager() -> SshManager {
        SshManager {
            runtime: tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("build test runtime"),
            conns: Mutex::new(HashMap::new()),
            forwards: SshForwardRegistry::default(),
            probes: Mutex::new(HashMap::new()),
            auth_limits: AuthLimits::default(),
        }
    }

    /// #820. Eviction drops the connection and keeps the slot, because the
    /// slot is what every dial to this host queues on. Handing the next dial a
    /// mutex of its own is what turned one reconnect into one password prompt
    /// per pane.
    #[test]
    fn evict_connection_empties_the_slot_without_replacing_it() {
        let mgr = bare_manager();
        let key = ConnectionKey::from_spec(&base_spec());
        let slot: ConnSlot = ConnSlot::default();
        mgr.conns.lock().unwrap().insert(key.clone(), slot.clone());

        mgr.evict_connection(&key);

        let held = mgr.conns.lock().unwrap().get(&key).cloned();
        let held = held.expect("the slot every dial queues on must survive an eviction");
        assert!(
            Arc::ptr_eq(&held, &slot),
            "the next dial has to wait on the same mutex the last one used, \
             or two panes coming back from one dropped link each raise their \
             own password prompt"
        );
        assert!(
            held.pool().usable(&no_check()).is_none(),
            "what the slot pointed at is gone, so the next dial does not reuse it"
        );
    }

    /// The dead connection goes, and somebody who is dialling goes on doing so
    /// in the same slot, with the rest of the line behind them.
    #[test]
    fn evict_connection_does_not_disturb_a_dial() {
        let mgr = manager();
        mgr.runtime.block_on(async {
            let dead = FakeSshd::connect(Exec::Hangs, None).await;
            let key = dead.conn.key().clone();
            let slot = ConnSlot::default();
            slot.pool().add(&dead.conn);
            mgr.conns.lock().unwrap().insert(key.clone(), slot.clone());

            let _dialling = slot.dial.try_lock().expect("nobody else does");
            dead.conn.mark_dead();
            mgr.evict_connection(&key);

            let held = mgr.conns.lock().unwrap().get(&key).cloned();
            assert!(held.is_some_and(|held| Arc::ptr_eq(&held, &slot)));
            assert!(slot.dial.try_lock().is_err(), "the next one waits");
            assert!(slot.pool().conns.is_empty());
        });
    }

    #[test]
    fn routes_names_each_held_connection_with_its_liveness() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build test runtime");
        let mgr = SshManager {
            runtime,
            conns: Mutex::new(HashMap::new()),
            forwards: SshForwardRegistry::default(),
            probes: Mutex::new(HashMap::new()),
            auth_limits: AuthLimits::default(),
        };
        assert!(mgr.routes().is_empty());

        let mut other = base_spec();
        other.host = "build-box".into();
        for spec in [&base_spec(), &other] {
            mgr.conns
                .lock()
                .unwrap()
                .insert(ConnectionKey::from_spec(spec), ConnSlot::default());
        }

        let routes = mgr.routes();
        let keys: Vec<&str> = routes.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["u@build-box:22", "u@h:22"],
            "every held connection is listed, in a stable order"
        );
        for route in &routes {
            assert_eq!(route.kind, "ssh");
            assert!(
                !route.connected,
                "a dropped connection must read as disconnected, not vanish"
            );
        }
    }

    #[test]
    fn a_busy_link_reads_as_connected_rather_than_down() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build test runtime");
        let mgr = SshManager {
            runtime,
            conns: Mutex::new(HashMap::new()),
            forwards: SshForwardRegistry::default(),
            probes: Mutex::new(HashMap::new()),
            auth_limits: AuthLimits::default(),
        };
        let slot: ConnSlot = ConnSlot::default();
        mgr.conns
            .lock()
            .unwrap()
            .insert(ConnectionKey::from_spec(&base_spec()), slot.clone());

        // Someone is dialling, and has nothing to show for it yet.
        let _busy = slot
            .dial
            .try_lock()
            .expect("nobody else dials in this test");

        let routes = mgr.routes();
        assert_eq!(routes.len(), 1, "a busy link must still be listed");
        assert!(
            routes[0].connected,
            "a link that is being dialled is busy, not down — calling it \
             down makes `tty7 -m <machine>` refuse to route over a live connection"
        );
    }

    /// A workspace with more panes than the server's `MaxSessions` fills its
    /// first connection. The pool has to hand the next pane the connection
    /// with room rather than the full one — and must not drop the full one,
    /// which is carrying every pane that fit.
    #[tokio::test]
    async fn a_full_connection_is_passed_over_for_one_with_room() {
        let full = FakeSshd::connect(Exec::Hangs, Some(1)).await;
        let roomy = FakeSshd::connect(Exec::Hangs, None).await;
        let _pane = full
            .conn
            .open_session_channel()
            .await
            .expect("the one slot");
        assert!(full.conn.open_session_channel().await.is_err());

        let mut pool = ConnPool::default();
        pool.add(&full.conn);
        pool.add(&roomy.conn);

        let picked = pool
            .usable(&no_check())
            .expect("the second connection has room");
        assert!(Arc::ptr_eq(&picked, &roomy.conn));
        assert_eq!(pool.live().count(), 2, "the full one stays in the pool");
        assert!(pool.any_live(), "and the machine still reads as connected");
    }

    /// Room is no reason to hand out a connection that was made without the
    /// check a profile asks for.
    #[tokio::test]
    async fn an_unchecked_connection_with_room_is_passed_over_too() {
        let unchecked = FakeSshd::connect(Exec::Hangs, None).await;
        let mut pool = ConnPool::default();
        pool.add(&unchecked.conn);
        assert!(pool.usable(&no_check()).is_some());
        assert!(pool.usable(&HostKeyChecks(vec![true])).is_none());
    }

    /// Only full connections: nothing to hand out, so the caller dials one
    /// more — but the machine is not down.
    #[tokio::test]
    async fn a_pool_of_full_connections_asks_for_another_without_reading_as_down() {
        let full = FakeSshd::connect(Exec::Hangs, Some(0)).await;
        assert!(full.conn.open_session_channel().await.is_err());

        let mut pool = ConnPool::default();
        pool.add(&full.conn);
        assert!(pool.usable(&no_check()).is_none());
        assert!(pool.any_live());
    }

    #[tokio::test]
    async fn a_dead_connection_leaves_the_pool() {
        let gone = FakeSshd::connect(Exec::Hangs, None).await;
        let kept = FakeSshd::connect(Exec::Hangs, None).await;
        let mut pool = ConnPool::default();
        pool.add(&gone.conn);
        pool.add(&kept.conn);

        gone.conn.mark_dead();
        pool.prune();
        assert_eq!(pool.conns.len(), 1);
        assert!(Arc::ptr_eq(&pool.usable(&no_check()).unwrap(), &kept.conn));
    }

    #[test]
    fn connection_key_includes_jump_chain() {
        let mut with_jump = base_spec();
        with_jump.jump = Some(Box::new(base_spec()));
        assert_ne!(
            ConnectionKey::from_spec(&base_spec()),
            ConnectionKey::from_spec(&with_jump)
        );
    }

    /// A server that accepts, sends its id, and then never answers key
    /// exchange: what a path that drops large packets looks like from here.
    /// russh has already spawned the session by then, so giving up on the
    /// dial must still close the connection, not leave it established
    /// behind every retry.
    #[test]
    fn a_handshake_that_times_out_closes_its_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mgr = manager();
        mgr.runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                sock.write_all(b"SSH-2.0-stalls\r\n").await.unwrap();
                let mut buf = [0u8; 4096];
                // Read whatever the client sends until it hangs up.
                while sock.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            });

            let mut spec = base_spec();
            spec.host = "127.0.0.1".into();
            spec.port = port;
            spec.connect_timeout_s = Some(1);
            let broker = PromptBroker::new(Box::new(|_| true));
            let err = match mgr.open_connection_reusing(&spec, &broker, false).await {
                Ok(_) => panic!("a server that never finishes key exchange connected"),
                Err(e) => e.to_string(),
            };
            assert!(
                err.contains("SSH handshake never finished"),
                "the timeout says the host answered and then stalled: {err}"
            );

            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .expect("the abandoned session still holds the connection open")
                .unwrap();
        });
    }

    #[test]
    #[ignore = "requires a live SSH server and local GSSAPI credentials"]
    fn live_gssapi_connects_and_opens_a_channel() {
        let host = std::env::var("TTY7_LIVE_SSH_HOST").expect("TTY7_LIVE_SSH_HOST");
        let user = std::env::var("TTY7_LIVE_SSH_USER").expect("TTY7_LIVE_SSH_USER");
        let port = std::env::var("TTY7_LIVE_SSH_PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(22);

        let mut spec = base_spec();
        spec.host = host;
        spec.user = user;
        spec.port = port;
        spec.auth_mode = SshAuthMode::Gssapi;
        spec.connect_timeout_s = Some(10);
        spec.verify_host_keys = false;

        let manager = SshManager::global();
        let broker = PromptBroker::new(Box::new(|_| true));
        manager.runtime.block_on(async {
            let (conn, reused) = manager
                .open_connection(&spec, &broker)
                .await
                .expect("native GSSAPI connection");
            assert!(!reused);
            conn.open_session_channel()
                .await
                .expect("open session channel");
            conn.mark_dead();
            manager.evict_connection(conn.key());
        });
    }

    /// The broker a connection test hands the handshake. If it ever waited for
    /// a real answer, a test against a password host would sit there for two
    /// minutes with a spinner on it; it has to come back at once, and it has to
    /// say which question it turned down.
    #[test]
    fn a_test_broker_declines_every_prompt_at_once_and_remembers_what_was_asked() {
        let asked = Arc::new(Mutex::new(None));
        let broker = declining_broker(Arc::clone(&asked));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");

        let answer = rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(1),
                broker.prompt(AuthPromptKind::Password {
                    user: "u".into(),
                    host: "h".into(),
                }),
            )
            .await
        });
        assert_eq!(
            answer,
            Ok(AuthResponse::Cancelled),
            "a prompt nobody can answer is declined, not waited on"
        );
        assert_eq!(*asked.lock().unwrap(), Some(SshTestNeed::Password));

        // The first question is the one worth reporting: a host key that has to
        // be reviewed is why the password was never reached.
        let answer = rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(1),
                broker.prompt(AuthPromptKind::KeyboardInteractive {
                    name: "2FA".into(),
                    instructions: String::new(),
                    prompts: vec![],
                    stored_rejected: false,
                }),
            )
            .await
        });
        assert_eq!(answer, Ok(AuthResponse::Cancelled));
        assert_eq!(*asked.lock().unwrap(), Some(SshTestNeed::Password));

        // A banner is not a question; it must not be mistaken for one.
        let fresh = Arc::new(Mutex::new(None));
        let quiet = declining_broker(Arc::clone(&fresh));
        quiet.banner("welcome".into());
        assert_eq!(*fresh.lock().unwrap(), None);
    }
}
