//! What a dial does when something it waits on never answers, or when the pane
//! it is for is closed: it ends, and lets go of the host for whoever is next in
//! line.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, MethodKind, MethodSet};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use super::auth::AuthLimits;
use super::broker::PromptBroker;
use super::test_files::RemoteFiles;
use super::test_support::base_spec;
use super::*;

/// Long past anything these tests wait for: reaching it is the failure.
const TOO_LONG: Duration = Duration::from_secs(20);

/// Limits no test gets to, for each to shorten the one it is about.
const FAR: AuthLimits = AuthLimits {
    whole: Duration::from_secs(600),
    agent_connect: Duration::from_secs(600),
    agent_list: Duration::from_secs(600),
    agent_sign: Duration::from_secs(600),
};

const SOON: Duration = Duration::from_millis(400);

/// The port a server forwards when the choice is its own.
const ITS_CHOICE: u16 = 40123;

fn manager(auth_limits: AuthLimits) -> &'static SshManager {
    Box::leak(Box::new(SshManager {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test runtime"),
        conns: Mutex::new(HashMap::new()),
        forwards: SshForwardRegistry::default(),
        probes: Mutex::new(HashMap::new()),
        auth_limits,
    }))
}

/// How a server lets people in, and where it stops answering.
#[derive(Clone, Default)]
struct Plan {
    /// This many connections, the first ones, get no answer to their
    /// authentication.
    mute: usize,
    /// How long the others wait for the first one.
    slow: Duration,
    /// What it takes to get in. Nothing at all when both are `None`.
    password: Option<&'static str>,
    key: Option<PublicKey>,
    /// What there is to see over SFTP. Without it, no answer to that.
    files: Option<RemoteFiles>,
    /// Room for this much input on each channel. With none, never for any.
    window: Option<u32>,
    /// Speaks without a cipher, so that what the server sends can be told
    /// apart on its way: `"room"` can be held then.
    in_the_clear: bool,
}

/// What the server has seen so far, in order.
#[derive(Default)]
struct Seen {
    events: Mutex<Vec<String>>,
    /// Connections taken, and how many of them the client has closed.
    taken: AtomicUsize,
    closed: AtomicUsize,
    /// What the server does not answer for now: `"open"`, `"exec"`,
    /// `"tunnel"`, `"remote forward"`, `"withdrawn"`; or `"room"`: it does not
    /// say that there is room for more input.
    held: Mutex<Option<&'static str>>,
    let_go: tokio::sync::Notify,
    /// The connection a remote forward was last asked for on.
    forwarding: Mutex<Option<russh::server::Handle>>,
    shells: Mutex<Vec<Shell>>,
    /// The server's side of each connection that got through its handshake.
    links: Mutex<Vec<russh::server::Handle>>,
}

/// A shell the server started, which does what a test tells it to.
#[derive(Clone)]
struct Shell {
    server: russh::server::Handle,
    channel: russh::ChannelId,
    typed: Arc<Mutex<Vec<u8>>>,
}

impl Seen {
    fn shell(&self, nth: usize) -> Shell {
        self.shells.lock().unwrap()[nth].clone()
    }

    fn note(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn taken(&self) -> usize {
        self.taken.load(Ordering::SeqCst)
    }

    fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }

    fn count(&self, event: &str) -> usize {
        self.events().iter().filter(|e| *e == event).count()
    }

    /// Notes that `event` was asked for, and returns when it is not held.
    async fn asked_for(&self, event: &'static str) {
        self.note(event);
        loop {
            let let_go = self.let_go.notified();
            if *self.held.lock().unwrap() != Some(event) {
                return;
            }
            let_go.await;
        }
    }

    fn hold(&self, event: &'static str) {
        *self.held.lock().unwrap() = Some(event);
    }

    fn release(&self) {
        *self.held.lock().unwrap() = None;
        self.let_go.notify_waiters();
    }
}

/// A server on a loopback port.
struct Host {
    port: u16,
    seen: Arc<Seen>,
    in_the_clear: bool,
}

impl Host {
    async fn start(plan: Plan) -> Host {
        let seen = Arc::new(Seen::default());
        let config = Arc::new(russh::server::Config {
            window_size: plan.window.unwrap_or(1 << 20),
            inactivity_timeout: None,
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))],
            preferred: match plan.in_the_clear {
                true => russh::Preferred {
                    cipher: vec![russh::cipher::NONE].into(),
                    mac: vec![russh::mac::NONE].into(),
                    ..Default::default()
                },
                false => Default::default(),
            },
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("bound address").port();
        let taking = Arc::clone(&seen);
        let in_the_clear = plan.in_the_clear;
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let nth = taking.taken.fetch_add(1, Ordering::SeqCst);
                let handler = Sshd {
                    channels: HashMap::new(),
                    mute: nth < plan.mute,
                    plan: plan.clone(),
                    seen: Arc::clone(&taking),
                };
                let stream = relayed(socket, Arc::clone(&taking), in_the_clear);
                let config = Arc::clone(&config);
                let seen = Arc::clone(&taking);
                tokio::spawn(async move {
                    if let Ok(running) = russh::server::run_stream(config, stream, handler).await {
                        seen.links.lock().unwrap().push(running.handle());
                        let _ = running.await;
                    }
                });
            }
        });
        Host {
            port,
            seen,
            in_the_clear,
        }
    }

    fn spec(&self) -> NativeSshSpec {
        let mut spec = base_spec();
        spec.host = "127.0.0.1".into();
        spec.port = self.port;
        spec.verify_host_keys = false;
        if self.in_the_clear {
            let none = || vec!["none".to_string()];
            spec.algorithms.cipher = none();
            spec.algorithms.mac = none();
            spec.algorithms.compression = none();
        }
        spec
    }
}

/// The server's end of `socket`, by way of a task that notes when the client
/// hangs up. The server itself cannot: one that sits in a handler reads
/// nothing.
fn relayed(
    socket: tokio::net::TcpStream,
    seen: Arc<Seen>,
    in_the_clear: bool,
) -> tokio::io::DuplexStream {
    let (near, far) = tokio::io::duplex(64 * 1024);
    let (mut from_client, mut to_client) = socket.into_split();
    let (mut from_server, mut to_server) = tokio::io::split(near);
    let noted = Arc::clone(&seen);
    tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n @ 1..) = from_client.read(&mut buf).await {
            if to_server.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        noted.closed.fetch_add(1, Ordering::SeqCst);
        let _ = to_server.shutdown().await;
    });
    tokio::spawn(async move {
        let _ = match in_the_clear {
            true => packet_by_packet(from_server, to_client, &seen).await,
            false => tokio::io::copy(&mut from_server, &mut to_client)
                .await
                .map(drop),
        };
    });
    far
}

/// Passes on what a server without a cipher sends, but for the room it gives
/// for more input, which waits here while `"room"` is held.
async fn packet_by_packet(
    from_server: impl tokio::io::AsyncRead + Send + Unpin + 'static,
    mut to_client: impl tokio::io::AsyncWrite + Unpin,
    seen: &Seen,
) -> std::io::Result<()> {
    const WINDOW_ADJUST: u8 = 93;
    let mut from_server = tokio::io::BufReader::new(from_server);
    let mut version = Vec::new();
    from_server.read_until(b'\n', &mut version).await?;
    to_client.write_all(&version).await?;
    let (passed, mut packets) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    tokio::spawn(async move {
        // Its length, and then that many bytes: one that says how many of
        // them are padding, and what the packet is about.
        while let Ok(len) = from_server.read_u32().await {
            let mut packet = len.to_be_bytes().to_vec();
            packet.resize(4 + len as usize, 0);
            if from_server.read_exact(&mut packet[4..]).await.is_err()
                || passed.send(packet).await.is_err()
            {
                break;
            }
        }
    });
    let held = || *seen.held.lock().unwrap() == Some("room");
    let mut room = Vec::new();
    loop {
        let let_go = seen.let_go.notified();
        if !held() {
            to_client.write_all(&std::mem::take(&mut room)).await?;
        }
        tokio::select! {
            packet = packets.recv() => match packet {
                Some(packet) if packet[5] == WINDOW_ADJUST && held() => room.extend(packet),
                Some(packet) => to_client.write_all(&packet).await?,
                None => return Ok(()),
            },
            () = let_go => {}
        }
    }
}

