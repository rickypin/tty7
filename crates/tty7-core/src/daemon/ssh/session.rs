use std::future::Future;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use russh::client::Msg;
use russh::{Channel, ChannelMsg, Sig};

use crate::daemon::install::ProvedServer;
use crate::daemon::protocol::WinSize;
use crate::daemon::remote_link::RemoteEntry;

use super::agent::AgentForwarding;
use super::forward::{AgentOnLoan, RemoteForwardTable};
use super::{ConnectionKey, HostKeyChecks};

const DATA_CHANNEL_DEPTH: usize = 16;

/// How much input may wait for the channel to take it, before the shell is up
/// too. A write for which there is no room blocks, as one to a pty does, so
/// that the pane notices a host that takes nothing, and keeps the rest itself.
pub(super) const INPUT_ROOM: usize = 64 << 10;

/// How long a connection the server refused a session on is passed over when
/// the cache hands one out. Nothing tells us when one of its sessions closes,
/// so after this it is asked again: one refused round trip if it is still
/// full, a free slot if a pane on it has gone since.
const SATURATION_HOLD: Duration = Duration::from_secs(30);

/// How long a channel open may wait for the server's answer before the
/// connection it was asked on is written off. Only for the opens the server
/// answers by itself (session, direct-streamlocal) — not direct-tcpip, whose
/// answer waits on a connect of the server's own.
///
/// One round trip on a healthy link. A connection whose peer stopped
/// answering — a stalled path, a host that rebooted under it — never answers
/// and never errors either: its TCP socket stays established for as long as
/// nothing is sent on it, and russh waits on the confirmation for ever. Every
/// open on such a connection used to hang, the cache kept handing it out, and
/// the link it backed showed "connected" while nothing could reach the
/// machine.
#[cfg(not(test))]
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long whoever wants a remote forward, or wants one gone, waits for the
/// server's answer. One round trip on a healthy link. On one that has just
/// died the answer never comes, and the keepalive, which would end the wait,
/// takes most of a minute or is switched off.
///
/// Below what a window gives the daemon for a request about forwards, so that
/// the reason reaches it.
#[cfg(not(test))]
const FORWARD_ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const FORWARD_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

pub type SharedConnection = Arc<Mutex<Weak<SshConnection>>>;

pub enum ChannelCmd {
    Data(Input),
    Resize(WinSize),
    Close,
}

/// Input on its way to the channel. It takes up room until it is dropped,
/// which is once the channel has taken it, or never will.
pub struct Input {
    bytes: Vec<u8>,
    room: Arc<InputRoom>,
}

#[derive(Default)]
struct InputRoom {
    state: Mutex<RoomState>,
    changed: Condvar,
}

#[derive(Default)]
struct RoomState {
    taken: usize,
    /// The session is over, and takes nothing more.
    closed: bool,
}

impl InputRoom {
    fn state(&self) -> MutexGuard<'_, RoomState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits until there is room for `bytes`, of which there must not be more
    /// than [`INPUT_ROOM`]. None once there will not be any.
    fn wait_for(self: &Arc<Self>, bytes: &[u8]) -> Option<Input> {
        let mut state = self.state();
        while !state.closed && state.taken + bytes.len() > INPUT_ROOM {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if state.closed {
            return None;
        }
        state.taken += bytes.len();
        Some(Input {
            bytes: bytes.to_vec(),
            room: Arc::clone(self),
        })
    }

    fn close(&self) {
        self.state().closed = true;
        self.changed.notify_all();
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.room.state().taken -= self.bytes.len();
        self.room.changed.notify_one();
    }
}

/// What a pane asks of its session. No more input is taken once this is gone,
/// and whoever waits for room is told: that must not hang on the input that is
/// still around, which can be anywhere by then.
pub struct PaneCommands {
    asked: tokio::sync::mpsc::UnboundedReceiver<ChannelCmd>,
    room: Arc<InputRoom>,
}

impl PaneCommands {
    async fn next(&mut self) -> Option<ChannelCmd> {
        self.asked.recv().await
    }
}

impl Drop for PaneCommands {
    fn drop(&mut self) {
        self.room.close();
    }
}

fn no_session() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "ssh channel closed")
}

