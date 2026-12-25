//! An SSH server in the test process, for what `FakeRemote` cannot see.
//!
//! The install layer's fake answers `RemoteOps` calls without a wire, so
//! whether the channels behind those calls are ever closed — what sshd's
//! `MaxSessions` counts — was outside every test. This server takes one
//! connection, accepts session channels up to a limit, answers `exec` the way
//! the test asks, and counts what the client opened and closed.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, ChannelOpenHandle, Session};
use russh::{Channel, ChannelId, ChannelOpenFailure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::daemon::protocol::{NativeSshSpec, SshAuthMode, SshProxy};

use super::agent::AgentForwarding;
use super::broker::PromptBroker;
use super::forward::RemoteForwardTable;
use super::handler::ClientHandler;
use super::test_files::RemoteFiles;
use super::{ConnectionKey, HostKeyChecks, SshConnection};

/// How the server answers an `exec` request.
#[derive(Clone, Copy)]
pub(crate) enum Exec {
    /// Success, a line of output, exit status 0, EOF and CLOSE: a command
    /// that ran and finished, after which the server closes first.
    Exits,
    /// Success and nothing more: a command that never finishes. The server
    /// never closes, so only the client can.
    Hangs,
}

/// How the server answers a request for the `sftp` subsystem.
#[derive(Clone)]
pub(crate) enum Subsystem {
    /// A working SFTP server behind the channel.
    Sftp,
    /// One that has files.
    Files(RemoteFiles),
    /// CHANNEL_FAILURE: sshd with no `Subsystem sftp` line.
    Refused,
    /// [`Self::Refused`] the first time, and then [`Self::Files`].
    RefusedOnce(RemoteFiles),
    /// Success, then the program behind it exits without a byte: a
    /// `Subsystem` line naming an sftp-server that is not installed.
    Exits,
    /// Success, then this text ahead of anything SFTP: a shell startup file
    /// that prints on a non-interactive login.
    Prints(&'static [u8]),
}

#[derive(Default)]
struct Counts {
    opened: AtomicUsize,
    closed: AtomicUsize,
    refused: AtomicUsize,
}

struct Sshd {
    exec: Exec,
    subsystem: Subsystem,
    channels: HashMap<ChannelId, Channel<server::Msg>>,
    max_sessions: Option<usize>,
    /// How long the program behind a channel takes to end when that is closed.
    /// It is one of the sessions until then.
    ends_in: Duration,
    counts: Arc<Counts>,
    /// `Some` for a server that has stopped answering: each open is held
    /// here, neither accepted nor refused, the way a request sits when its
    /// reply can no longer get back.
    unanswered: Option<Vec<ChannelOpenHandle>>,
}

impl server::Handler for Sshd {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(held) = self.unanswered.as_mut() {
            held.push(reply);
            return Ok(());
        }
        let open = self
            .counts
            .opened
            .load(Ordering::SeqCst)
            .saturating_sub(self.counts.closed.load(Ordering::SeqCst));
        if self.max_sessions.is_some_and(|max| open >= max) {
            self.counts.refused.fetch_add(1, Ordering::SeqCst);
            // sshd's answer once MaxSessions are all taken.
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        }
        self.counts.opened.fetch_add(1, Ordering::SeqCst);
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match &self.subsystem {
            Subsystem::RefusedOnce(files) => {
                session.channel_failure(channel)?;
                self.subsystem = Subsystem::Files(files.clone());
            }
            Subsystem::Refused => session.channel_failure(channel)?,
            Subsystem::Exits => {
                session.channel_success(channel)?;
                session.exit_status_request(channel, 127)?;
                session.eof(channel)?;
                session.close(channel)?;
            }
            Subsystem::Prints(text) => {
                session.channel_success(channel)?;
                session.data(channel, *text)?;
            }
            Subsystem::Sftp => {
                session.channel_success(channel)?;
                if let Some(ch) = self.channels.remove(&channel) {
                    russh_sftp::server::run(ch.into_stream(), SftpServer).await;
                }
            }
            Subsystem::Files(files) => {
                session.channel_success(channel)?;
                if let Some(ch) = self.channels.remove(&channel) {
                    russh_sftp::server::run(ch.into_stream(), files.clone()).await;
                }
            }
        }
        Ok(())
    }

    /// Held the same way when the server has stopped answering — which, from
    /// the client's side, is indistinguishable from a server still waiting
    /// on its own connect to a target that drops SYNs.
    async fn channel_open_direct_tcpip(
        &mut self,
        _channel: Channel<server::Msg>,
        _host_to_connect: &str,
        _port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(held) = self.unanswered.as_mut() {
            held.push(reply);
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        if let Exec::Exits = self.exec {
            session.data(channel, &b"ok\n"[..])?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        session.data(channel, &b"$ "[..])?;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let (counts, ends_in) = (Arc::clone(&self.counts), self.ends_in);
        if ends_in.is_zero() {
            counts.closed.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
        tokio::spawn(async move {
            tokio::time::sleep(ends_in).await;
            counts.closed.fetch_add(1, Ordering::SeqCst);
        });
        Ok(())
    }
}

struct SftpServer;

impl russh_sftp::server::Handler for SftpServer {
    type Error = russh_sftp::protocol::StatusCode;

    fn unimplemented(&self) -> Self::Error {
        russh_sftp::protocol::StatusCode::OpUnsupported
    }
}

/// One connection to a server in this process, and what the server counted.
pub(crate) struct FakeSshd {
    pub(crate) conn: Arc<SshConnection>,
    counts: Arc<Counts>,
    server: server::Handle,
    network: watch::Sender<bool>,
}

/// Passes on what comes in, whenever `network` is there.
async fn pass_on(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    mut network: watch::Receiver<bool>,
) {
    let mut buf = [0u8; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        let gone = network.wait_for(|there| *there).await.is_err();
        if gone || to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

impl FakeSshd {
    pub(crate) async fn connect(exec: Exec, max_sessions: Option<usize>) -> FakeSshd {
        Self::start(exec, Subsystem::Sftp, max_sessions, Duration::ZERO, false).await
    }

    /// [`with_subsystem`](Self::with_subsystem) on a server that has room for
    /// `max_sessions`, and for the next one only after a moment.
    pub(crate) async fn with_room_for(max_sessions: usize, subsystem: Subsystem) -> FakeSshd {
        let ends_in = Duration::from_millis(50);
        Self::start(Exec::Hangs, subsystem, Some(max_sessions), ends_in, false).await
    }

    /// A server that answers the `sftp` subsystem request as `subsystem` says.
    pub(crate) async fn with_subsystem(subsystem: Subsystem) -> FakeSshd {
        Self::start(Exec::Hangs, subsystem, None, Duration::ZERO, false).await
    }

    /// A server that completes the handshake and then never answers a channel
    /// open: the connection stays up and nothing on it errors.
    pub(crate) async fn connect_unanswering() -> FakeSshd {
        Self::start(Exec::Hangs, Subsystem::Sftp, None, Duration::ZERO, true).await
    }

    async fn start(
        exec: Exec,
        subsystem: Subsystem,
        max_sessions: Option<usize>,
        ends_in: Duration,
        unanswering: bool,
    ) -> FakeSshd {
        let counts = Arc::new(Counts::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");

        let mut config = server::Config::default();
        config.inactivity_timeout = None;
        // Room for all a channel's window lets through: past this, russh stops
        // reading for every channel, which sshd does not when one program
        // hangs.
        config.channel_buffer_size = 1024;
        config
            .keys
            .push(PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])));
        let handler = Sshd {
            exec,
            subsystem,
            channels: HashMap::new(),
            max_sessions,
            ends_in,
            counts: Arc::clone(&counts),
            unanswered: unanswering.then(Vec::new),
        };
        let (started, server) = tokio::sync::oneshot::channel();
        let (network, there) = watch::channel(true);
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept the test client");
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let ((from_client, to_client), (from_server, to_server)) =
                    (tokio::io::split(socket), tokio::io::split(near));
                tokio::select! {
                    () = pass_on(from_client, to_server, there.clone()) => {}
                    () = pass_on(from_server, to_client, there) => {}
                }
            });
            let running = server::run_stream(Arc::new(config), far, handler)
                .await
                .expect("server handshake");
            let _ = started.send(running.handle());
            let _ = running.await;
        });

        let spec = spec_for(addr.port());
        let remote_forwards = RemoteForwardTable::default();
        let agent = AgentForwarding::new(Duration::from_secs(5));
        let handler = ClientHandler {
            host: spec.host.clone(),
            port: spec.port,
            verify_host_keys: false,
            skip_banner: true,
            broker: PromptBroker::new(Box::new(|_| true)),
            remote_forwards: remote_forwards.clone(),
            agent: agent.clone(),
            host_key_rejection: Arc::new(std::sync::Mutex::new(None)),
        };
        let mut handle =
            russh::client::connect(Arc::new(russh::client::Config::default()), addr, handler)
                .await
                .expect("client handshake");
        let auth = handle
            .authenticate_none("tester")
            .await
            .expect("auth round trip");
        assert!(auth.success(), "the fake accepts everyone");
        let key = ConnectionKey::from_spec(&spec);
        let host_keys = HostKeyChecks::asked_by(&spec);
        let conn = SshConnection::new(handle, key, host_keys, remote_forwards, agent);
        FakeSshd {
            conn,
            counts,
            server: server.await.expect("the server is running"),
            network,
        }
    }

    /// Whether anything gets through, in either direction. What is sent
    /// meanwhile arrives once it does again.
    pub(crate) fn network_is_there(&self, there: bool) {
        self.network.send_replace(there);
    }

    /// Ends the connection from the server's side.
    pub(crate) async fn hang_up(&self) {
        let _ = self
            .server
            .disconnect(
                russh::Disconnect::ByApplication,
                String::new(),
                String::new(),
            )
            .await;
    }

    /// Session channels the server accepted.
    pub(crate) fn opened(&self) -> usize {
        self.counts.opened.load(Ordering::SeqCst)
    }

    /// CHANNEL_CLOSEs the server received.
    pub(crate) fn closed(&self) -> usize {
        self.counts.closed.load(Ordering::SeqCst)
    }

    /// Session opens the server refused at its limit.
    pub(crate) fn refused(&self) -> usize {
        self.counts.refused.load(Ordering::SeqCst)
    }

    /// Waits for the server to have received `n` closes. A close sent on
    /// drop is queued for the client's session task, so it reaches the server
    /// a moment after the holder is gone, never before.
    pub(crate) async fn wait_for_closed(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.closed() < n {
            assert!(
                Instant::now() < deadline,
                "the server received {} of {n} closes",
                self.closed()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

pub(crate) fn base_spec() -> NativeSshSpec {
    NativeSshSpec {
        host: "h".into(),
        port: 22,
        user: "u".into(),
        auth_mode: SshAuthMode::Auto,
        identity_files: vec![],
        agent_forward: false,
        password: None,
        key_passphrases: None,
        proxy: SshProxy::None,
        jump: None,
        forwards: vec![],
        keepalive_interval_s: None,
        keepalive_count_max: None,
        connect_timeout_s: None,
        algorithms: Default::default(),
        x11: false,
        term: "xterm-256color".into(),
        verify_host_keys: true,
        accept_unchecked_link: false,
        skip_banner: false,
        shell_integration: true,
        remote_clipboard_write: false,
        login_script: vec![],
        display_name: None,
        profile_id: None,
    }
}

fn spec_for(port: u16) -> NativeSshSpec {
    let mut spec = base_spec();
    spec.host = "127.0.0.1".into();
    spec.port = port;
    spec.verify_host_keys = false;
    spec
}

/// What a password server was asked for, so a test can say not only what the
/// user was shown but what actually went out on the wire.
#[derive(Default)]
struct AuthCounts {
    passwords: AtomicUsize,
    kbdint: AtomicUsize,
}

/// A server that wants a password and offers `keyboard-interactive` as the
/// other way to hand it one, counting both.
///
/// This is the shape of the host in #820: OpenSSH with `PasswordAuthentication
/// yes` advertises both methods, and a client that treats them as two separate
/// questions asks the same person the same thing twice.
struct PasswordSshd {
    secret: String,
    counts: Arc<AuthCounts>,
}

impl PasswordSshd {
    fn reject() -> Auth {
        Auth::Reject {
            proceed_with_methods: Some(russh::MethodSet::from(
                &[
                    russh::MethodKind::Password,
                    russh::MethodKind::KeyboardInteractive,
                ][..],
            )),
            partial_success: false,
        }
    }
}

impl server::Handler for PasswordSshd {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Self::reject())
    }

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.counts.passwords.fetch_add(1, Ordering::SeqCst);
        match password == self.secret {
            true => Ok(Auth::Accept),
            false => Ok(Self::reject()),
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        self.counts.kbdint.fetch_add(1, Ordering::SeqCst);
        match response {
            // The opening request asks the question; only a client that got an
            // answer out of somebody comes back carrying one.
            None => Ok(Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            }),
            Some(_) => Ok(Self::reject()),
        }
    }
}

/// A client handle parked on a password server with not one authentication
/// method run yet, so a test can drive [`super::auth::authenticate`] itself.
pub(crate) struct PasswordFake {
    pub(crate) handle: russh::client::Handle<ClientHandler>,
    pub(crate) spec: NativeSshSpec,
    counts: Arc<AuthCounts>,
}

impl PasswordFake {
    pub(crate) async fn connect(secret: &str) -> PasswordFake {
        let counts = Arc::new(AuthCounts::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");

        let mut config = server::Config::default();
        config.inactivity_timeout = None;
        // Rejections are deliberately slow in the default config, and these
        // tests walk through several.
        config.auth_rejection_time = Duration::from_millis(0);
        config.auth_rejection_time_initial = Some(Duration::from_millis(0));
        config
            .keys
            .push(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let handler = PasswordSshd {
            secret: secret.to_string(),
            counts: Arc::clone(&counts),
        };
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept the test client");
            let running = server::run_stream(Arc::new(config), socket, handler)
                .await
                .expect("server handshake");
            let _ = running.await;
        });

        let spec = spec_for(addr.port());
        let handler = ClientHandler {
            host: spec.host.clone(),
            port: spec.port,
            verify_host_keys: false,
            skip_banner: true,
            broker: PromptBroker::new(Box::new(|_| true)),
            remote_forwards: RemoteForwardTable::default(),
            agent: AgentForwarding::new(Duration::from_secs(5)),
            host_key_rejection: Arc::new(std::sync::Mutex::new(None)),
        };
        let handle =
            russh::client::connect(Arc::new(russh::client::Config::default()), addr, handler)
                .await
                .expect("client handshake");
        PasswordFake {
            handle,
            spec,
            counts,
        }
    }

    /// `userauth` requests the server saw, per method.
    pub(crate) fn password_attempts(&self) -> usize {
        self.counts.passwords.load(Ordering::SeqCst)
    }

    pub(crate) fn kbdint_attempts(&self) -> usize {
        self.counts.kbdint.load(Ordering::SeqCst)
    }
}