struct Sshd {
    /// Those that may be for SFTP, where there is any.
    channels: HashMap<russh::ChannelId, Channel<Msg>>,
    mute: bool,
    plan: Plan,
    seen: Arc<Seen>,
}

impl Sshd {
    fn reject() -> Auth {
        Auth::Reject {
            proceed_with_methods: Some(MethodSet::from(
                &[MethodKind::PublicKey, MethodKind::Password][..],
            )),
            partial_success: false,
        }
    }
}

impl russh::server::Handler for Sshd {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        if self.mute {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(self.plan.slow).await;
        match self.plan.password.is_none() && self.plan.key.is_none() {
            true => Ok(Auth::Accept),
            false => Ok(Self::reject()),
        }
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        self.seen.note("key offered");
        match self.plan.key.as_ref().map(PublicKey::key_data) == Some(key.key_data()) {
            true => Ok(Auth::Accept),
            false => Ok(Self::reject()),
        }
    }

    async fn auth_publickey(&mut self, _user: &str, _key: &PublicKey) -> Result<Auth, Self::Error> {
        self.seen.note("signed");
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.seen.note("password");
        match self.plan.password == Some(password) {
            true => Ok(Auth::Accept),
            false => Ok(Self::reject()),
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.asked_for("open").await;
        if self.plan.files.is_some() {
            self.channels.insert(channel.id(), channel);
        }
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: russh::ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(files) = self.plan.files.clone()
            && let Some(channel) = self.channels.remove(&channel)
        {
            session.channel_success(channel.id())?;
            russh_sftp::server::run(channel.into_stream(), files).await;
        }
        Ok(())
    }

    /// Only ever the question about the far shell, left without an answer.
    async fn exec_request(
        &mut self,
        channel: russh::ChannelId,
        _command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.asked_for("exec").await;
        session.channel_success(channel)?;
        session.exit_status_request(channel, 0)?;
        session.eof(channel)?;
        session.close(channel)
    }

    async fn shell_request(
        &mut self,
        channel: russh::ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.shells.lock().unwrap().push(Shell {
            server: session.handle(),
            channel,
            typed: Arc::default(),
        });
        self.seen.note("shell");
        session.channel_success(channel)
    }

    async fn agent_request(
        &mut self,
        _channel: russh::ChannelId,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.seen.note("agent");
        Ok(true)
    }

    async fn window_change_request(
        &mut self,
        _channel: russh::ChannelId,
        cols: u32,
        rows: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.note(format!("size {cols}x{rows}"));
        Ok(())
    }

    async fn signal(
        &mut self,
        _channel: russh::ChannelId,
        signal: russh::Sig,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.note(format!("signal {signal:?}"));
        Ok(())
    }

    async fn data(
        &mut self,
        channel: russh::ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        for shell in self.seen.shells.lock().unwrap().iter() {
            if shell.channel == channel {
                shell.typed.lock().unwrap().extend(data);
            }
        }
        self.seen.note(format!(
            "typed {}",
            String::from_utf8_lossy(data).trim_end()
        ));
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: russh::ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.note("channel closed");
        Ok(())
    }

    /// Granted, though nothing is ever sent through it.
    async fn tcpip_forward(
        &mut self,
        _address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if *port == 0 {
            *port = u32::from(ITS_CHOICE);
        }
        *self.seen.forwarding.lock().unwrap() = Some(session.handle());
        self.seen.asked_for("remote forward").await;
        Ok(true)
    }

    /// The port is open until this is answered, and somebody comes in by it.
    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.seen.note(format!("stop {address}:{port}"));
        session.channel_open_forwarded_tcpip(address, port, "", 0)?;
        self.seen.asked_for("withdrawn").await;
        Ok(true)
    }

    async fn channel_open_confirmation(
        &mut self,
        _id: russh::ChannelId,
        _max_packet_size: u32,
        _window_size: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.note("let in");
        Ok(())
    }

    /// The jump host's half: a real connection to the target.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.asked_for("tunnel").await;
        let mut target = tokio::net::TcpStream::connect((host, port as u16)).await?;
        reply.accept().await;
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut target, &mut channel.into_stream()).await;
        });
        Ok(())
    }
}

