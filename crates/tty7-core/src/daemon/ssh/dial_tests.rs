//! What a dial does when something it waits on never answers: it ends, and
//! lets go of the host for whoever is next in line.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Session};
use russh::{Channel, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::auth::AuthLimits;
use super::broker::PromptBroker;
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
}

/// What the server has seen so far, in order.
#[derive(Default)]
struct Seen {
    events: Mutex<Vec<String>>,
    /// Connections taken, and how many of them the client has closed.
    taken: AtomicUsize,
    closed: AtomicUsize,
}

impl Seen {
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
}

/// A server on a loopback port.
struct Host {
    port: u16,
    seen: Arc<Seen>,
}

impl Host {
    async fn start(plan: Plan) -> Host {
        let seen = Arc::new(Seen::default());
        let config = Arc::new(russh::server::Config {
            inactivity_timeout: None,
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))],
            ..Default::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("bound address").port();
        let taking = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let nth = taking.taken.fetch_add(1, Ordering::SeqCst);
                let handler = Sshd {
                    mute: nth < plan.mute,
                    plan: plan.clone(),
                    seen: Arc::clone(&taking),
                };
                let stream = relayed(socket, Arc::clone(&taking));
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(running) = russh::server::run_stream(config, stream, handler).await {
                        let _ = running.await;
                    }
                });
            }
        });
        Host { port, seen }
    }

    fn spec(&self) -> NativeSshSpec {
        let mut spec = base_spec();
        spec.host = "127.0.0.1".into();
        spec.port = self.port;
        spec.verify_host_keys = false;
        spec
    }
}

/// The server's end of `socket`, by way of a task that notes when the client
/// hangs up. The server itself cannot: one that sits in a handler reads
/// nothing.
fn relayed(socket: tokio::net::TcpStream, seen: Arc<Seen>) -> tokio::io::DuplexStream {
    let (near, far) = tokio::io::duplex(64 * 1024);
    let (mut from_client, mut to_client) = socket.into_split();
    let (mut from_server, mut to_server) = tokio::io::split(near);
    tokio::spawn(async move {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n @ 1..) = from_client.read(&mut buf).await {
            if to_server.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        seen.closed.fetch_add(1, Ordering::SeqCst);
        let _ = to_server.shutdown().await;
    });
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
    });
    far
}

struct Sshd {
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
    conns.values().all(|slot| slot.try_lock().is_ok())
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

    /// The variable pointed at a running [`Agent`], until drop.
    struct Running {
        _dir: tempfile::TempDir,
        old: Option<std::ffi::OsString>,
        _turn: MutexGuard<'static, ()>,
    }

    impl Running {
        fn start(agent: Agent) -> Running {
            let turn = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().expect("scratch directory");
            let path = dir.path().join("agent");
            let listener = tokio::net::UnixListener::bind(&path).expect("bind the agent");
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(serve(agent, stream));
                }
            });
            let old = std::env::var_os("SSH_AUTH_SOCK");
            // SAFETY: nextest runs each test in a process of its own; under a
            // plain `cargo test` the lock keeps this file's tests apart.
            unsafe { std::env::set_var("SSH_AUTH_SOCK", &path) };
            Running {
                _dir: dir,
                old,
                _turn: turn,
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            // SAFETY: as in `start`; the lock is still held here.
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
