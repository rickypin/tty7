//! The SSH agent of this computer, and lending it to a host.
//!
//! A pane whose profile forwards the agent asks its server for that, and the
//! server then opens a channel for each program over there that wants the
//! agent. Such a channel does not say which pane it is for. So it is the
//! connection that has the agent or does not, and it does for as long as one
//! of its panes forwards it.

use std::pin::pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use russh::client::{ChannelOpenHandle, Msg};
use russh::keys::agent::client::AgentClient;
use russh::{Channel, ChannelMsg, ChannelOpenFailure, ChannelReadHalf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// How many programs on a host can be connected to the agent at once. Each has
/// a connection to the agent here for as long as it likes.
pub(super) const MOST_AT_ONCE: usize = 32;

/// How much of what a program sends may wait for the agent to take it: two of
/// the longest messages OpenSSH's agent accepts. A program sends one, and then
/// waits for the answer.
pub(super) const MOST_WAITING: usize = 2 * (256 << 10);

#[cfg(unix)]
type Socket = tokio::net::UnixStream;
#[cfg(windows)]
type Socket = tokio::net::windows::named_pipe::NamedPipeClient;

/// The one agent there is here, for signing in and to forward.
pub(super) async fn connect() -> Result<AgentClient<Socket>, russh::keys::Error> {
    #[cfg(unix)]
    let connecting = AgentClient::connect_env();
    #[cfg(windows)]
    let connecting = async {
        let pipe = std::env::var("SSH_AUTH_SOCK")
            .unwrap_or_else(|_| r"\\.\pipe\openssh-ssh-agent".to_string());
        AgentClient::connect_named_pipe(&pipe).await
    };
    connecting.await
}

/// Whether the server at the other end of a connection can have the agent.
#[derive(Clone)]
pub struct AgentForwarding {
    /// The last loan there was, and what tells that it has ended.
    lent: Arc<Mutex<Option<(Weak<Loan>, watch::Receiver<()>)>>>,
    room: Arc<Semaphore>,
    connect_within: Duration,
}

/// The agent, lent to a host for as long as one of the panes that forward it
/// there holds this. The end of a loan is final: a pane that comes right after
/// begins another, and what was using the agent does not go on with that.
pub struct Loan {
    /// Closes as this is dropped, which is what [`ended`] waits for.
    _open: watch::Sender<()>,
}

/// Returns once the sender of `open` is gone, which is how a loan ends, and a
/// forward or whom it is for.
pub(super) async fn ended(open: &mut watch::Receiver<()>) {
    while open.changed().await.is_ok() {}
}

fn has_ended(lent: &watch::Receiver<()>) -> bool {
    lent.has_changed().is_err()
}

impl AgentForwarding {
    pub(super) fn new(connect_within: Duration) -> Self {
        Self {
            lent: Arc::default(),
            room: Arc::new(Semaphore::new(MOST_AT_ONCE)),
            connect_within,
        }
    }

    /// Why no host should be told of an agent, if there is none here.
    pub(super) async fn is_there(&self) -> Result<(), String> {
        connect_within(self.connect_within).await.map(drop)
    }

    /// For a pane that forwards the agent to hold.
    pub(super) fn lend(&self) -> Arc<Loan> {
        let mut last = self.lent.lock().unwrap();
        let goes_on = last.as_ref().and_then(|(loan, _)| loan.upgrade());
        goes_on.unwrap_or_else(|| {
            let (_open, lent) = watch::channel(());
            let loan = Arc::new(Loan { _open });
            *last = Some((Arc::downgrade(&loan), lent));
            loan
        })
    }

    /// The loan there is now, for [`ended`].
    ///
    /// It is not held here, not even for a moment: that would keep it going
    /// after the last pane has let go of it.
    pub(super) fn lent(&self) -> Option<watch::Receiver<()>> {
        let last = self.lent.lock().unwrap();
        let (_, lent) = last.as_ref()?;
        (!has_ended(lent)).then(|| lent.clone())
    }

    /// Answers a server that opens a channel to the agent, and carries the
    /// channel to its end if it can have it.
    pub(super) fn serve(&self, host: String, channel: Channel<Msg>, reply: ChannelOpenHandle) {
        let within = self.connect_within;
        self.serve_with(host, channel, reply, async move {
            Ok(connect_within(within).await?.into_inner())
        });
    }

    /// [`serve`](Self::serve), with the agent that `connecting` comes to.
    ///
    /// All of it on a task of its own. The connection stands still until this
    /// returns, and it is what the answer goes through. But the loan the
    /// channel is under is the one there is now: by the time the task has its
    /// first turn, another may have begun.
    fn serve_with<A: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        host: String,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        connecting: impl Future<Output = Result<A, String>> + Send + 'static,
    ) {
        let lent = self.lent();
        let forwarding = self.clone();
        tokio::spawn(async move {
            forwarding
                .join(&host, channel, reply, lent, connecting)
                .await;
        });
    }

    /// Joins `channel` to the agent for as long as the loan lasts.
    async fn join<A: AsyncRead + AsyncWrite + Unpin>(
        &self,
        host: &str,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        lent: Option<watch::Receiver<()>>,
        connecting: impl Future<Output = Result<A, String>>,
    ) {
        let (mut lent, agent, room) = match self.agent_for_the_host(lent, connecting).await {
            Ok(agent) => agent,
            Err(why) => {
                log::warn!("{host} asked for the SSH agent and does not get it: {why}");
                let no = ChannelOpenFailure::AdministrativelyProhibited;
                return reply.reject(no).await;
            }
        };
        let (mut from_host, to_host) = channel.split();
        let mut accept = pin!(reply.accept());
        let mut accepted = false;
        // What is sent to the host waits in line on a connection that may be
        // stuck. Neither the agent nor the room waits with it: both are gone
        // when this is over, whatever it was doing.
        let carried = tokio::select! {
            biased;
            () = ended(&mut lent) => Ok(()),
            carried = async {
                let _room = room;
                accept.as_mut().await;
                accepted = true;
                carry(&mut from_host, to_host.make_writer(), agent).await
            } => carried,
        };
        if let Err(why) = carried {
            log::warn!("{host} is cut off from the SSH agent: {why}");
        }
        // The connection may be stuck handing over what nobody takes here.
        drop(from_host);
        // An answer that is in line cannot be taken back, and without one the
        // program over there would wait for good.
        if !accepted {
            accept.await;
        }
        let _ = to_host.eof().await;
        let _ = to_host.close().await;
    }

    /// The agent and the room for one more to use it, with the loan it is
    /// under.
    async fn agent_for_the_host<A>(
        &self,
        lent: Option<watch::Receiver<()>>,
        connecting: impl Future<Output = Result<A, String>>,
    ) -> Result<(watch::Receiver<()>, A, OwnedSemaphorePermit), String> {
        const NOT_LENT: &str = "no pane on this connection forwards it";
        let mut lent = lent.ok_or(NOT_LENT)?;
        let room = Arc::clone(&self.room)
            .try_acquire_owned()
            .map_err(|_| format!("{MOST_AT_ONCE} programs there are connected to it"))?;
        let agent = tokio::select! {
            () = ended(&mut lent) => return Err(NOT_LENT.to_string()),
            agent = connecting => agent?,
        };
        // The loan may have ended while the last step of that was taken.
        if has_ended(&lent) {
            return Err(NOT_LENT.to_string());
        }
        Ok((lent, agent, room))
    }
}