/// Waits for something that will be so for good once it is.
async fn until(what: &str, mut so: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + TOO_LONG;
    while !so() {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A broker nobody answers.
fn nobody() -> Arc<PromptBroker> {
    PromptBroker::new(Box::new(|_| true))
}

/// What a dial came to: the error, or that it connected.
async fn dial(mgr: &SshManager, spec: &NativeSshSpec) -> Result<Arc<SshConnection>, String> {
    dial_asking(mgr, spec, &nobody()).await
}

async fn dial_asking(
    mgr: &SshManager,
    spec: &NativeSshSpec,
    broker: &Arc<PromptBroker>,
) -> Result<Arc<SshConnection>, String> {
    tokio::time::timeout(TOO_LONG, mgr.open_connection(spec, broker))
        .await
        .expect("the dial never ended")
        .map(|(conn, _reused)| conn)
        .map_err(|e| e.to_string())
}

fn failure(dialled: Result<Arc<SshConnection>, String>) -> String {
    match dialled {
        Ok(_) => panic!("it connected"),
        Err(e) => e,
    }
}

/// `spec` with all the time it could need, for a dial that has to succeed on
/// a manager whose limits are short.
fn unhurried(mut spec: NativeSshSpec) -> NativeSshSpec {
    spec.connect_timeout_s = Some(600);
    spec
}

/// Whether nobody dials, or waits to dial, anything any more.
fn every_host_is_free(mgr: &SshManager) -> bool {
    let conns = mgr.conns.lock().unwrap();
    conns.values().all(|slot| slot.dial.try_lock().is_ok())
}

#[test]
fn a_server_that_stops_answering_ends_the_dial_and_frees_the_host() {
    let mgr = manager(AuthLimits { whole: SOON, ..FAR });
    mgr.runtime.block_on(async {
        let host = Host::start(Plan {
            mute: 1,
            ..Plan::default()
        })
        .await;
        let spec = host.spec();

        let first = mgr.runtime.spawn({
            let spec = spec.clone();
            async move { dial(mgr, &spec).await }
        });
        until("the first dial holds the host", || host.seen.taken() == 1).await;
        // In line behind it, on the same lock.
        let second = dial(mgr, &unhurried(spec)).await;

        let error = failure(first.await.unwrap());
        assert!(
            error.contains("authentication timed out")
                && error.contains(&format!("127.0.0.1:{}", host.port)),
            "{error}"
        );
        second.expect("the next in line dials for itself and gets in");
        until("the abandoned connection is closed", || {
            host.seen.closed() >= 1
        })
        .await;
    });
}

/// A person who takes their time over a prompt is not a server that stopped
/// answering.
#[test]
fn time_spent_on_a_prompt_does_not_count() {
    // Enough for the round trips before and after it, on a busy machine too.
    let whole = Duration::from_secs(2);
    let mgr = manager(AuthLimits { whole, ..FAR });
    mgr.runtime.block_on(async {
        let host = Host::start(Plan {
            password: Some("right"),
            ..Plan::default()
        })
        .await;
        let mut spec = host.spec();
        spec.auth_mode = crate::daemon::protocol::SshAuthMode::Password;

        let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let broker = PromptBroker::new(Box::new(move |msg| {
            if let crate::daemon::protocol::DaemonMsg::AuthPrompt { request_id, .. } = msg {
                let _ = ask.send(request_id);
            }
            true
        }));
        let dialling = mgr.runtime.spawn({
            let broker = Arc::clone(&broker);
            async move { mgr.open_connection(&spec, &broker).await.map(drop) }
        });
        let request = asked.recv().await.expect("the password is asked for");
        tokio::time::sleep(whole + SOON * 2).await;
        assert!(!dialling.is_finished(), "it gave up on the person");
        broker.deliver(request, AuthResponse::Secret("right".into()));
        tokio::time::timeout(TOO_LONG, dialling)
            .await
            .expect("the dial never ended")
            .unwrap()
            .expect("the answer still counts");
    });
}

#[test]
fn a_longer_connect_timeout_in_the_profile_stands() {
    let mgr = manager(AuthLimits { whole: SOON, ..FAR });
    mgr.runtime.block_on(async {
        let host = Host::start(Plan {
            slow: SOON * 4,
            ..Plan::default()
        })
        .await;
        failure(dial(mgr, &host.spec()).await);
        dial(mgr, &unhurried(host.spec()))
            .await
            .expect("it had the time it asked for");
    });
}

#[test]
fn a_jump_host_that_stops_answering_frees_itself_and_the_target() {
    let mgr = manager(AuthLimits { whole: SOON, ..FAR });
    mgr.runtime.block_on(async {
        let bastion = Host::start(Plan {
            mute: 1,
            ..Plan::default()
        })
        .await;
        let target = Host::start(Plan::default()).await;
        let mut spec = target.spec();
        spec.jump = Some(Box::new(bastion.spec()));

        let error = failure(dial(mgr, &spec).await);
        assert!(
            error.contains("authentication timed out")
                && error.contains(&format!("127.0.0.1:{}", bastion.port)),
            "the hop that stopped is the one named: {error}"
        );
        assert!(every_host_is_free(mgr));
        spec.jump = Some(Box::new(unhurried(bastion.spec())));
        dial(mgr, &unhurried(spec))
            .await
            .expect("both hops answer now");
    });
}

#[cfg(unix)]
mod agent_forwarding;

mod forward_connections;

mod host_key_checks;

/// The agent, on a socket `SSH_AUTH_SOCK` names.
#[cfg(unix)]
mod agent {
    use super::*;
    use crate::daemon::protocol::SshAuthMode;
    use russh::keys::signature::Signer;
    use russh::keys::ssh_encoding::Encode;
    use std::sync::MutexGuard;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// What the agent, which holds two keys, does with what it is asked.
    #[derive(Clone, Copy, PartialEq)]
    enum Agent {
        /// Takes the connection and says nothing more.
        NeverLists,
        NeverSigns,
        Refuses,
        /// Signs after a moment, as when a person has to touch something.
        Signs,
    }

    fn agent_key() -> PrivateKey {
        PrivateKey::from(Ed25519Keypair::from_seed(&[21; 32]))
    }

    /// The variable set for one test, until drop.
    pub(super) struct AuthSock {
        old: Option<std::ffi::OsString>,
        _turn: MutexGuard<'static, ()>,
    }

    impl AuthSock {
        pub(super) fn set(path: Option<&std::path::Path>) -> AuthSock {
            let turn = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let old = std::env::var_os("SSH_AUTH_SOCK");
            // SAFETY: nextest runs each test in a process of its own; under a
            // plain `cargo test` the lock keeps this file's tests apart.
            unsafe {
                match path {
                    Some(path) => std::env::set_var("SSH_AUTH_SOCK", path),
                    None => std::env::remove_var("SSH_AUTH_SOCK"),
                }
            }
            AuthSock { old, _turn: turn }
        }
    }

    /// The variable pointed at a running [`Agent`], until drop.
    struct Running {
        _dir: tempfile::TempDir,
        _var: AuthSock,
    }

    impl Running {
        fn start(agent: Agent) -> Running {
            let dir = tempfile::tempdir().expect("scratch directory");
            let path = dir.path().join("agent");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind the agent");
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(agent, stream));
                }
            });
            Running {
                _dir: dir,
                _var: AuthSock::set(Some(&path)),
            }
        }
    }

    impl Drop for AuthSock {
        fn drop(&mut self) {
            // SAFETY: as in `set`; the lock is still held here.
            unsafe {
                match &self.old {
                    Some(old) => std::env::set_var("SSH_AUTH_SOCK", old),
                    None => std::env::remove_var("SSH_AUTH_SOCK"),
                }
            }
        }
    }

    const FAILURE: u8 = 5;
    const REQUEST_IDENTITIES: u8 = 11;
    const IDENTITIES_ANSWER: u8 = 12;
    const SIGN_REQUEST: u8 = 13;
    const SIGN_RESPONSE: u8 = 14;

    /// The next string off the front of `buf`.
    fn string<'a>(buf: &mut &'a [u8]) -> &'a [u8] {
        let (len, rest) = buf.split_at(4);
        let len = u32::from_be_bytes(len.try_into().unwrap()) as usize;
        let (string, rest) = rest.split_at(len);
        *buf = rest;
        string
    }

    async fn serve(agent: Agent, mut stream: tokio::net::UnixStream) -> std::io::Result<()> {
        loop {
            let mut frame = vec![0; stream.read_u32().await? as usize];
            stream.read_exact(&mut frame).await?;
            let mut answer: Vec<u8> = Vec::new();
            match (frame[0], agent) {
                (REQUEST_IDENTITIES, Agent::NeverLists) | (SIGN_REQUEST, Agent::NeverSigns) => {
                    std::future::pending().await
                }
                (REQUEST_IDENTITIES, _) => {
                    answer.push(IDENTITIES_ANSWER);
                    2u32.encode(&mut answer).unwrap();
                    let key = agent_key().public_key().to_bytes().unwrap();
                    for comment in ["one", "the same again"] {
                        key.as_slice().encode(&mut answer).unwrap();
                        comment.encode(&mut answer).unwrap();
                    }
                }
                (SIGN_REQUEST, Agent::Signs) => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let mut request = &frame[1..];
                    let _key = string(&mut request);
                    let signature = agent_key().try_sign(string(&mut request)).unwrap();
                    let mut blob: Vec<u8> = Vec::new();
                    signature.encode(&mut blob).unwrap();
                    answer.push(SIGN_RESPONSE);
                    blob.as_slice().encode(&mut answer).unwrap();
                }
                _ => answer.push(FAILURE),
            }
            stream.write_u32(answer.len() as u32).await?;
            stream.write_all(&answer).await?;
        }
    }

    /// A server that takes the agent's key or a password, and a profile that
    /// has the password saved. Named keys of its own, so that nothing in
    /// `~/.ssh` is looked at.
    async fn key_or_password() -> (Host, NativeSshSpec) {
        let host = Host::start(Plan {
            password: Some("right"),
            key: Some(agent_key().public_key().clone()),
            ..Plan::default()
        })
        .await;
        let mut spec = host.spec();
        spec.identity_files = vec!["/nonexistent/key".into()];
        spec.password = Some("right".into());
        (host, spec)
    }

    #[test]
    fn an_agent_that_says_nothing_is_passed_over_for_the_password() {
        let mgr = manager(AuthLimits {
            agent_list: SOON,
            ..FAR
        });
        mgr.runtime.block_on(async {
            let _agent = Running::start(Agent::NeverLists);
            let (host, spec) = key_or_password().await;
            dial(mgr, &spec).await.expect("the password gets in");
            assert_eq!(host.seen.events(), ["password"]);
        });
    }

    /// The server has said it wants the key by then, and russh's session waits
    /// for the signature: the password has to reach the server all the same.
    #[test]
    fn an_agent_that_never_signs_is_passed_over_for_the_password() {
        let mgr = manager(AuthLimits {
            agent_sign: SOON,
            ..FAR
        });
        mgr.runtime.block_on(async {
            let _agent = Running::start(Agent::NeverSigns);
            let (host, spec) = key_or_password().await;
            dial(mgr, &spec).await.expect("the password gets in");
            assert_eq!(
                host.seen.events(),
                ["key offered", "password"],
                "one wait is enough: no second key"
            );
        });
    }

    #[test]
    fn an_agent_that_refuses_to_sign_is_passed_over_for_the_password() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let _agent = Running::start(Agent::Refuses);
            let (host, spec) = key_or_password().await;
            dial(mgr, &spec).await.expect("the password gets in");
            assert_eq!(
                host.seen.events(),
                ["key offered", "key offered", "password"],
                "a refusal is about one key"
            );
        });
    }

    #[test]
    fn an_agent_that_takes_a_moment_to_sign_still_gets_in() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let _agent = Running::start(Agent::Signs);
            let (host, spec) = key_or_password().await;
            dial(mgr, &spec).await.expect("the key gets in");
            assert_eq!(host.seen.events(), ["key offered", "signed"]);
        });
    }

    #[test]
    fn the_error_says_what_the_agent_did_not_do() {
        for (agent, limits, says) in [
            (
                Agent::NeverLists,
                AuthLimits {
                    agent_list: SOON,
                    ..FAR
                },
                "the SSH agent did not say which keys it holds within 400ms",
            ),
            (
                Agent::NeverSigns,
                AuthLimits {
                    agent_sign: SOON,
                    ..FAR
                },
                "the SSH agent did not sign with its key within 400ms",
            ),
            (Agent::Refuses, FAR, "the SSH agent refused to sign"),
        ] {
            let mgr = manager(limits);
            mgr.runtime.block_on(async {
                let _agent = Running::start(agent);
                let (_host, mut spec) = key_or_password().await;
                spec.auth_mode = SshAuthMode::Agent;
                let error = failure(dial(mgr, &spec).await);
                assert!(error.contains(says), "{error}");
                assert_eq!(
                    error.contains("checked: the SSH agent (no answer)"),
                    agent == Agent::NeverLists,
                    "{error}"
                );
                assert!(every_host_is_free(mgr));

                // The agent is the one to look at even when a later method is
                // what failed last.
                if agent != Agent::Refuses {
                    spec.auth_mode = SshAuthMode::Auto;
                    spec.password = Some("wrong".into());
                    let broker = declining_broker(Arc::default());
                    let error = failure(dial_asking(mgr, &spec, &broker).await);
                    assert!(error.contains(says), "{error}");
                    assert!(is_auth_declined(&error), "{error}");
                }
            });
        }
    }

    /// The report behind this: one agent that hangs kept every pane to the
    /// host waiting until the daemon was restarted.
    #[test]
    fn a_pane_in_line_behind_a_hanging_agent_gets_its_turn() {
        let mgr = manager(AuthLimits {
            agent_list: SOON,
            ..FAR
        });
        mgr.runtime.block_on(async {
            let _agent = Running::start(Agent::NeverLists);
            let (host, spec) = key_or_password().await;
            let mut agent_only = spec.clone();
            agent_only.auth_mode = SshAuthMode::Agent;
            let first = mgr
                .runtime
                .spawn(async move { dial(mgr, &agent_only).await });
            until("the first dial holds the host", || host.seen.taken() == 1).await;
            let mut password_only = spec;
            password_only.auth_mode = SshAuthMode::Password;
            dial(mgr, &password_only)
                .await
                .expect("the next in line gets in");
            failure(first.await.unwrap());
        });
    }
}