pub struct SshSessionHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<ChannelCmd>,
}

impl SshSessionHandle {
    pub fn resize(&self, size: WinSize) {
        let _ = self.cmd_tx.send(ChannelCmd::Resize(size));
    }

    pub fn close(&self) {
        let _ = self.cmd_tx.send(ChannelCmd::Close);
    }

    fn send_data(&self, input: Input) -> io::Result<()> {
        self.cmd_tx
            .send(ChannelCmd::Data(input))
            .map_err(|_| no_session())
    }
}

pub struct SshReader {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    leftover: Vec<u8>,
    pos: usize,
}

impl Read for SshReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.leftover.len() {
            match self.rx.blocking_recv() {
                Some(data) if !data.is_empty() => {
                    self.leftover = data;
                    self.pos = 0;
                }
                Some(_) => continue,
                None => return Ok(0),
            }
        }
        let n = (self.leftover.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.leftover[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

pub struct SshWriter {
    handle: Arc<SshSessionHandle>,
    room: Arc<InputRoom>,
}

impl Write for SshWriter {
    /// Blocks while there is no room, at most until the session ends, and
    /// fails then.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(INPUT_ROOM);
        let input = self.room.wait_for(&buf[..n]).ok_or_else(no_session)?;
        self.handle.send_data(input)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct BridgeEnds {
    pub reader: SshReader,
    pub writer: SshWriter,
    pub handle: Arc<SshSessionHandle>,
    pub data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    pub cmd_rx: PaneCommands,
}

pub fn make_bridge() -> BridgeEnds {
    let (data_tx, data_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(DATA_CHANNEL_DEPTH);
    let (cmd_tx, asked) = tokio::sync::mpsc::unbounded_channel::<ChannelCmd>();
    let handle = Arc::new(SshSessionHandle { cmd_tx });
    let room = Arc::<InputRoom>::default();
    BridgeEnds {
        reader: SshReader {
            rx: data_rx,
            leftover: Vec::new(),
            pos: 0,
        },
        writer: SshWriter {
            handle: handle.clone(),
            room: Arc::clone(&room),
        },
        handle,
        data_tx,
        cmd_rx: PaneCommands { asked, room },
    }
}

fn pixels(size: WinSize) -> (u32, u32) {
    (
        u32::from(size.cols).saturating_mul(u32::from(size.cell_w)),
        u32::from(size.rows).saturating_mul(u32::from(size.cell_h)),
    )
}

/// Runs a shell's channel, `login` typed into it first, until the shell or the
/// pane ends.
///
/// Nothing in here waits for anything else in here. A host whose program has
/// stopped reading takes no input for as long as it likes, and russh hands a
/// connection's output to its channels one packet at a time: while one of them
/// does not take its own, every other channel stands still, and so does the
/// word that the host takes input again.
pub async fn drive_channel(
    channel: Channel<Msg>,
    login: Vec<u8>,
    data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
    mut cmd_rx: PaneCommands,
    _conn: Arc<SshConnection>,
    agent: Option<AgentOnLoan<'_>>,
    pane_closed: impl Future<Output = ()>,
) {
    let (mut from_shell, to_shell) = channel.split();
    let (typed, mut waiting) = tokio::sync::mpsc::unbounded_channel::<Input>();
    let (resized, mut size) = tokio::sync::watch::channel(None::<WinSize>);

    let output = async {
        while let Some(msg) = from_shell.wait().await {
            let data = match msg {
                ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => data,
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => continue,
            };
            if data_tx.send(data.to_vec()).await.is_err() {
                return false;
            }
        }
        true
    };
    // Out here to outlive the write: there would be room again otherwise when
    // the write is cut short, and the next one would be told that it went in.
    let mut writing = None::<Input>;
    // Never cut short but by the end of the session: how much of a write that
    // is given up has gone out, russh does not say.
    let input = async {
        let _ = to_shell.data(&login[..]).await;
        while let Some(next) = waiting.recv().await {
            let next = writing.insert(next);
            let _ = to_shell.data(&next.bytes[..]).await;
            writing = None;
        }
    };
    // Between two packets of a write, if one is under way: a new size takes up
    // none of the room for input, as it goes past what is typed on a pty.
    let resizes = async {
        while size.changed().await.is_ok() {
            let latest = *size.borrow_and_update();
            if let Some(size) = latest {
                let (pw, ph) = pixels(size);
                let _ = to_shell
                    .window_change(u32::from(size.cols), u32::from(size.rows), pw, ph)
                    .await;
            }
        }
    };
    let commands = async {
        loop {
            match cmd_rx.next().await {
                Some(ChannelCmd::Data(input)) => drop(typed.send(input)),
                Some(ChannelCmd::Resize(size)) => drop(resized.send_replace(Some(size))),
                Some(ChannelCmd::Close) | None => break,
            }
        }
    };
    // In no fixed order: tokio lets a task do only so much in one turn, and
    // whatever always came first could use that up every time.
    let session = async {
        tokio::select! {
            ended = output => ended,
            () = input => false,
            () = resizes => false,
            () = commands => false,
        }
    };
    // But the pane's end goes before all of it, or a pane that is closed by
    // now would still have its login script typed.
    let shell_ended = tokio::select! {
        biased;
        () = pane_closed => false,
        ended = session => ended,
    };

    // The pane first: what follows waits in line on a connection that may be
    // stuck, and neither whoever types nor whoever reads is to wait with it.
    // Nor is the host to have the agent until then.
    drop(cmd_rx);
    drop(data_tx);
    drop(agent);
    // Then the connection, which may be stuck handing over output that nobody
    // takes, and would not get to what follows.
    drop(from_shell);
    // What closing a terminal does to a shell. A channel close does it too,
    // but OpenSSH first waits for the program to read the input it has been
    // sent, and russh keeps the close back while it holds input there was no
    // room for: either can take forever.
    if !shell_ended {
        let _ = to_shell.signal(Sig::HUP).await;
    }
    // Every way out closes, not only the pane's own Close. A pane whose
    // reader is gone leaves a shell still running on the far side, and only
    // a CHANNEL_CLOSE from here gives sshd that session back. After a close
    // the server sent first, both of these put nothing on the wire.
    let _ = to_shell.eof().await;
    let _ = to_shell.close().await;
}

/// A session channel for one command, closed whichever way its holder leaves.
///
/// russh sends nothing for a `Channel` that is dropped. Its one close-on-drop
/// sits behind `into_stream`, and a command's output is read with `wait`, not
/// through a stream. Left to the holder, a `?` after the open or the timeout
/// wrapped around the whole exchange leaves the channel open on the server
/// for as long as the connection lives — and sshd counts every one of those
/// against `MaxSessions`, refusing the eleventh.
pub struct CommandChannel {
    channel: Option<Channel<Msg>>,
    runtime: tokio::runtime::Handle,
}

impl CommandChannel {
    fn new(channel: Channel<Msg>) -> Self {
        Self {
            channel: Some(channel),
            // Taken here, on the runtime by construction, rather than looked
            // up in `drop`, which runs wherever the holder is let go.
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// The channel itself, for a holder that closes it from here on.
    pub(super) fn into_inner(mut self) -> Channel<Msg> {
        self.channel.take().expect("held until drop")
    }
}

impl std::ops::Deref for CommandChannel {
    type Target = Channel<Msg>;

    fn deref(&self) -> &Channel<Msg> {
        self.channel.as_ref().expect("held until drop")
    }
}

impl std::ops::DerefMut for CommandChannel {
    fn deref_mut(&mut self) -> &mut Channel<Msg> {
        self.channel.as_mut().expect("held until drop")
    }
}

impl Drop for CommandChannel {
    fn drop(&mut self) {
        // `close` only queues the CHANNEL_CLOSE for the session task, which
        // outlives this channel and writes it — the same best effort russh's
        // own close-on-drop makes. A channel the server closed first is
        // already out of the session's table, so this puts nothing more on
        // the wire for it.
        if let Some(channel) = self.channel.take() {
            self.runtime.spawn(async move {
                let _ = channel.close().await;
            });
        }
    }
}

/// sshd's answer to a session open once the connection's `MaxSessions` are
/// all taken, by channels still running or by ones never closed. It says
/// nothing about this channel and everything about the connection — which is
/// full, not broken: every session already on it keeps working.
fn refuses_every_session(e: &russh::Error) -> bool {
    matches!(
        e,
        russh::Error::ChannelOpenFailure(russh::ChannelOpenFailure::ConnectFailed)
    )
}

/// A connection of another host's, carried by an [`SshConnection`].
pub struct Tunnel {
    pub(super) stream: russh::ChannelStream<Msg>,
    _in_use: tokio::sync::watch::Sender<()>,
}

pub struct SshConnection {
    /// Not behind a lock. Every request on it takes `&self` and waits on a
    /// reply of its own, and a lock held across that wait — a full network
    /// round trip — made every pane on the connection open its channel after
    /// the one before it: a workspace of twenty tabs on a 300ms link took ten
    /// seconds to come back, one tab at a time.
    ///
    /// Shared with the opens of [`SshConnection::open_tunnel`] alone, which
    /// give it up when `in_use` says that nobody is left.
    handle: Arc<russh::client::Handle<super::handler::ClientHandler>>,
    /// Watched for whether anybody still uses the connection. Every
    /// [`Tunnel`] holds one of these besides: it keeps the connection up
    /// without holding this struct.
    in_use: tokio::sync::watch::Sender<()>,
    #[allow(dead_code)]
    key: ConnectionKey,
    host_keys: HostKeyChecks,
    remote_forwards: RemoteForwardTable,
    agent: AgentForwarding,
    alive: AtomicBool,
    remote_entry: tokio::sync::Mutex<Option<RemoteEntry>>,
    /// What this connection's server probe proved, once it has. See
    /// [`SshConnection::proved_server`].
    proved_server: Mutex<Option<ProvedServer>>,
    /// When the server last refused a session here for being at its limit.
    /// See [`SshConnection::is_saturated`].
    saturated_at: Mutex<Option<Instant>>,
}

impl SshConnection {
    pub(super) fn new(
        handle: russh::client::Handle<super::handler::ClientHandler>,
        key: ConnectionKey,
        host_keys: HostKeyChecks,
        remote_forwards: RemoteForwardTable,
        agent: AgentForwarding,
    ) -> Arc<Self> {
        Arc::new(Self {
            handle: Arc::new(handle),
            in_use: tokio::sync::watch::channel(()).0,
            key,
            host_keys,
            remote_forwards,
            agent,
            alive: AtomicBool::new(true),
            remote_entry: tokio::sync::Mutex::new(None),
            proved_server: Mutex::new(None),
            saturated_at: Mutex::new(None),
        })
    }

    #[allow(dead_code)]
    pub fn key(&self) -> &ConnectionKey {
        &self.key
    }

    /// Which host keys were checked when this was made.
    pub(super) fn host_keys(&self) -> &HostKeyChecks {
        &self.host_keys
    }

    pub(super) fn agent(&self) -> &AgentForwarding {
        &self.agent
    }

    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        !self.handle.is_closed()
    }

    pub(super) fn mark_dead(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    /// Whether the server recently refused a session here because every one
    /// it allows on this connection is taken (sshd's `MaxSessions`, ten by
    /// default — one per remote pane).
    ///
    /// A full connection is not a dead one. Retiring it used to be the answer,
    /// and it took the connection out of the cache while every pane on it was
    /// still using it: the next pane dialled a fresh link and paid a whole
    /// handshake and server probe for it, and so did everything short-lived
    /// after that, because nothing held the replacement. The cache passes a
    /// full connection over instead and adds another beside it.
    pub fn is_saturated(&self) -> bool {
        self.saturated_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|at| at.elapsed() < SATURATION_HOLD)
    }

    fn set_saturated(&self, saturated: bool) {
        *self
            .saturated_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = saturated.then(Instant::now);
    }

    /// Waits out `open` for at most [`CHANNEL_OPEN_TIMEOUT`]. A connection
    /// that does not answer in time is marked dead, so the cache stops handing
    /// it out and the next open dials a fresh one; whatever is already running
    /// on it is left alone.
    async fn bounded_open<T>(
        &self,
        what: &str,
        open: impl std::future::Future<Output = Result<T, russh::Error>>,
    ) -> Result<T, russh::Error> {
        match tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, open).await {
            Ok(result) => result,
            Err(_) => {
                log::warn!(
                    "ssh {:?}: {what} got no answer in {CHANNEL_OPEN_TIMEOUT:?}; \
                     retiring this connection",
                    self.key
                );
                self.mark_dead();
                Err(russh::Error::ConnectionTimeout)
            }
        }
    }

    pub async fn open_session_channel(&self) -> Result<Channel<Msg>, russh::Error> {
        let opened = self
            .bounded_open("a session channel", self.handle.channel_open_session())
            .await;
        match &opened {
            Ok(_) => self.set_saturated(false),
            Err(e) if refuses_every_session(e) => self.set_saturated(true),
            Err(_) => {}
        }
        opened
    }

    /// A session channel for one command, closed whichever way the caller
    /// leaves it — see [`CommandChannel`].
    pub async fn open_command_channel(&self) -> Result<CommandChannel, russh::Error> {
        self.open_session_channel().await.map(CommandChannel::new)
    }

    /// Not bounded by [`CHANNEL_OPEN_TIMEOUT`]: the server answers a
    /// direct-tcpip open only once its own connect to `host:port` succeeds or
    /// fails, and a target that drops SYNs keeps it waiting a TCP connect
    /// timeout — a minute or more — on a perfectly healthy link. Writing the
    /// connection off then would stop every forward on it (they quit once it
    /// reads dead) and send the next pane to dial and authenticate afresh. A
    /// peer that really has stopped answering is caught by the keepalive,
    /// which fails this open along with the session.
    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Channel<Msg>, russh::Error> {
        self.handle
            .channel_open_direct_tcpip(
                host.to_string(),
                u32::from(port),
                "127.0.0.1".to_string(),
                0,
            )
            .await
    }

    /// A channel to dial another host through, for a caller that may stop
    /// waiting for it.
    ///
    /// russh closes nothing when the answer to an open finds nobody waiting:
    /// the channel, and this host's connection to the target, would stay open
    /// for as long as anything else uses this connection. So the open is a
    /// task of its own, and what comes too late is closed. The task does not
    /// hold the connection up. When nobody else is left on it, both go.
    pub async fn open_tunnel(&self, host: &str, port: u16) -> Result<Tunnel, russh::Error> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let handle = Arc::clone(&self.handle);
        let host = host.to_string();
        let mut in_use = self.in_use.subscribe();
        tokio::spawn(async move {
            let open = handle.channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0);
            tokio::select! {
                // Guarded before it is handed over: whether nobody is there
                // to take it, or whoever was goes before looking, it is closed.
                opened = open => drop(answer.send(opened.map(CommandChannel::new))),
                () = async { while in_use.changed().await.is_ok() {} } => {}
            }
        });
        let channel = answered.await.map_err(|_| russh::Error::Disconnect)??;
        Ok(Tunnel {
            stream: channel.into_inner().into_stream(),
            _in_use: self.in_use.clone(),
        })
    }

    pub async fn open_direct_streamlocal(
        &self,
        socket_path: &str,
    ) -> Result<Channel<Msg>, russh::Error> {
        self.bounded_open(
            "a direct-streamlocal channel",
            self.handle
                .channel_open_direct_streamlocal(socket_path.to_string()),
        )
        .await
    }

    pub async fn remote_entry_or_init<F, Fut>(&self, init: F) -> RemoteEntry
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = RemoteEntry>,
    {
        let mut guard = self.remote_entry.lock().await;
        if let Some(entry) = guard.as_ref() {
            return entry.clone();
        }
        let entry = init().await;
        log::debug!(
            "ssh {:?}: remote workspace entry is {}",
            self.key,
            entry.kind_label()
        );
        *guard = Some(entry.clone());
        entry
    }

    pub async fn set_remote_entry(&self, entry: RemoteEntry) {
        *self.remote_entry.lock().await = Some(entry);
    }

    /// Where this connection's server was proved to be, and the lock that
    /// makes the second pane wait for the first rather than prove it again.
    ///
    /// The memo lives on the connection rather than beside its key, and that
    /// is the whole of the invalidation story for a reconnect: a dropped or
    /// evicted link is a dropped `SshConnection`, and the one dialled in its
    /// place starts with an empty slot. Nothing has to remember to forget.
    /// What does have to remember is anything that changes the server *over
    /// there* while the link stays up — see
    /// [`crate::daemon::install::forget_remote_server`].
    ///
    /// A blocking `Mutex` on purpose: the probe behind it is a chain of
    /// blocking SSH round trips run on a blocking thread, and a pane that
    /// arrives mid-install wants to wait for that install rather than start a
    /// second one.
    pub(crate) fn proved_server(&self) -> std::sync::MutexGuard<'_, Option<ProvedServer>> {
        self.proved_server
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Where this connection's server was last proved to be, or `None` if the
    /// next pane would have to go and ask — including while it is being asked,
    /// since this never waits. A hint for callers deciding whether a failure is
    /// worth re-proving; the answer itself comes from `ensure_remote_server`.
    pub fn remembered_server(&self) -> Option<String> {
        self.proved_server
            .try_lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|proved| proved.binary.clone()))
    }

    /// Asks the server for something on a task of its own, which outlives a
    /// caller that stops waiting. As with [`open_tunnel`](Self::open_tunnel),
    /// it does not hold the connection up: when nobody else is left on it,
    /// both go.
    fn ask_apart(
        &self,
        ask: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let mut in_use = self.in_use.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                () = ask => {}
                () = async { while in_use.changed().await.is_ok() {} } => {}
            }
        })
    }

    /// The port the server forwards, or why it does not. No answer within
    /// [`FORWARD_ANSWER_TIMEOUT`] is a no.
    ///
    /// A yes that comes after that, or when the caller has gone, would leave
    /// the server forwarding a port nobody here knows of. It is taken back.
    /// Until then the port cannot be asked for again, and whoever comes in by
    /// it is turned away.
    pub async fn add_remote_forward(
        &self,
        bind_host: &str,
        bind_port: u16,
        target_host: &str,
        target_port: u16,
    ) -> Result<u16, String> {
        let Some(asker) =
            self.remote_forwards
                .register(bind_host, bind_port, target_host, target_port)
        else {
            return Err(format!(
                "{bind_host}:{bind_port} is already forwarded on this connection, \
                 or the server has yet to answer an earlier request for it"
            ));
        };
        let (answer, answered) = tokio::sync::oneshot::channel();
        let handle = Arc::clone(&self.handle);
        let forwards = self.remote_forwards.clone();
        let host = bind_host.to_string();
        self.ask_apart(async move {
            let requested = handle.tcpip_forward(host.clone(), u32::from(bind_port));
            let real = match requested.await {
                Ok(assigned) if bind_port == 0 => assigned as u16,
                Ok(_) => bind_port,
                Err(e) => {
                    forwards.unregister(&host, bind_port);
                    let _ = answer.send(Err(e.to_string()));
                    return;
                }
            };
            if real != bind_port {
                forwards.rekey(&host, bind_port, real);
            }
            // Being sent is not being taken: the caller can go in between.
            let (take, taken) = tokio::sync::oneshot::channel::<()>();
            let _ = answer.send(Ok((real, take)));
            if taken.await.is_err() {
                let _ = handle
                    .cancel_tcpip_forward(host.clone(), u32::from(real))
                    .await;
                forwards.unregister(&host, real);
            }
        });
        let (real, take) = tokio::time::timeout(FORWARD_ANSWER_TIMEOUT, answered)
            .await
            .map_err(|_| "the server did not answer in time".to_string())?
            .map_err(|_| "the SSH connection is gone".to_string())??;
        asker.told();
        let _ = take.send(());
        Ok(real)
    }

    /// [`cancel_remote_forward`](Self::cancel_remote_forward) for a caller that
    /// is itself waited for: it returns within [`FORWARD_ANSWER_TIMEOUT`]. The
    /// server is told all the same, whenever it listens again.
    pub async fn withdraw_remote_forward(&self, bind_host: &str, bind_port: u16) {
        self.remote_forwards.unregister(bind_host, bind_port);
        let handle = Arc::clone(&self.handle);
        let host = bind_host.to_string();
        let told = self.ask_apart(async move {
            let _ = handle
                .cancel_tcpip_forward(host, u32::from(bind_port))
                .await;
        });
        let _ = tokio::time::timeout(FORWARD_ANSWER_TIMEOUT, told).await;
    }

    /// The ports the server forwards, or was asked to.
    #[cfg(test)]
    pub(super) fn forwards_of_the_server(&self) -> &RemoteForwardTable {
        &self.remote_forwards
    }

    pub async fn cancel_remote_forward(&self, bind_host: &str, bind_port: u16) {
        self.remote_forwards.unregister(bind_host, bind_port);
        let _ = self
            .handle
            .cancel_tcpip_forward(bind_host.to_string(), u32::from(bind_port))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{Exec, FakeSshd};
    use super::*;
    use std::io::Read;

    #[test]
    fn reader_delivers_chunks_then_eofs_on_sender_drop() {
        let mut bridge = make_bridge();
        bridge.data_tx.try_send(b"hello ".to_vec()).unwrap();
        bridge.data_tx.try_send(b"world".to_vec()).unwrap();

        let mut buf = [0u8; 64];
        let n = bridge.reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello ");
        let n = bridge.reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"world");

        drop(bridge.data_tx);
        assert_eq!(bridge.reader.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn reader_preserves_chunk_tail_across_reads() {
        let mut bridge = make_bridge();
        bridge.data_tx.try_send(b"abcdef".to_vec()).unwrap();
        let mut small = [0u8; 4];
        let n = bridge.reader.read(&mut small).unwrap();
        assert_eq!(&small[..n], b"abcd");
        let n = bridge.reader.read(&mut small).unwrap();
        assert_eq!(&small[..n], b"ef");
    }

    #[test]
    fn bounded_channel_applies_backpressure_until_drained() {
        let mut bridge = make_bridge();
        for i in 0..DATA_CHANNEL_DEPTH {
            bridge
                .data_tx
                .try_send(vec![i as u8])
                .expect("within capacity");
        }
        assert!(bridge.data_tx.try_send(vec![0xff]).is_err());

        let mut buf = [0u8; 8];
        let n = bridge.reader.read(&mut buf).unwrap();
        assert_eq!(n, 1);
        assert!(bridge.data_tx.try_send(vec![0xff]).is_ok());
    }

    /// A pane is typed into before its shell is up, and may be typed into a
    /// byte at a time: as long as it fits, none of it waits.
    #[test]
    fn a_write_waits_for_room_and_no_longer_than_the_session() {
        let BridgeEnds {
            mut writer,
            mut cmd_rx,
            ..
        } = make_bridge();
        let mut taken = || match cmd_rx.asked.try_recv() {
            Ok(ChannelCmd::Data(input)) => Some(input),
            _ => None,
        };
        let (told, writes) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..INPUT_ROOM {
                writer.write_all(b"x").expect("there is room");
            }
            told.send(Ok(0)).unwrap();
            for len in [INPUT_ROOM + 1, 1] {
                told.send(writer.write(&vec![b'y'; len])).unwrap();
            }
        });
        let long = Duration::from_secs(10);
        let short = Duration::from_millis(100);
        writes.recv_timeout(long).expect("all of it fits").unwrap();

        let first = taken().expect("the first byte");
        assert_eq!(first.bytes, b"x");
        drop(first);
        assert!(writes.recv_timeout(short).is_err(), "not enough room yet");
        for _ in 1..INPUT_ROOM {
            drop(taken().expect("another byte"));
        }
        let written = writes.recv_timeout(long).expect("there is room now");
        assert_eq!(written.unwrap(), INPUT_ROOM, "as much as there is room for");

        // The session ends with input still on its way somewhere.
        let _on_its_way = taken().expect("what takes up all the room");
        assert!(writes.recv_timeout(short).is_err(), "there is no room left");
        drop(cmd_rx);
        let refused = writes.recv_timeout(long).expect("the session is over");
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    /// The pane's reader is gone before the shell's first byte, and the
    /// shell keeps running: the one exit from `drive_channel` that used to
    /// drop the channel with the far side none the wiser.
    #[tokio::test]
    async fn a_pane_that_is_gone_closes_the_shell_channel_behind_it() {
        let sshd = FakeSshd::connect(Exec::Hangs, None).await;
        let channel = sshd
            .conn
            .open_session_channel()
            .await
            .expect("open the shell channel");
        channel.request_shell(true).await.expect("shell request");

        let BridgeEnds {
            reader,
            writer: _writer,
            handle: _handle,
            data_tx,
            cmd_rx,
        } = make_bridge();
        drop(reader);

        let (login, open) = (Vec::new(), std::future::pending());
        let conn = sshd.conn.clone();
        drive_channel(channel, login, data_tx, cmd_rx, conn, None, open).await;
        sshd.wait_for_closed(1).await;
        assert_eq!(sshd.opened(), 1);
    }

    /// The peer stopped answering with the connection still up: a stalled
    /// path, or a host that rebooted under it. The open gives up instead of
    /// waiting for ever, and the connection is out of the cache's hands so
    /// the next open dials a fresh one.
    #[tokio::test]
    async fn an_open_the_peer_never_answers_retires_the_connection() {
        let sshd = FakeSshd::connect_unanswering().await;
        assert!(sshd.conn.is_alive());

        let opened =
            tokio::time::timeout(CHANNEL_OPEN_TIMEOUT * 2, sshd.conn.open_session_channel())
                .await
                .expect("the open waited on a peer that will never answer");
        assert!(
            matches!(opened, Err(russh::Error::ConnectionTimeout)),
            "the open must give up: {opened:?}"
        );
        assert!(
            !sshd.conn.is_alive(),
            "a connection that stopped answering must not be handed out again"
        );
    }

    /// A direct-tcpip open waits on the server's own connect to the target,
    /// which can outlast the open timeout on a healthy link. Retiring the
    /// connection for that would stop every forward on it.
    #[tokio::test]
    async fn a_slow_forward_target_does_not_retire_the_connection() {
        let sshd = FakeSshd::connect_unanswering().await;

        let opened = tokio::time::timeout(
            CHANNEL_OPEN_TIMEOUT * 2,
            sshd.conn.open_direct_tcpip("10.255.255.1", 80),
        )
        .await;
        assert!(opened.is_err(), "the open is still waiting on the target");
        assert!(
            sshd.conn.is_alive(),
            "a forward target that is slow to answer says nothing about the link"
        );
    }

    #[tokio::test]
    async fn a_link_at_its_session_limit_is_full_not_dead() {
        let sshd = FakeSshd::connect(Exec::Hangs, Some(1)).await;
        let held = sshd
            .conn
            .open_session_channel()
            .await
            .expect("the one session the server allows");
        assert!(sshd.conn.is_alive());

        let refused = sshd.conn.open_session_channel().await;
        assert!(
            matches!(
                refused,
                Err(russh::Error::ChannelOpenFailure(
                    russh::ChannelOpenFailure::ConnectFailed
                ))
            ),
            "the fake answers like sshd at MaxSessions: {refused:?}"
        );
        assert!(
            sshd.conn.is_saturated(),
            "the cache must pass this link over for the next session"
        );
        assert!(
            sshd.conn.is_alive(),
            "the session already on it is still in use"
        );
        assert_eq!(sshd.refused(), 1);

        held.close().await.expect("close the held session");
        sshd.wait_for_closed(1).await;
        let _again = sshd
            .conn
            .open_session_channel()
            .await
            .expect("a slot freed up");
        assert!(
            !sshd.conn.is_saturated(),
            "a session that opens says the link has room again"
        );
    }

    #[test]
    fn only_a_refused_connect_means_the_link_is_spent() {
        use russh::ChannelOpenFailure;
        assert!(refuses_every_session(&russh::Error::ChannelOpenFailure(
            ChannelOpenFailure::ConnectFailed
        )));
        // A user whose account may not open sessions gets this on a fresh
        // link too; retiring it would only dial again to be told the same.
        assert!(!refuses_every_session(&russh::Error::ChannelOpenFailure(
            ChannelOpenFailure::AdministrativelyProhibited
        )));
        assert!(!refuses_every_session(&russh::Error::Disconnect));
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        self.mark_dead();
    }
}