async fn connect_within(limit: Duration) -> Result<AgentClient<Socket>, String> {
    match tokio::time::timeout(limit, connect()).await {
        Ok(connected) => connected.map_err(|e| e.to_string()),
        Err(_) => Err(format!(
            "the SSH agent did not take a connection within {limit:?}"
        )),
    }
}

/// Passes requests on to the agent and its answers back, until one side has
/// hung up. An error says why the host is cut off before that.
///
/// What the host sends is always taken, whatever the agent does with it: russh
/// hands a connection's data to its channels one packet at a time, and one that
/// takes none holds up every pane on it.
///
/// A program that has sent its last request may still read the answer, so that
/// alone does not end this, and neither is the agent told: OpenSSH's would hang
/// up without an answer, and a named pipe has no way to say it. Once every
/// request is answered there is nothing left to wait for.
async fn carry(
    from_host: &mut ChannelReadHalf,
    mut to_host: impl AsyncWrite + Unpin,
    agent: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<(), &'static str> {
    let (mut from_agent, mut to_agent) = tokio::io::split(agent);
    let mut buf = [0; 8 << 10];
    let (mut requests, mut answers) = (Vec::new(), Vec::new());
    let (mut asked, mut answered) = (Messages::default(), Messages::default());
    let mut no_more_requests = false;
    while !no_more_requests
        || !requests.is_empty()
        || !answers.is_empty()
        || answered.whole < asked.whole
    {
        tokio::select! {
            msg = from_host.wait() => match msg {
                Some(ChannelMsg::Data { data }) => {
                    if requests.len() + data.len() > MOST_WAITING {
                        return Err("the agent does not take what is sent to it");
                    }
                    asked.count(&data);
                    requests.extend_from_slice(&data);
                }
                Some(ChannelMsg::Eof) => no_more_requests = true,
                Some(ChannelMsg::Close) | None => return Ok(()),
                Some(_) => {}
            },
            taken = to_agent.write(&requests), if !requests.is_empty() => match taken {
                Ok(n @ 1..) => drop(requests.drain(..n)),
                _ => return Ok(()),
            },
            read = from_agent.read(&mut buf), if answers.is_empty() => match read {
                Ok(n @ 1..) => {
                    answered.count(&buf[..n]);
                    answers.extend_from_slice(&buf[..n]);
                }
                _ => return Ok(()),
            },
            taken = to_host.write(&answers), if !answers.is_empty() => match taken {
                Ok(n @ 1..) => drop(answers.drain(..n)),
                _ => return Ok(()),
            },
        }
    }
    Ok(())
}