/// The pane a dial is for is closed before the shell is up.
mod closed_pane {
    use super::*;
    use crate::daemon::pane::DaemonPane;
    use crate::daemon::protocol::{ForwardStatus, ManagedForward, SshForwardKind, SshForwardRule};

    const SIZE: WinSize = WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 17,
    };

    /// A profile with a forward each way and a login script, whose shell is
    /// started without asking about it first. The local forward listens on a
    /// port of the system's choosing and leads back to the host.
    fn with_extras(host: &Host) -> NativeSshSpec {
        let mut spec = plain(host);
        spec.login_script = vec!["echo hello".into()];
        let local = SshForwardRule {
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".into(),
            bind_port: 0,
            target_host: "127.0.0.1".into(),
            target_port: host.port,
            description: None,
            enabled: true,
        };
        // Nothing listens on this one: the server only says it does.
        let remote = SshForwardRule {
            kind: SshForwardKind::Remote,
            bind_port: 4022,
            ..local.clone()
        };
        spec.forwards = vec![remote, local];
        spec
    }

    /// A profile with nothing but a shell.
    fn plain(host: &Host) -> NativeSshSpec {
        let mut spec = host.spec();
        spec.shell_integration = false;
        spec
    }

    /// The port a local forward got, which is its own for as long as it
    /// listens.
    fn listens(forward: &ManagedForward) -> u16 {
        assert_eq!(forward.kind, SshForwardKind::Local);
        assert_eq!(forward.status, ForwardStatus::Listening);
        assert_ne!(forward.bind_port, 0);
        forward.bind_port
    }

    /// A pane's session on a manager of the test's own, without the pane.
    pub(super) struct Session {
        id: u64,
        mgr: &'static SshManager,
        run: tokio::task::JoinHandle<Result<(), String>>,
        conn: SharedConnection,
        _bridge: (
            session::SshReader,
            session::SshWriter,
            Arc<SshSessionHandle>,
        ),
    }

    impl Session {
        pub(super) fn start(mgr: &'static SshManager, id: u64, spec: NativeSshSpec) -> Session {
            Self::asking(mgr, id, spec, nobody())
        }

        fn asking(
            mgr: &'static SshManager,
            id: u64,
            spec: NativeSshSpec,
            broker: Arc<PromptBroker>,
        ) -> Session {
            let bridge = session::make_bridge();
            let conn = SharedConnection::default();
            let pane = mgr.forwards.open_pane(id);
            let run = mgr.runtime.spawn({
                let conn = Arc::clone(&conn);
                async move {
                    mgr.run_session(
                        id,
                        &pane,
                        &spec,
                        None,
                        SIZE,
                        &broker,
                        bridge.data_tx,
                        bridge.cmd_rx,
                        &conn,
                    )
                    .await
                    .map_err(|(reason, _)| reason)
                }
            });
            Session {
                id,
                mgr,
                run,
                conn,
                _bridge: (bridge.reader, bridge.writer, bridge.handle),
            }
        }

        /// Closes the pane and nothing else: the bridge, as a pane that is
        /// still held somewhere would keep it, stays up.
        pub(super) fn close(&self) {
            self.mgr.close_pane(self.id);
        }

        pub(super) async fn ended(self) {
            tokio::time::timeout(TOO_LONG, self.run)
                .await
                .expect("the session went on after its pane was closed")
                .unwrap()
                .expect("a pane that is closed is no failure");
        }

        fn connection(&self) -> Option<Arc<SshConnection>> {
            self.conn.lock().unwrap().upgrade()
        }
    }

    /// Waits until `n` dials hold or wait for the lock of `spec`'s host.
    pub(super) async fn in_line(mgr: &SshManager, spec: &NativeSshSpec, n: usize) {
        let key = ConnectionKey::from_spec(spec);
        until("the dials are in line", || {
            // One count is the map's own, and each dial has another.
            let conns = mgr.conns.lock().unwrap();
            conns.get(&key).map(Arc::strong_count) == Some(1 + n)
        })
        .await;
    }

    /// A real pane on the daemon's own manager.
    fn pane(id: u64, spec: NativeSshSpec) -> Arc<DaemonPane> {
        DaemonPane::spawn_native_ssh(id, SIZE, Box::new(spec), None, || {}).expect("spawn the pane")
    }

    /// The three below go through the pane itself, as the daemon closes one,
    /// and with somebody else still holding it: a client that watches it, or a
    /// request under way. What the close has to end must not wait for them.
    #[test]
    fn closing_a_pane_ends_its_dial() {
        let mgr = SshManager::global();
        let host = mgr.runtime.block_on(Host::start(Plan {
            mute: 1,
            ..Plan::default()
        }));
        let pane = pane(71, with_extras(&host));
        let held = Arc::clone(&pane);
        mgr.runtime
            .block_on(until("the dial is under way", || host.seen.taken() == 1));
        pane.close();
        drop(pane);
        mgr.runtime.block_on(async {
            until("the connection is closed", || host.seen.closed() == 1).await;
            until("the host is free", || every_host_is_free(mgr)).await;
        });
        assert!(mgr.list_forwards(71).is_empty());
        drop(held);
    }

    /// The connection is up and the shell is being opened. What is left of the
    /// setup used to run to the end: the forwards, the shell, and the script in
    /// it, with nobody to end any of them.
    #[test]
    fn a_pane_closed_while_its_shell_opens_starts_nothing() {
        let mgr = SshManager::global();
        let host = mgr.runtime.block_on(Host::start(Plan::default()));
        host.seen.hold("open");
        let pane = pane(72, with_extras(&host));
        let held = Arc::clone(&pane);
        mgr.runtime.block_on(until("the shell is being opened", || {
            host.seen.count("open") == 1
        }));
        pane.close();
        drop(pane);
        host.seen.release();
        // A local forward that is up holds the connection too.
        mgr.runtime
            .block_on(until("nothing holds the connection", || {
                host.seen.closed() == 1
            }));
        let events = host.seen.events();
        assert!(
            !events.iter().any(|e| e == "remote forward" || e == "shell"),
            "{events:?}"
        );
        assert!(mgr.list_forwards(72).is_empty());
        drop(held);
    }

    #[test]
    fn closing_a_pane_stops_its_forwards_while_others_hold_it() {
        let mgr = SshManager::global();
        let host = mgr.runtime.block_on(Host::start(Plan::default()));
        let pane = pane(73, with_extras(&host));
        let held = Arc::clone(&pane);
        mgr.runtime.block_on(until("the pane is up", || {
            host.seen.count("typed echo hello") == 1
        }));
        listens(&mgr.list_forwards(73)[1]);
        pane.close();
        drop(pane);
        assert!(mgr.list_forwards(73).is_empty());
        mgr.runtime
            .block_on(until("nothing holds the connection", || {
                host.seen.closed() == 1
            }));
        drop(held);
    }

    #[test]
    fn a_pane_in_line_for_its_host_can_be_closed() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan {
                mute: 1,
                ..Plan::default()
            })
            .await;
            let first = Session::start(mgr, 1, host.spec());
            until("the first dial holds the host", || host.seen.taken() == 1).await;
            let second = Session::start(mgr, 2, host.spec());
            in_line(mgr, &host.spec(), 2).await;

            second.close();
            second.ended().await;
            assert_eq!(host.seen.taken(), 1, "it never dialled");
            assert!(!first.run.is_finished(), "the first is still at it");
            first.close();
            first.ended().await;
        });
    }

    #[test]
    fn the_next_in_line_gets_in_when_the_pane_that_dials_is_closed() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan {
                mute: 1,
                ..Plan::default()
            })
            .await;
            let first = Session::start(mgr, 1, host.spec());
            until("the first dial holds the host", || host.seen.taken() == 1).await;
            let second = Session::start(mgr, 2, host.spec());
            in_line(mgr, &host.spec(), 2).await;

            first.close();
            first.ended().await;
            until("the second is connected", || second.connection().is_some()).await;
        });
    }

    /// Two panes on one connection, and one of them is closed while its shell
    /// opens: the other notices nothing, and the server gets that session back.
    #[test]
    fn a_connection_others_use_outlives_a_pane_closed_on_it() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let stays = Session::start(mgr, 1, with_extras(&host));
            until("the first pane has its shell", || {
                host.seen.count("typed echo hello") == 1
            })
            .await;

            host.seen.hold("open");
            let goes = Session::start(mgr, 2, plain(&host));
            until("the second is being opened", || {
                host.seen.count("open") == 2
            })
            .await;
            goes.close();
            host.seen.release();
            goes.ended().await;
            until("the server has its session back", || {
                host.seen.count("channel closed") == 1
            })
            .await;

            assert_eq!((host.seen.taken(), host.seen.closed()), (1, 0));
            assert!(stays.connection().is_some_and(|conn| conn.is_alive()));
            assert!(!stays.run.is_finished());
            let forwards = mgr.list_forwards(1);
            assert_eq!(forwards.len(), 2);
            let _through = tokio::net::TcpStream::connect(("127.0.0.1", listens(&forwards[1])))
                .await
                .expect("its forward still listens");
            until("it is the one that answers", || {
                host.seen.count("tunnel") == 1
            })
            .await;
        });
    }

    /// The jump host is still connecting to the target when the pane is
    /// closed, and another pane uses the connection to it: the answer that
    /// comes later must not leave a connection to the target behind.
    #[test]
    fn a_pane_closed_while_its_jump_host_connects_leaves_nothing_on_it() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let bastion = Host::start(Plan::default()).await;
            let target = Host::start(Plan::default()).await;
            let stays = Session::start(mgr, 1, plain(&bastion));
            until("the pane on the jump host is up", || {
                bastion.seen.count("shell") == 1
            })
            .await;

            bastion.seen.hold("tunnel");
            let mut spec = plain(&target);
            spec.jump = Some(Box::new(bastion.spec()));
            let goes = Session::start(mgr, 2, spec);
            until("the jump host is connecting", || {
                bastion.seen.count("tunnel") == 1
            })
            .await;
            goes.close();
            goes.ended().await;
            bastion.seen.release();

            until("the target is let go", || target.seen.closed() == 1).await;
            until("and the channel to it", || {
                bastion.seen.count("channel closed") == 1
            })
            .await;
            assert_eq!((bastion.seen.taken(), bastion.seen.closed()), (1, 0));
            assert!(!stays.run.is_finished());
        });
    }

    /// Nobody else is on the jump host, which may take minutes to answer, or
    /// never do it: the connection to it goes at once.
    #[test]
    fn a_pane_closed_while_its_jump_host_connects_lets_go_of_that_too() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let bastion = Host::start(Plan::default()).await;
            bastion.seen.hold("tunnel");
            let target = Host::start(Plan::default()).await;
            let mut spec = plain(&target);
            spec.jump = Some(Box::new(bastion.spec()));
            let pane = Session::start(mgr, 1, spec);
            until("the jump host is connecting", || {
                bastion.seen.count("tunnel") == 1
            })
            .await;
            pane.close();
            pane.ended().await;
            until("the jump host is let go", || bastion.seen.closed() == 1).await;
        });
    }

    /// Two dials share the connection to a jump host, and one of them is
    /// given up. The other rides on that connection without holding it by
    /// name, and it still has to be there to close what comes too late.
    #[test]
    fn a_dial_given_up_is_cleaned_up_behind_one_that_went_through() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let bastion = Host::start(Plan::default()).await;
            let (near, late) = (
                Host::start(Plan::default()).await,
                Host::start(Plan::default()).await,
            );
            let jump = dial(mgr, &bastion.spec()).await.expect("the jump host");
            let rides = connect::build_transport(&near.spec(), Some(Arc::clone(&jump)))
                .await
                .expect("a way to the first target");

            bastion.seen.hold("tunnel");
            let given_up = tokio::spawn({
                let spec = late.spec();
                async move { connect::build_transport(&spec, Some(jump)).await.map(drop) }
            });
            until("the jump host is connecting", || {
                bastion.seen.count("tunnel") == 2
            })
            .await;
            given_up.abort();
            assert!(given_up.await.unwrap_err().is_cancelled());
            bastion.seen.release();

            until("the second target is let go", || late.seen.closed() == 1).await;
            assert_eq!((near.seen.closed(), bastion.seen.closed()), (0, 0));
            drop(rides);
            until("the jump host is let go", || bastion.seen.closed() == 1).await;
        });
    }

    /// The far shell is asked what it is between the forwards and the shell.
    #[test]
    fn a_pane_closed_while_the_far_shell_is_asked_about_gets_none() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            host.seen.hold("exec");
            let pane = Session::start(mgr, 1, {
                let mut spec = with_extras(&host);
                spec.shell_integration = true;
                spec
            });
            until("the far shell is asked about", || {
                host.seen.count("exec") == 1
            })
            .await;
            pane.close();
            host.seen.release();
            pane.ended().await;
            until("nothing holds the connection", || host.seen.closed() == 1).await;
            assert_eq!(host.seen.count("shell"), 0, "{:?}", host.seen.events());
        });
    }

    /// A far side that takes no input holds the login script up for as long as
    /// it likes; closing the pane ends that too.
    #[test]
    fn a_pane_closed_in_its_login_script_leaves_the_rest_of_it() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan {
                window: Some(0),
                ..Plan::default()
            })
            .await;
            let pane = Session::start(mgr, 1, with_extras(&host));
            until("the shell is up", || host.seen.count("shell") == 1).await;
            pane.close();
            pane.ended().await;
            until("nothing holds the connection", || host.seen.closed() == 1).await;
            assert!(
                !host.seen.events().iter().any(|e| e.starts_with("typed")),
                "{:?}",
                host.seen.events()
            );
        });
    }

    /// The question about the host key is asked from russh's own task, which
    /// does not end with the dial.
    #[test]
    fn a_pane_closed_at_the_host_key_question_closes_the_connection() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let mut spec = host.spec();
            spec.verify_host_keys = true;
            let (ask, mut asked) = tokio::sync::mpsc::unbounded_channel();
            let broker = PromptBroker::new(Box::new(move |msg| {
                if let crate::daemon::protocol::DaemonMsg::AuthPrompt { prompt, .. } = msg {
                    let _ = ask.send(prompt);
                }
                true
            }));
            let pane = Session::asking(mgr, 1, spec, broker);
            let prompt = asked.recv().await.expect("a question");
            assert!(
                matches!(prompt, AuthPromptKind::HostKeyUnknown { .. }),
                "{prompt:?}"
            );
            pane.close();
            pane.ended().await;
            until("the connection is closed", || host.seen.closed() == 1).await;
        });
    }

    /// Asked for by a request that found the pane open, and up only after it
    /// was closed.
    #[test]
    fn a_forward_that_is_up_after_its_pane_closed_is_stopped() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            // A local forward holds the connection for as long as it listens.
            let nothing_listens = || Arc::strong_count(&conn) == 1;
            let rule = &with_extras(&host).forwards[1];
            let forwards = &mgr.forwards;

            let _pane = forwards.open_pane(1);
            let up = forwards.establish(1, conn.clone(), rule).await;
            listens(&up.expect("the pane is open"));
            assert!(!nothing_listens());
            forwards.teardown_pane(1).await;
            until("the forward is stopped", nothing_listens).await;

            assert!(
                forwards.establish(1, conn.clone(), rule).await.is_none(),
                "nothing is started for a pane that is closed"
            );
            until("the late forward is stopped", nothing_listens).await;
            forwards
                .ensure_loopback(1, conn.clone(), "", "127.0.0.1", host.port)
                .await
                .expect_err("nor a loopback forward");
            until("the late loopback is stopped", nothing_listens).await;
            assert!(forwards.list(1).is_empty());

            // A workspace's forwards belong to no pane.
            let workspace = crate::core::session::WorkspaceId::new();
            let up = forwards
                .establish_workspace(workspace, 1, conn.clone(), rule)
                .await;
            listens(&up.expect("the workspace takes it whatever became of the pane"));
            forwards.teardown_workspace(workspace).await;
        });
    }

    /// The server is asked to withdraw its forward last, since it may never
    /// answer. The remote one comes first in the profile.
    #[test]
    fn a_server_that_withdraws_nothing_does_not_keep_the_forwards_here() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            for rule in &with_extras(&host).forwards {
                mgr.forwards.establish(1, conn.clone(), rule).await;
            }
            let up = mgr.list_forwards(1);
            assert_eq!(up[0].kind, SshForwardKind::Remote);
            listens(&up[1]);

            host.seen.hold("withdrawn");
            mgr.close_pane(1);
            until("the server is asked", || host.seen.count("withdrawn") == 1).await;
            // This test, and whoever waits for the server: no forward.
            assert_eq!(Arc::strong_count(&conn), 2);
            host.seen.release();
        });
    }

    /// A pane on a jump host goes, and what is left of the connection is what
    /// another pane's runs through. Nothing holds it by name any more, but the
    /// server would go on forwarding. With and without a local forward, which
    /// is the last to hold it when there is one.
    #[test]
    fn a_remote_forward_is_withdrawn_when_only_a_tunnel_is_left() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            for forwards in [1, 2] {
                let bastion = Host::start(Plan::default()).await;
                let target = Host::start(Plan::default()).await;
                let conn = dial(mgr, &bastion.spec()).await.expect("the jump host");
                let rides = connect::build_transport(&target.spec(), Some(conn.clone()))
                    .await
                    .expect("a way to the target");
                let _pane = mgr.forwards.open_pane(1);
                for rule in &with_extras(&bastion).forwards[..forwards] {
                    mgr.forwards.establish(1, conn.clone(), rule).await;
                }
                assert_eq!(mgr.list_forwards(1).len(), forwards);
                let far = bastion.seen.forwarding.lock().unwrap().clone().unwrap();
                let comes_in = || far.channel_open_forwarded_tcpip("127.0.0.1", 4022, "", 0);
                let through = comes_in().await.expect("the forward works");
                through.close().await.unwrap();

                // The shell's hold on it ends about when the pane is closed.
                let stop = mgr.forwards.teardown_pane(1);
                drop(conn);
                stop.await;
                assert_eq!(bastion.seen.count("withdrawn"), 1, "{forwards} forwards");
                assert!(comes_in().await.is_err(), "{forwards} forwards");
                assert_eq!(target.seen.closed(), 0, "the tunnel is still up");
                drop(rides);
            }
        });
    }
}