/// Counts the messages that go by one way: each is its length, in four bytes,
/// and that many more.
#[derive(Default)]
struct Messages {
    whole: usize,
    length: Vec<u8>,
    /// How much of the message is to come, once its length is known.
    rest: usize,
}

impl Messages {
    fn count(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let is_length = self.rest == 0;
            let wanted = if is_length {
                4 - self.length.len()
            } else {
                self.rest
            };
            let (these, others) = bytes.split_at(wanted.min(bytes.len()));
            bytes = others;
            if is_length {
                self.length.extend_from_slice(these);
                let Ok(length) = <[u8; 4]>::try_from(self.length.as_slice()) else {
                    continue;
                };
                self.length.clear();
                self.rest = u32::from_be_bytes(length) as usize;
            } else {
                self.rest -= these.len();
            }
            self.whole += usize::from(self.rest == 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::keys::{PrivateKey, PublicKey};
    use russh::{client, server};
    use tokio::io::DuplexStream;
    use tokio::sync::{Notify, mpsc, oneshot};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::daemon::ssh::forward::SshForwardRegistry;

    const TOO_LONG: Duration = Duration::from_secs(20);

    async fn in_time<T>(what: &str, it: impl Future<Output = T>) -> T {
        match tokio::time::timeout(TOO_LONG, it).await {
            Ok(it) => it,
            Err(_) => panic!("never: {what}"),
        }
    }

    async fn until(what: &str, mut so: impl FnMut() -> bool) {
        in_time(what, async {
            while !so() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    /// The client's end of a connection, which leaves what its server asks to
    /// the test.
    struct Client {
        asked: mpsc::UnboundedSender<(Channel<Msg>, ChannelOpenHandle)>,
        gets_stuck: Arc<AtomicBool>,
        goes_on: Arc<Notify>,
    }

    impl client::Handler for Client {
        type Error = russh::Error;

        async fn check_server_key(&mut self, _key: &PublicKey) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn server_channel_open_agent_forward(
            &mut self,
            channel: Channel<Msg>,
            reply: ChannelOpenHandle,
            _session: &mut client::Session,
        ) -> Result<(), Self::Error> {
            let _ = self.asked.send((channel, reply));
            if self.gets_stuck.load(Ordering::SeqCst) {
                self.goes_on.notified().await;
            }
            Ok(())
        }
    }

    struct Server;

    impl server::Handler for Server {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }
    }

    type Opened = Result<Channel<server::Msg>, russh::Error>;

    /// A connection, and the agent there is for its host.
    struct Link {
        forwarding: AgentForwarding,
        server: server::Handle,
        asked: mpsc::UnboundedReceiver<(Channel<Msg>, ChannelOpenHandle)>,
        gets_stuck: Arc<AtomicBool>,
        goes_on: Arc<Notify>,
        _client: client::Handle<Client>,
    }

    impl Link {
        async fn up() -> Link {
            let (near, far) = tokio::io::duplex(64 << 10);
            let config = server::Config {
                auth_rejection_time_initial: Some(Duration::ZERO),
                keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))],
                ..Default::default()
            };
            let running = tokio::spawn(server::run_stream(Arc::new(config), far, Server));
            let (tell, asked) = mpsc::unbounded_channel();
            let gets_stuck = Arc::<AtomicBool>::default();
            let goes_on = Arc::<Notify>::default();
            let client = Client {
                asked: tell,
                gets_stuck: Arc::clone(&gets_stuck),
                goes_on: Arc::clone(&goes_on),
            };
            let mut client = client::connect_stream(Default::default(), near, client)
                .await
                .expect("client handshake");
            let running = running.await.unwrap().expect("server handshake");
            let server = running.handle();
            tokio::spawn(running);
            let auth = client.authenticate_none("tester").await;
            assert!(auth.expect("auth round trip").success());
            Link {
                forwarding: AgentForwarding::new(TOO_LONG),
                server,
                asked,
                gets_stuck,
                goes_on,
                _client: client,
            }
        }

        /// A program on the host connects to the agent: what comes of it over
        /// there, and what the client is asked.
        async fn program(&mut self) -> (JoinHandle<Opened>, Channel<Msg>, ChannelOpenHandle) {
            let server = self.server.clone();
            let opened = tokio::spawn(async move { server.channel_open_agent().await });
            let asked = in_time("the client is asked", self.asked.recv()).await;
            let (channel, reply) = asked.expect("the connection is up");
            (opened, channel, reply)
        }

        fn join(
            &self,
            channel: Channel<Msg>,
            reply: ChannelOpenHandle,
            connecting: impl Future<Output = Result<DuplexStream, String>> + Send + 'static,
        ) {
            self.forwarding
                .serve_with("host".to_string(), channel, reply, connecting);
        }

        /// A program that is let in, and the agent's end of it.
        async fn joined(&mut self) -> (Channel<server::Msg>, DuplexStream) {
            let (opened, channel, reply) = self.program().await;
            let (here, agent) = tokio::io::duplex(1024);
            self.join(channel, reply, std::future::ready(Ok(here)));
            let opened = in_time("it is answered", opened).await.unwrap();
            (opened.expect("let in"), agent)
        }

        /// Nothing that is to go out does from here on, until `goes_on` says so.
        async fn is_stuck(&mut self) {
            self.gets_stuck.store(true, Ordering::SeqCst);
            let _ = self.program().await;
        }

        fn room(&self) -> usize {
            self.forwarding.room.available_permits()
        }
    }

    async fn is_asked(agent: &mut DuplexStream) {
        let mut request = [0; 5];
        let read = in_time("the agent is asked", agent.read_exact(&mut request)).await;
        read.expect("it is not hung up on");
    }

    async fn is_hung_up_on(agent: &mut DuplexStream) {
        let read = in_time("the agent is hung up on", agent.read(&mut [0; 5])).await;
        assert_eq!(read.expect("the end"), 0);
    }

    async fn is_refused(opened: JoinHandle<Opened>) {
        let opened = in_time("it is answered", opened).await.unwrap();
        assert!(
            matches!(
                opened,
                Err(russh::Error::ChannelOpenFailure(
                    ChannelOpenFailure::AdministrativelyProhibited
                ))
            ),
            "{opened:?}"
        );
    }

    async fn ends(program: &mut Channel<server::Msg>) {
        in_time("the program is hung up on", async {
            while program.wait().await.is_some() {}
        })
        .await;
    }

    const REQUEST: &[u8] = &[0, 0, 0, 1, 11];

    #[tokio::test]
    async fn the_next_loan_does_not_carry_on_the_one_before() {
        let mut link = Link::up().await;
        let loan = link.forwarding.lend();
        let (mut program, mut agent) = link.joined().await;
        program.data(REQUEST).await.expect("ask");
        is_asked(&mut agent).await;

        // Nothing else has a turn between these two, on the one thread there is.
        drop(loan);
        let _next = link.forwarding.lend();
        is_hung_up_on(&mut agent).await;
        ends(&mut program).await;

        let (program, mut agent) = link.joined().await;
        program.data(REQUEST).await.expect("ask");
        is_asked(&mut agent).await;
    }

    #[tokio::test]
    async fn an_agent_taken_back_while_it_is_being_connected_to_is_refused() {
        for (connects, lent_again) in [(false, false), (true, false), (true, true)] {
            let mut link = Link::up().await;
            let loan = link.forwarding.lend();
            let (opened, channel, reply) = link.program().await;
            let (connected, connecting) = oneshot::channel();
            link.join(channel, reply, async { Ok(connecting.await.unwrap()) });
            until("it is under way", || link.room() < MOST_AT_ONCE).await;

            drop(loan);
            let _next = lent_again.then(|| link.forwarding.lend());
            let (here, mut agent) = tokio::io::duplex(1024);
            let mut late = Some(connected);
            if connects {
                let _ = late.take().unwrap().send(here);
            }
            is_refused(opened).await;
            if connects {
                is_hung_up_on(&mut agent).await;
            }
            assert_eq!(link.room(), MOST_AT_ONCE);
        }
    }

    /// No task has a turn between these, on the one thread there is, so the one
    /// that connects finds the last loan and has never seen the one before.
    #[tokio::test]
    async fn a_request_is_not_let_in_by_a_loan_that_began_after_it() {
        for lent_before in [true, false] {
            let mut link = Link::up().await;
            let loan = lent_before.then(|| link.forwarding.lend());
            let (opened, channel, reply) = link.program().await;
            let (here, mut agent) = tokio::io::duplex(1024);
            link.join(channel, reply, std::future::ready(Ok(here)));
            drop(loan);
            let _next = link.forwarding.lend();
            is_refused(opened).await;
            is_hung_up_on(&mut agent).await;
        }
    }

    #[tokio::test]
    async fn an_agent_taken_back_in_the_turn_that_connects_to_it_is_refused() {
        let mut link = Link::up().await;
        let loan = link.forwarding.lend();
        let (opened, channel, reply) = link.program().await;
        let (here, mut agent) = tokio::io::duplex(1024);
        link.join(channel, reply, async {
            drop(loan);
            Ok(here)
        });
        is_refused(opened).await;
        is_hung_up_on(&mut agent).await;
        assert_eq!(link.room(), MOST_AT_ONCE);
    }

    /// Also while another thread looks whether there is one, which must not
    /// keep it going.
    #[test]
    fn a_loan_has_ended_once_nobody_holds_it() {
        let forwarding = AgentForwarding::new(TOO_LONG);
        let done = AtomicBool::new(false);
        let went_on = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    forwarding.lent();
                }
            });
            let went_on = (0..20_000).filter(|_| {
                let loan = forwarding.lend();
                let lent = forwarding.lent();
                drop(loan);
                !lent.is_some_and(|lent| has_ended(&lent))
            });
            let went_on = went_on.count();
            done.store(true, Ordering::SeqCst);
            went_on
        });
        assert_eq!(went_on, 0);
    }

    /// Not even for as long as it takes to find that out: a request that comes in
    /// just then would be let in.
    #[test]
    fn a_pane_that_is_closed_begins_no_loan() {
        let forwarding = AgentForwarding::new(TOO_LONG);
        let forwards = SshForwardRegistry::default();
        assert!(forwards.lend_agent(1, &forwarding).is_none());
        assert!(forwarding.lent.lock().unwrap().is_none());
    }

    /// The goodbye to a program that is let in waits then, and so does the answer
    /// to some of the others, of which there are more than fit in the queue.
    #[tokio::test]
    async fn a_stuck_connection_keeps_neither_the_agent_nor_room() {
        const WAIT: usize = 12;
        let mut link = Link::up().await;
        let loan = link.forwarding.lend();
        let (mut program, agent) = link.joined().await;
        let mut agents = vec![agent];
        let (mut waiting, mut asked) = (Vec::new(), Vec::new());
        for _ in 0..WAIT {
            let (opened, channel, reply) = link.program().await;
            waiting.push(opened);
            asked.push((channel, reply));
        }
        link.is_stuck().await;
        let connected = Arc::<AtomicUsize>::default();
        for (channel, reply) in asked {
            let (here, agent) = tokio::io::duplex(1024);
            agents.push(agent);
            let connected = Arc::clone(&connected);
            link.join(channel, reply, async move {
                connected.fetch_add(1, Ordering::SeqCst);
                Ok(here)
            });
        }
        until("all are connected", || {
            connected.load(Ordering::SeqCst) == WAIT
        })
        .await;

        drop(loan);
        for agent in &mut agents {
            is_hung_up_on(agent).await;
        }
        until("there is room again", || link.room() == MOST_AT_ONCE).await;

        link.goes_on.notify_one();
        ends(&mut program).await;
        for opened in waiting {
            let opened = in_time("it is answered", opened).await.unwrap();
            ends(&mut opened.expect("the answer was in line")).await;
        }
    }

    #[test]
    fn messages_are_counted_however_they_are_cut_up() {
        let bytes = [
            0, 0, 0, 1, 11, 0, 0, 0, 3, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 2, 9,
        ];
        for cut in 1..=bytes.len() {
            let mut messages = Messages::default();
            bytes.chunks(cut).for_each(|part| messages.count(part));
            assert_eq!(
                messages.whole, 3,
                "in parts of {cut}: the last one is not over"
            );
            messages.count(&[9]);
            assert_eq!(messages.whole, 4, "in parts of {cut}");
        }
    }
}