/// A server that does not answer when it is asked to forward a port, or to stop
/// doing so. A window waits for the reply to either.
mod unanswered_forward {
    use super::*;
    use crate::daemon::protocol::{ForwardStatus, SshForwardKind};

    fn far_port() -> SshForwardRule {
        SshForwardRule {
            kind: SshForwardKind::Remote,
            bind_host: "127.0.0.1".into(),
            bind_port: 4022,
            target_host: "127.0.0.1".into(),
            target_port: 22,
            description: None,
            enabled: true,
        }
    }

    async fn in_time<T>(what: &str, answer: impl Future<Output = T>) -> T {
        match tokio::time::timeout(TOO_LONG, answer).await {
            Ok(answer) => answer,
            Err(_) => panic!("still waiting: {what}"),
        }
    }

    /// Puts `far_port` up on pane 1.
    async fn add(mgr: &SshManager, conn: &Arc<SshConnection>) -> ManagedForward {
        in_time(
            "adding the forward",
            mgr.forwards.establish(1, Arc::clone(conn), &far_port()),
        )
        .await
        .expect("the pane is open")
    }

    fn why_not(forward: &ManagedForward) -> &str {
        match &forward.status {
            ForwardStatus::Error(why) => why,
            other => panic!("{other:?}"),
        }
    }

    /// The wait ends, with the reason on the forward. A yes that comes after
    /// that is taken back: nobody would know of the port the server opened. A
    /// second request before then is refused, and one after it works.
    #[test]
    fn adding_one_ends_and_a_late_yes_is_taken_back() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            host.seen.hold("remote forward");

            let first = add(mgr, &conn).await;
            assert!(why_not(&first).contains("did not answer"), "{first:?}");
            let again = add(mgr, &conn).await;
            assert!(why_not(&again).contains("earlier request"), "{again:?}");
            assert_eq!(host.seen.count("remote forward"), 1);
            assert!(conn.is_alive(), "a slow answer is no dead connection");

            host.seen.release();
            until("the late yes is taken back", || {
                host.seen.count("withdrawn") == 1
            })
            .await;
            let port_is_free = || conn.forwards_of_the_server().len() == 0;
            until("the port can be asked for again", port_is_free).await;
            assert_eq!(host.seen.count("stop 127.0.0.1:4022"), 1);
            let third = add(mgr, &conn).await;
            assert_eq!(third.status, ForwardStatus::Listening);
            assert_eq!(host.seen.count("withdrawn"), 1);
            // It has answered since, so it knows what became of this one.
            assert_eq!(host.seen.count("let in"), 0, "a forward given up");
        });
    }

    /// The same for a pane that is closed while the server is being asked.
    #[test]
    fn one_that_nobody_waits_for_any_more_is_taken_back() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            host.seen.hold("remote forward");
            let adding = tokio::spawn({
                let conn = Arc::clone(&conn);
                async move { mgr.forwards.establish(1, conn, &far_port()).await }
            });
            until("the server is asked", || {
                host.seen.count("remote forward") == 1
            })
            .await;
            adding.abort();
            assert!(adding.await.unwrap_err().is_cancelled());

            host.seen.release();
            until("the server is told to stop", || {
                host.seen.count("withdrawn") == 1
            })
            .await;
            assert!(conn.is_alive());
        });
    }

    /// The yes has arrived, and whom it is for goes before looking at it.
    /// There is one thread, so nothing happens while this does not wait.
    #[tokio::test]
    async fn one_that_nobody_takes_is_taken_back() {
        let host = Host::start(Plan::default()).await;
        let mgr = manager(FAR);
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let (_open, owner) = tokio::sync::watch::channel(());
        let mut adding = Box::pin(conn.add_remote_forward("127.0.0.1", 0, "127.0.0.1", 22, owner));
        tokio::select! {
            biased;
            up = &mut adding => panic!("{up:?} before the server was asked"),
            () = std::future::ready(()) => {}
        }
        let known = conn.forwards_of_the_server();
        let gets_in = || known.lookup("127.0.0.1", ITS_CHOICE).is_some();
        // Known by its port as the answer is handed over.
        until("the answer", gets_in).await;
        drop(adding);
        assert!(!gets_in(), "nobody has this forward");

        until("the port is free", || known.len() == 0).await;
        assert_eq!(host.seen.count(&format!("stop 127.0.0.1:{ITS_CHOICE}")), 1);
        assert!(conn.is_alive());
    }

    /// The question stays open on the connection, and does not keep it up.
    #[test]
    fn an_open_question_lets_go_of_the_connection() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            host.seen.hold("remote forward");
            add(mgr, &conn).await;
            drop(conn);
            until("the connection is closed", || host.seen.closed() == 1).await;
        });
    }

    #[test]
    fn removing_one_ends_and_the_list_is_without_it() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            let up = add(mgr, &conn).await;
            host.seen.hold("withdrawn");
            let left = in_time("removing it", mgr.forwards.remove(1, up.id)).await;
            assert_eq!(left, []);
            until("the server was told", || host.seen.count("withdrawn") == 1).await;
        });
    }

    #[test]
    fn switching_one_off_ends_and_it_is_off() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            let up = add(mgr, &conn).await;
            host.seen.hold("withdrawn");
            let off = mgr
                .forwards
                .set_enabled(1, Some(Arc::clone(&conn)), up.id, false);
            let list = in_time("switching it off", off).await.expect("it is there");
            assert!(matches!(&list[..], [f] if !f.enabled), "{list:?}");
        });
    }
}

/// A host that takes no more input for now, as when the program in the pane has
/// stopped reading: the room it gave is used up, and it gives no more.
mod input_that_waits {
    use std::io::Write as _;

    use super::*;
    use crate::daemon::pane::DaemonPane;

    const SIZE: WinSize = WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 17,
    };

    /// What the host takes before it has to say that there is room for more.
    const ROOM: usize = 64 << 10;

    /// More output than fits anywhere between the host and the pane, each line
    /// in a packet of its own.
    const LINES: usize = 1000;

    impl Shell {
        /// Prints [`LINES`] lines, for as long as anybody takes them. The task
        /// ends once all of them are on their way.
        pub(super) fn prints(&self) -> tokio::task::JoinHandle<()> {
            let Shell {
                server, channel, ..
            } = self.clone();
            tokio::spawn(async move {
                for n in 0..LINES {
                    let line = format!("line {n}.\r\n");
                    if server.data(channel, line.into_bytes()).await.is_err() {
                        break;
                    }
                }
            })
        }

        fn has_read(&self) -> usize {
            self.typed.lock().unwrap().len()
        }
    }

    async fn host() -> Host {
        Host::start(Plan {
            window: Some(ROOM as u32),
            in_the_clear: true,
            ..Plan::default()
        })
        .await
    }

    /// A real pane with a shell that is up.
    async fn pane(id: u64, host: &Host, spec: NativeSshSpec) -> (Arc<DaemonPane>, Shell) {
        let before = host.seen.count("shell");
        let pane = DaemonPane::spawn_native_ssh(id, SIZE, Box::new(spec), None, || {})
            .expect("spawn the pane");
        until("the shell is up", || host.seen.count("shell") > before).await;
        (pane, host.seen.shell(before))
    }

    fn plain(host: &Host) -> NativeSshSpec {
        let mut spec = host.spec();
        spec.shell_integration = false;
        spec
    }

    fn a_paste(len: usize) -> Vec<u8> {
        (0..).flat_map(|n: u32| n.to_be_bytes()).take(len).collect()
    }

    /// Types more than there is room for, and returns once that is used up.
    async fn too_much(host: &Host, pane: &DaemonPane, shell: &Shell, input: &[u8]) {
        host.seen.hold("room");
        let before = shell.has_read();
        pane.queue_input(input).expect("queued");
        until("the room is used up", || shell.has_read() == before + ROOM).await;
    }

    async fn shows_it_all(pane: &DaemonPane) {
        let last = format!("line {}.", LINES - 1);
        until("the pane shows what the shell printed", || {
            let (segments, ..) = pane.scrollback_snapshot();
            let shown: Vec<u8> = segments.into_iter().flat_map(|s| s.bytes).collect();
            String::from_utf8_lossy(&shown).contains(&last)
        })
        .await;
    }

    /// Waits until a connection is stuck handing over what a shell `prints` and
    /// nobody takes. `sent` counts what is asked of the connection meanwhile,
    /// without a pause: it stands still then. It would for want of a turn, too,
    /// on a busy machine, so this one has to get many in the meantime.
    pub(super) async fn stuck(
        prints: tokio::task::JoinHandle<()>,
        sent: impl Fn() -> usize,
    ) -> usize {
        tokio::time::timeout(TOO_LONG, async {
            prints.await.expect("the shell prints");
            let (mut before, mut turns) = (sent(), 0);
            while turns < 40 {
                tokio::time::sleep(Duration::from_millis(5)).await;
                turns = if sent() == before { turns + 1 } else { 0 };
                before = sent();
            }
            before
        })
        .await
        .expect("the connection never got stuck")
    }

    #[test]
    fn output_and_other_panes_go_on_and_so_does_the_input_once_there_is_room() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            let host = host().await;
            let (stuck, shell) = pane(81, &host, plain(&host)).await;
            let (other, others) = pane(82, &host, plain(&host)).await;
            assert_eq!(host.seen.taken(), 1, "two panes on one connection");
            let paste = a_paste(1 << 20);
            too_much(&host, &stuck, &shell, &paste).await;

            shell.prints();
            shows_it_all(&stuck).await;
            others.prints();
            shows_it_all(&other).await;
            other.queue_input(b"ls\n").expect("queued");
            until("the other pane's input is in", || others.has_read() == 3).await;
            assert_eq!(shell.has_read(), ROOM, "there was no room for more");

            host.seen.release();
            until("the rest is in", || shell.has_read() >= paste.len()).await;
            assert!(*shell.typed.lock().unwrap() == paste, "all of it, in order");
        });
    }

    #[test]
    fn a_new_size_does_not_wait_for_the_input() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            let host = host().await;
            let (pane, shell) = pane(83, &host, plain(&host)).await;
            let paste = a_paste(1 << 20);
            too_much(&host, &pane, &shell, &paste).await;

            pane.resize(WinSize { cols: 100, ..SIZE });
            pane.resize(WinSize { cols: 120, ..SIZE });
            until("the host is told", || host.seen.count("size 120x24") == 1).await;
            assert_eq!(shell.has_read(), ROOM);

            host.seen.release();
            until("the rest is in", || shell.has_read() >= paste.len()).await;
            assert!(*shell.typed.lock().unwrap() == paste, "all of it, in order");
            assert_eq!(host.seen.count("size 120x24"), 1);
        });
    }

    /// The shell is hung up, too: a host may put off acting on the close until
    /// its program has read what it was sent.
    #[test]
    fn closing_the_pane_closes_its_channel_and_then_the_connection() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            let host = host().await;
            let (stuck, shell) = pane(84, &host, plain(&host)).await;
            let (other, others) = pane(85, &host, plain(&host)).await;
            too_much(&host, &stuck, &shell, &a_paste(1 << 20)).await;

            stuck.close();
            until("its channel is closed", || {
                host.seen.count("channel closed") == 1
            })
            .await;
            assert_eq!(host.seen.count("signal HUP"), 1);
            others.prints();
            shows_it_all(&other).await;

            too_much(&host, &other, &others, &a_paste(1 << 20)).await;
            other.close();
            until("the connection is closed", || host.seen.closed() == 1).await;
        });
    }

    #[test]
    fn a_shell_or_a_connection_that_ends_ends_the_pane() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            for (n, how) in ["exit", "close", "disconnect"].into_iter().enumerate() {
                let host = host().await;
                let (pane, shell) = pane(86 + n as u64, &host, plain(&host)).await;
                too_much(&host, &pane, &shell, &a_paste(1 << 20)).await;
                let Shell {
                    server, channel, ..
                } = shell;
                match how {
                    "exit" => {
                        server.exit_status_request(channel, 0).await.unwrap();
                        server.eof(channel).await.unwrap();
                    }
                    "close" => server.close(channel).await.unwrap(),
                    _ => server
                        .disconnect(russh::Disconnect::ByApplication, "".into(), "".into())
                        .await
                        .unwrap(),
                }
                until(how, || !pane.alive()).await;
                if how == "exit" {
                    until("its channel is closed", || {
                        host.seen.count("channel closed") == 1
                    })
                    .await;
                    assert_eq!(host.seen.count("signal HUP"), 0, "it is over");
                }
                until("the connection is closed", || host.seen.closed() == 1).await;
            }
        });
    }

    /// The host has the shell read its login script when it likes.
    #[test]
    fn output_goes_on_while_the_login_script_waits() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            let host = Host::start(Plan {
                window: Some(0),
                ..Plan::default()
            })
            .await;
            let mut spec = plain(&host);
            spec.login_script = vec!["echo hello".into()];
            let (pane, shell) = pane(89, &host, spec).await;
            shell.prints();
            shows_it_all(&pane).await;
        });
    }

    /// Input that has to wait, waits in the pane, which takes so much and no
    /// more.
    #[test]
    fn a_pane_takes_only_so_much_input_that_waits() {
        let mgr = SshManager::global();
        mgr.runtime.block_on(async {
            let host = host().await;
            let (pane, shell) = pane(90, &host, plain(&host)).await;
            too_much(&host, &pane, &shell, &a_paste(1 << 20)).await;
            let (mut taken, mut refusals) = (1 << 20, 0);
            // Refused for good, not while the pane is busy.
            while refusals < 100 {
                match pane.queue_input(&[b'x'; 1 << 20]) {
                    Ok(()) => (taken, refusals) = (taken + (1 << 20), 0),
                    Err(_) => {
                        refusals += 1;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                assert!(taken <= 17 << 20, "{taken} bytes are held for the host");
            }
        });
    }

    /// Whoever waits for the input to go in is told that it does not, as on a
    /// pane of this machine.
    #[test]
    fn input_the_host_does_not_take_is_reported() {
        let mgr = SshManager::global();
        let host = mgr.runtime.block_on(host());
        let (pane, shell) = mgr.runtime.block_on(pane(91, &host, plain(&host)));
        host.seen.hold("room");
        let refused = pane
            .write_input(&a_paste(1 << 20))
            .expect_err("there is no room for that much");
        assert!(refused.to_string().contains("the pane took less than"));
        assert_eq!(shell.has_read(), ROOM);
        host.seen.release();
        pane.write_input(b"ls\n").expect("there is room again");
    }

    /// The other half of the lock: nobody takes the pane's output either, so
    /// the connection is stuck handing it over, and what others want of the
    /// connection waits in line. Closing the pane gets all of it going.
    #[test]
    fn closing_a_pane_nobody_reads_frees_the_connection() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let channel = conn.open_session_channel().await.expect("a channel");
            channel.request_shell(true).await.expect("a shell");
            let other = conn.open_session_channel().await.expect("a channel");
            other.request_shell(true).await.expect("a shell");
            until("the shells are up", || host.seen.count("shell") == 2).await;

            let bridge = session::make_bridge();
            let pipe = bridge.data_tx.clone();
            let running = tokio::spawn(session::drive_channel(
                channel,
                Vec::new(),
                bridge.data_tx,
                bridge.cmd_rx,
                Arc::clone(&conn),
                None,
                std::future::pending(),
            ));
            let prints = host.seen.shell(0).prints();
            let typed = Arc::new(AtomicUsize::new(0));
            let typing = tokio::spawn({
                let typed = Arc::clone(&typed);
                async move {
                    while other.data(&b"x"[..]).await.is_ok() {
                        typed.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
            let typed = || typed.load(Ordering::SeqCst);
            until("the pane has output nobody takes", || pipe.capacity() == 0).await;
            let stuck_at = stuck(prints, typed).await;

            bridge.handle.close();
            tokio::time::timeout(TOO_LONG, running)
                .await
                .expect("the session went on after its pane was closed")
                .unwrap();
            until("its channel is closed", || {
                host.seen.count("channel closed") == 1
            })
            .await;
            until("the other channel goes on", || typed() > stuck_at).await;
            typing.abort();
            drop((bridge.reader, bridge.writer));
        });
    }

    /// Closed once its shell is up, and before anything is typed.
    #[test]
    fn a_pane_that_is_closed_by_now_has_nothing_typed() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let host = Host::start(Plan::default()).await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            // More than once: nothing said which of the two came first.
            for n in 1..=20 {
                let channel = conn.open_session_channel().await.expect("a channel");
                channel.request_shell(true).await.expect("a shell");
                let bridge = session::make_bridge();
                let running = session::drive_channel(
                    channel,
                    b"echo hello\n".to_vec(),
                    bridge.data_tx,
                    bridge.cmd_rx,
                    Arc::clone(&conn),
                    None,
                    std::future::ready(()),
                );
                tokio::time::timeout(TOO_LONG, running)
                    .await
                    .expect("the session goes on for a pane that is closed");
                until("its channel is closed", || {
                    host.seen.count("channel closed") == n
                })
                .await;
                assert_eq!(host.seen.shell(n - 1).has_read(), 0, "round {n}");
            }
        });
    }

    /// What tells the host waits in line on a connection that is stuck, here
    /// for another channel whose output nobody takes. The pane does not wait
    /// with it: whoever types is told that it does not go in, and whoever reads
    /// that it is over. All the input there is room for is waiting, behind the
    /// first of it or behind the login script.
    #[test]
    fn a_pane_ends_before_its_host_can_be_told() {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            for (id, login) in [(1, vec![]), (2, vec!["echo hello".into()])] {
                let host = Host::start(Plan {
                    window: Some(0),
                    ..Plan::default()
                })
                .await;
                let mut spec = plain(&host);
                spec.login_script = login;
                let session::BridgeEnds {
                    mut reader,
                    mut writer,
                    handle,
                    data_tx,
                    cmd_rx,
                } = session::make_bridge();
                let conn = SharedConnection::default();
                let slot = Arc::clone(&conn);
                let spec = Box::new(spec);
                mgr.spawn_native_session(id, spec, None, SIZE, nobody(), data_tx, cmd_rx, slot);
                until("the shell is up", || host.seen.count("shell") == 1).await;
                let conn = conn.lock().unwrap().upgrade().expect("a connection");

                let taken = Arc::new(AtomicUsize::new(0));
                let types = tokio::task::spawn_blocking({
                    let taken = Arc::clone(&taken);
                    move || loop {
                        match writer.write(&[b'x'; 4096]) {
                            Ok(n) => taken.fetch_add(n, Ordering::SeqCst),
                            Err(refused) => break refused.kind(),
                        };
                    }
                });
                let reads = tokio::task::spawn_blocking(move || {
                    std::io::copy(&mut reader, &mut std::io::sink())
                });
                let taken = || taken.load(Ordering::SeqCst);
                until("there is no more room", || taken() == session::INPUT_ROOM).await;

                let other = conn.open_session_channel().await.expect("a channel");
                other.request_shell(true).await.expect("a shell");
                until("the other shell is up", || host.seen.count("shell") == 2).await;
                let prints = host.seen.shell(1).prints();
                let told = Arc::new(AtomicUsize::new(0));
                let telling = tokio::spawn({
                    let told = Arc::clone(&told);
                    async move {
                        while other.window_change(80, 24, 0, 0).await.is_ok() {
                            told.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
                stuck(prints, || told.load(Ordering::SeqCst)).await;

                handle.close();
                let refused = tokio::time::timeout(TOO_LONG, types)
                    .await
                    .expect("whoever types still waits")
                    .unwrap();
                assert_eq!(refused, std::io::ErrorKind::BrokenPipe);
                assert_eq!(taken(), session::INPUT_ROOM, "no more was taken");
                tokio::time::timeout(TOO_LONG, reads)
                    .await
                    .expect("whoever reads still waits")
                    .unwrap()
                    .unwrap();
                assert_eq!(Arc::strong_count(&conn), 2, "the host has been told");

                telling.abort();
                until("the host is told", || Arc::strong_count(&conn) == 1).await;
                until("the pane's channel is closed", || {
                    host.seen.count("signal HUP") == 1 && host.seen.count("channel closed") >= 1
                })
                .await;
            }
        });
    }
}
