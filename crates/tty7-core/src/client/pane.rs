use std::io::{self, Read as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::daemon::protocol::{
    ClientMsg, DaemonMsg, DaemonVersion, FEATURE_INPUT_TO_SESSION, LeaseRequest, PaneInfo,
    PaneProcs, ShellSpec, WinSize, is_error_kind, peek_frame_kind, take_frame,
};
use crate::daemon::router::{RouteAction, RouteChannel, RouteHeader, RouteTarget, negotiate};
use crate::daemon::transport;

const OPEN_REPLY_WAIT: Duration = Duration::from_secs(15);

/// How long a hook waits on the daemon before it falls back to the tty. The
/// agent waits on the hook, so this is time the agent stands still.
const AGENT_EVENT_REPLY_WAIT: Duration = Duration::from_secs(2);
/// The daemon holds a decision wait for up to its pending decision timeout
/// (default 60s); stay slightly past that so the daemon's own timeout answer
/// arrives rather than a client-side socket timeout.
const AGENT_DECISION_REPLY_WAIT: Duration = Duration::from_secs(65);

/// How long [`PaneClient::end`] goes on asking whether a pane is gone. The
/// questions themselves have no limit, as no request here has: a daemon that
/// takes one and never answers is waited for.
const END_WAIT: Duration = Duration::from_secs(5);
const END_POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Debug, Default)]
enum PaneEndpoint {
    #[default]
    Local,
    At(PathBuf),
    Routed(RouteTarget),
}

/// What came of input that was sent whole.
#[derive(Debug)]
pub enum InputSent {
    Taken,
    /// The daemon would not have it, for the reason it gives.
    Refused(String),
    /// Nothing of it went in, for the reason given. Said only of input to a
    /// session ([`PaneClient::input_to_session`]).
    Withheld(String),
    /// No answer came, so the pane may have got it.
    Unanswered(io::Error),
}

#[derive(Clone, Debug, Default)]
pub struct PaneClient {
    endpoint: PaneEndpoint,
}

impl PaneClient {
    pub fn local() -> PaneClient {
        PaneClient {
            endpoint: PaneEndpoint::Local,
        }
    }

    pub fn at(endpoint: impl Into<PathBuf>) -> PaneClient {
        PaneClient {
            endpoint: PaneEndpoint::At(endpoint.into()),
        }
    }

    pub fn routed(target: RouteTarget) -> PaneClient {
        PaneClient {
            endpoint: PaneEndpoint::Routed(target),
        }
    }

    fn open(&self) -> io::Result<transport::Stream> {
        match &self.endpoint {
            PaneEndpoint::Local => transport::connect(),
            PaneEndpoint::At(path) => transport::connect_endpoint_at(path),
            PaneEndpoint::Routed(target) => {
                let mut stream = transport::connect()?;
                let header = RouteHeader {
                    target: target.clone(),
                    server_command: None,
                    channel: RouteChannel::Pane,
                    action: RouteAction::Forward,
                };
                negotiate(&mut stream, &header)?;
                Ok(stream)
            }
        }
    }

    pub fn list(&self) -> io::Result<Vec<PaneInfo>> {
        let mut stream = self.open()?;
        ClientMsg::List.encode(&mut stream)?;
        match DaemonMsg::read(&mut stream)? {
            DaemonMsg::PaneList(panes) => Ok(panes),
            DaemonMsg::Error(message) => Err(io::Error::other(message)),
            other => Err(unexpected_reply("List", &other)),
        }
    }

    pub fn version(&self) -> io::Result<DaemonVersion> {
        let mut stream = self.open()?;
        ClientMsg::Version.encode(&mut stream)?;
        match DaemonMsg::read(&mut stream)? {
            DaemonMsg::Version(version) => Ok(version),
            DaemonMsg::Error(message) => Err(io::Error::other(message)),
            other => Err(unexpected_reply("Version", &other)),
        }
    }

    pub fn kill(&self, pane_id: u64) -> io::Result<()> {
        let mut stream = self.open()?;
        ClientMsg::Kill { pane_id }.encode(&mut stream)
    }

    /// Ends the pane that was started for `owner` as `pane_id`, and answers
    /// once the daemon has let go of it: it does not answer a kill, so it is
    /// asked for its panes until this one is not among them. What ran in the
    /// pane is stopped right after that, and may be a moment longer about it.
    ///
    /// A daemon that was started again since gives its ids out anew. A pane of
    /// that id which is not `owner`'s is therefore left alone, and is an error.
    /// The kill itself goes by the id only, so a daemon that is replaced
    /// between the look and the kill is not caught.
    pub fn end(&self, pane_id: u64, owner: &str) -> io::Result<()> {
        let until = Instant::now() + END_WAIT;
        let mut told = false;
        while let Some(pane) = self.list()?.into_iter().find(|p| p.pane_id == pane_id) {
            if pane.owner.as_deref() != Some(owner) {
                return Err(io::Error::other(format!(
                    "pane {pane_id} is not known to be the one started for {owner}"
                )));
            }
            if !told {
                self.kill(pane_id)?;
                told = true;
            } else if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("pane {pane_id} still runs {END_WAIT:?} after it was told to end"),
                ));
            }
            std::thread::sleep(END_POLL);
        }
        Ok(())
    }

    /// Ask the daemon to become `exe` without stopping, keeping every pane.
    ///
    /// Success is the connection ending: the process that answers this socket
    /// is replaced mid-call, and its replacement has never heard of the socket.
    /// Anything actually written back is the reason it did not happen, and in
    /// that case the daemon is still running, still serving, still on its old
    /// binary.
    ///
    /// Returning does not mean the new image is listening yet — rebinding the
    /// endpoint takes it a moment. Callers that need to talk to it again should
    /// wait for its version to answer.
    pub fn hand_off(&self, exe: &std::path::Path) -> io::Result<()> {
        use std::io::Write as _;

        let mut stream = self.open()?;
        ClientMsg::Handoff {
            exe: exe.to_path_buf(),
        }
        .encode(&mut stream)?;
        stream.flush()?;
        let _ = stream.set_read_timeout(Some(OPEN_REPLY_WAIT));
        match DaemonMsg::read(&mut stream) {
            Err(_) => Ok(()),
            Ok(DaemonMsg::Error(message)) => Err(io::Error::other(message)),
            Ok(other) => Err(unexpected_reply("Handoff", &other)),
        }
    }

    pub fn send_input(&self, pane_id: u64, bytes: &[u8]) -> io::Result<()> {
        match self.input(pane_id, bytes)? {
            InputSent::Taken => Ok(()),
            InputSent::Refused(message) | InputSent::Withheld(message) => {
                Err(io::Error::other(message))
            }
            InputSent::Unanswered(e) => Err(e),
        }
    }

    /// [`Self::send_input`], for a caller that has to know whether the pane may
    /// have got the input after all. An error means that it was never sent: a
    /// message that went out in part is none, and the daemon acts on nothing
    /// of it.
    pub fn input(&self, pane_id: u64, bytes: &[u8]) -> io::Result<InputSent> {
        self.send_as(ClientMsg::SendInput {
            pane_id,
            bytes: bytes.to_vec(),
        })
    }

    /// [`Self::input`], written only if the pane's agent is in the session that
    /// it calls `session` and does not wait for the user, as of the moment it
    /// goes in.
    pub fn input_to_session(
        &self,
        pane_id: u64,
        bytes: &[u8],
        session: &str,
    ) -> io::Result<InputSent> {
        if !self.version()?.has_feature(FEATURE_INPUT_TO_SESSION) {
            return Ok(InputSent::Withheld(
                "the server is too old to look at the session before it types".into(),
            ));
        }
        self.send_as(ClientMsg::SendInputToSession {
            pane_id,
            bytes: bytes.to_vec(),
            session: session.to_string(),
        })
    }

    fn send_as(&self, msg: ClientMsg) -> io::Result<InputSent> {
        let mut stream = self.open()?;
        msg.encode(&mut stream)?;
        Ok(match DaemonMsg::read(&mut stream) {
            Ok(DaemonMsg::InputAck { .. }) => InputSent::Taken,
            Ok(DaemonMsg::Error(message)) => InputSent::Refused(message),
            Ok(DaemonMsg::InputWithheld(why)) => InputSent::Withheld(why),
            Ok(other) => InputSent::Unanswered(unexpected_reply("input", &other)),
            Err(e) => InputSent::Unanswered(e),
        })
    }

    /// Hand the daemon an agent hook's report about `pane_id` (see
    /// `ClientMsg::AgentEvent`). An error — the pane is not this daemon's,
    /// `pid` does not run in it, the daemon predates the message — means it
    /// was not applied.
    pub fn report_agent_event(&self, pane_id: u64, pid: u32, event: &str) -> io::Result<()> {
        let mut stream = self.open()?;
        let _ = stream.set_read_timeout(Some(AGENT_EVENT_REPLY_WAIT));
        let _ = stream.set_write_timeout(Some(AGENT_EVENT_REPLY_WAIT));
        ClientMsg::AgentEvent {
            pane_id,
            pid,
            event: event.to_string(),
        }
        .encode(&mut stream)?;
        match DaemonMsg::read(&mut stream)? {
            DaemonMsg::InputAck { .. } => Ok(()),
            DaemonMsg::Error(message) => Err(io::Error::other(message)),
            other => Err(unexpected_reply("AgentEvent", &other)),
        }
    }

    /// Report a decision-capable hook event and wait for allow/deny. An old
    /// daemon without [`FEATURE_AGENT_DECISIONS`] still receives the same
    /// additive `AgentEvent` body, ignores its new fields, and answers
    /// `InputAck`; that is treated as "no decision" so the hook fails open.
    pub fn report_agent_event_decision(
        &self,
        pane_id: u64,
        pid: u32,
        event: &str,
    ) -> io::Result<Option<crate::core::agent_session::AgentSessionDecision>> {
        // Bound the feature probe too: a daemon that accepts a connection but
        // stops answering must fail open instead of stalling the agent hook.
        let mut version_stream = self.open()?;
        let _ = version_stream.set_read_timeout(Some(AGENT_EVENT_REPLY_WAIT));
        let _ = version_stream.set_write_timeout(Some(AGENT_EVENT_REPLY_WAIT));
        ClientMsg::Version.encode(&mut version_stream)?;
        let supports_decision = match DaemonMsg::read(&mut version_stream)? {
            DaemonMsg::Version(version) => {
                version.has_feature(crate::daemon::protocol::FEATURE_AGENT_DECISIONS)
            }
            DaemonMsg::Error(_) => false,
            other => return Err(unexpected_reply("AgentEvent decision version", &other)),
        };
        let wait = if supports_decision {
            AGENT_DECISION_REPLY_WAIT
        } else {
            AGENT_EVENT_REPLY_WAIT
        };
        let mut stream = self.open()?;
        let _ = stream.set_read_timeout(Some(wait));
        let _ = stream.set_write_timeout(Some(AGENT_EVENT_REPLY_WAIT));
        ClientMsg::AgentEvent {
            pane_id,
            pid,
            event: event.to_string(),
        }
        .encode(&mut stream)?;
        match DaemonMsg::read(&mut stream)? {
            DaemonMsg::InputAck { .. } => Ok(None),
            DaemonMsg::AgentDecision { decision } => Ok(decision),
            DaemonMsg::Error(message) => Err(io::Error::other(message)),
            other => Err(unexpected_reply("AgentEvent decision", &other)),
        }
    }

    pub fn procs(&self, pane_id: u64) -> io::Result<PaneProcs> {
        let mut stream = self.open()?;
        ClientMsg::QueryProcs { pane_id }.encode(&mut stream)?;
        match DaemonMsg::read(&mut stream)? {
            DaemonMsg::Procs(procs) => Ok(procs),
            DaemonMsg::Error(message) => Err(io::Error::other(message)),
            other => Err(unexpected_reply("QueryProcs", &other)),
        }
    }

    pub fn spawn(
        &self,
        cwd: Option<PathBuf>,
        size: WinSize,
        shell: Option<ShellSpec>,
        owner: Option<String>,
        workspace: Option<String>,
    ) -> io::Result<PaneSession> {
        PaneSession::spawn_over(
            self.open()?,
            cwd,
            size,
            shell,
            owner,
            workspace,
            false,
            OPEN_REPLY_WAIT,
        )
    }

    /// [`Self::spawn`] for a caller that may stop reading the session for as
    /// long as it likes, such as one whose output is piped into a pager. The
    /// daemon then never lets the session go for falling behind or for a
    /// write that takes nothing in; it slows the pane's output down instead.
    /// A daemon too old to know this ignores it: such a daemon lets no client
    /// go for either.
    pub fn spawn_may_stall(
        &self,
        cwd: Option<PathBuf>,
        size: WinSize,
        shell: Option<ShellSpec>,
        owner: Option<String>,
        workspace: Option<String>,
    ) -> io::Result<PaneSession> {
        PaneSession::spawn_over(
            self.open()?,
            cwd,
            size,
            shell,
            owner,
            workspace,
            true,
            OPEN_REPLY_WAIT,
        )
    }

    pub fn attach(&self, pane_id: u64, size: WinSize) -> io::Result<PaneSession> {
        PaneSession::attach_over(self.open()?, pane_id, size, OPEN_REPLY_WAIT)
    }

    pub fn observe(&self, pane_id: u64, size: WinSize) -> io::Result<PaneSession> {
        PaneSession::observe_over(self.open()?, pane_id, size, OPEN_REPLY_WAIT)
    }
}

#[derive(Debug)]
pub struct PaneSession {
    input: PaneInput,
    output: PaneOutput,
}

impl PaneSession {
    pub(crate) fn spawn_over(
        mut stream: transport::Stream,
        cwd: Option<PathBuf>,
        size: WinSize,
        shell: Option<ShellSpec>,
        owner: Option<String>,
        workspace: Option<String>,
        may_stall: bool,
        reply_wait: Duration,
    ) -> io::Result<PaneSession> {
        ClientMsg::Spawn {
            cwd,
            size,
            shell,
            owner,
            workspace,
            // Restoring a dead pane's screen is a window concern: it exists to
            // put a workspace back the way its user left it. Nothing that
            // scripts panes through this library has a screen to put back.
            restore: None,
            allow_remote_clipboard_write: false,
            may_stall,
        }
        .encode(&mut stream)?;
        let mut session = PaneSession::over(stream, 0)?;
        // Best effort, deliberately not `?`: see `checked` — a daemon that has
        // already refused and hung up makes setsockopt fail, and that must not
        // become the error the caller sees instead of the refusal itself.
        let _ = session.set_recv_timeout(Some(reply_wait));
        let first = session.recv();
        let _ = session.set_recv_timeout(None);
        match first {
            Ok(DaemonMsg::Spawned { pane_id }) => {
                session.input.pane_id = pane_id;
                Ok(session)
            }
            Ok(DaemonMsg::Error(message)) => {
                Err(io::Error::other(format!("daemon refused Spawn: {message}")))
            }
            Ok(other) => Err(unexpected_reply("Spawn", &other)),
            Err(e) if would_block(&e) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer to Spawn within {reply_wait:?}"),
            )),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn attach_over(
        mut stream: transport::Stream,
        pane_id: u64,
        size: WinSize,
        reply_wait: Duration,
    ) -> io::Result<PaneSession> {
        ClientMsg::Attach {
            pane_id,
            size,
            allow_remote_clipboard_write: false,
        }
        .encode(&mut stream)?;
        PaneSession::checked(stream, "Attach", pane_id, reply_wait)
    }

    pub(crate) fn observe_over(
        mut stream: transport::Stream,
        pane_id: u64,
        size: WinSize,
        reply_wait: Duration,
    ) -> io::Result<PaneSession> {
        ClientMsg::Observe { pane_id, size }.encode(&mut stream)?;
        PaneSession::checked(stream, "Observe", pane_id, reply_wait)
    }

    fn checked(
        stream: transport::Stream,
        request: &str,
        pane_id: u64,
        reply_wait: Duration,
    ) -> io::Result<PaneSession> {
        let mut session = PaneSession::over(stream, pane_id)?;
        // Best effort, deliberately not `?`. The daemon answers a bad request by
        // writing one Error frame and closing immediately; on macOS setsockopt
        // against a socket whose peer is already gone fails with EINVAL. Letting
        // that propagate replaces "no such pane 42" — which is sitting in our
        // buffer right now — with "Invalid argument", the least useful thing we
        // could tell the caller. If the timeout does not take, the read below
        // still cannot hang: a closed peer returns EOF at once, and a peer
        // that is alive is exactly the case where setsockopt succeeds.
        let _ = session.set_recv_timeout(Some(reply_wait));
        let verdict = session.output.refusal_check(request, pane_id);
        let _ = session.set_recv_timeout(None);
        verdict?;
        Ok(session)
    }

    fn over(stream: transport::Stream, pane_id: u64) -> io::Result<PaneSession> {
        let reader = stream.try_clone()?;
        Ok(PaneSession {
            input: PaneInput {
                writer: stream,
                pane_id,
            },
            output: PaneOutput {
                reader,
                buffered: Vec::new(),
            },
        })
    }

    pub fn pane_id(&self) -> u64 {
        self.input.pane_id()
    }

    pub fn input(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.input.input(bytes)
    }

    pub fn resize(&mut self, size: WinSize) -> io::Result<()> {
        self.input.resize(size)
    }

    /// See [`PaneInput::lease`].
    pub fn lease(&mut self, request: LeaseRequest) -> io::Result<()> {
        self.input.lease(request)
    }

    pub fn detach(self) -> io::Result<()> {
        self.input.detach()
    }

    pub fn kill(self) -> io::Result<()> {
        self.input.kill()
    }

    pub fn recv(&mut self) -> io::Result<DaemonMsg> {
        self.output.recv()
    }

    pub fn set_recv_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.output.set_recv_timeout(wait)
    }

    pub fn split(self) -> (PaneInput, PaneOutput) {
        (self.input, self.output)
    }
}

#[derive(Debug)]
pub struct PaneInput {
    writer: transport::Stream,
    pane_id: u64,
}

impl PaneInput {
    pub fn pane_id(&self) -> u64 {
        self.pane_id
    }

    pub fn input(&mut self, bytes: &[u8]) -> io::Result<()> {
        ClientMsg::Input(bytes.to_vec()).encode(&mut self.writer)
    }

    pub fn resize(&mut self, size: WinSize) -> io::Result<()> {
        ClientMsg::Resize(size).encode(&mut self.writer)
    }

    /// Only to a daemon that advertised
    /// [`FEATURE_SIZE_LEASE`](crate::daemon::protocol::FEATURE_SIZE_LEASE):
    /// an older one cannot decode it and drops the connection.
    pub fn lease(&mut self, request: LeaseRequest) -> io::Result<()> {
        ClientMsg::Lease(request).encode(&mut self.writer)
    }

    pub fn detach(mut self) -> io::Result<()> {
        ClientMsg::Detach.encode(&mut self.writer)
    }

    pub fn kill(mut self) -> io::Result<()> {
        ClientMsg::Kill {
            pane_id: self.pane_id,
        }
        .encode(&mut self.writer)
    }
}

#[derive(Debug)]
pub struct PaneOutput {
    reader: transport::Stream,
    buffered: Vec<u8>,
}

impl PaneOutput {
    pub fn recv(&mut self) -> io::Result<DaemonMsg> {
        loop {
            if let Some((kind, payload)) = take_frame(&mut self.buffered)? {
                return DaemonMsg::from_frame(kind, payload);
            }
            let mut scratch = [0u8; 16 * 1024];
            match self.reader.read(&mut scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the daemon closed the pane connection",
                    ));
                }
                Ok(n) => self.buffered.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn set_recv_timeout(&self, wait: Option<Duration>) -> io::Result<()> {
        self.reader.set_read_timeout(wait)
    }

    /// How much of a message has been read without the rest of it yet.
    pub fn partial(&self) -> usize {
        self.buffered.len()
    }

    fn refusal_check(&mut self, request: &str, pane_id: u64) -> io::Result<()> {
        let mut scratch = [0u8; 4096];
        loop {
            if let Some(kind) = peek_frame_kind(&self.buffered) {
                if !is_error_kind(kind) {
                    return Ok(());
                }
                return Err(self.refusal(request, pane_id));
            }
            match self.reader.read(&mut scratch) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "the daemon closed the connection without answering \
                             {request} for pane {pane_id}"
                        ),
                    ));
                }
                Ok(n) => self.buffered.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if would_block(&e) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    fn refusal(&mut self, request: &str, pane_id: u64) -> io::Error {
        match self.recv() {
            Ok(DaemonMsg::Error(message)) => {
                io::Error::other(format!("daemon refused {request}: {message}"))
            }
            Ok(other) => unexpected_reply(request, &other),
            Err(_) => io::Error::other(format!("daemon refused {request} for pane {pane_id}")),
        }
    }
}

fn would_block(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn unexpected_reply(request: &str, got: &DaemonMsg) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected daemon reply to {request}: {got:?}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::stream_pair;

    const REPLY_WAIT: Duration = Duration::from_secs(10);

    fn size() -> WinSize {
        WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        }
    }

    #[test]
    fn a_session_speaks_the_pane_protocol_end_to_end() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;

            match ClientMsg::read(&mut r).expect("read Spawn") {
                ClientMsg::Spawn {
                    owner: Some(owner), ..
                } => assert_eq!(owner, "unit"),
                other => panic!("expected an owned Spawn, got {other:?}"),
            }
            DaemonMsg::Spawned { pane_id: 7 }
                .encode(&mut w)
                .expect("confirm the spawn");
            DaemonMsg::Output(b"hello from the pane".to_vec())
                .encode(&mut w)
                .expect("stream output");

            match ClientMsg::read(&mut r).expect("read Input") {
                ClientMsg::Input(bytes) => assert_eq!(bytes, b"ls\r"),
                other => panic!("expected Input, got {other:?}"),
            }
            match ClientMsg::read(&mut r).expect("read Resize") {
                ClientMsg::Resize(new_size) => assert_eq!(new_size.cols, 120),
                other => panic!("expected Resize, got {other:?}"),
            }
            DaemonMsg::Exited { code: Some(0) }
                .encode(&mut w)
                .expect("report the exit");
            match ClientMsg::read(&mut r).expect("read Detach") {
                ClientMsg::Detach => {}
                other => panic!("expected Detach, got {other:?}"),
            }
        });

        let mut session = PaneSession::spawn_over(
            client_end,
            None,
            size(),
            None,
            Some("unit".into()),
            None,
            false,
            REPLY_WAIT,
        )
        .expect("spawn");
        assert_eq!(session.pane_id(), 7);

        match session.recv().expect("first stream message") {
            DaemonMsg::Output(bytes) => assert_eq!(bytes, b"hello from the pane"),
            other => panic!("expected Output, got {other:?}"),
        }

        session.input(b"ls\r").expect("send input");
        session
            .resize(WinSize {
                cols: 120,
                ..size()
            })
            .expect("send resize");
        match session.recv().expect("exit message") {
            DaemonMsg::Exited { code: Some(0) } => {}
            other => panic!("expected Exited, got {other:?}"),
        }
        session.detach().expect("detach");
        server.join().expect("server thread");
    }

    #[test]
    fn an_attach_refusal_carries_the_daemons_message() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            match ClientMsg::read(&mut r).expect("read Attach") {
                ClientMsg::Attach { pane_id, .. } => assert_eq!(pane_id, 42),
                other => panic!("expected Attach, got {other:?}"),
            }
            DaemonMsg::Error("no such pane 42".into())
                .encode(&mut w)
                .expect("refuse the attach");
        });

        let err = PaneSession::attach_over(client_end, 42, size(), REPLY_WAIT)
            .expect_err("attaching to a missing pane must fail");
        assert!(
            err.to_string().contains("no such pane 42"),
            "the daemon's reason was lost: {err}"
        );
        server.join().expect("server thread");
    }

    #[test]
    fn observe_opens_read_only_and_keeps_the_replay() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            match ClientMsg::read(&mut r).expect("read Observe") {
                ClientMsg::Observe { pane_id, .. } => assert_eq!(pane_id, 9),
                other => panic!("expected Observe, got {other:?}"),
            }
            DaemonMsg::Size(size()).encode(&mut w).expect("replay size");
            DaemonMsg::Snapshot(b"ring contents".to_vec())
                .encode(&mut w)
                .expect("replay snapshot");
        });

        let mut session =
            PaneSession::observe_over(client_end, 9, size(), REPLY_WAIT).expect("observe");
        match session.recv().expect("replayed size") {
            DaemonMsg::Size(_) => {}
            other => panic!("expected Size, got {other:?}"),
        }
        match session.recv().expect("replayed snapshot") {
            DaemonMsg::Snapshot(bytes) => assert_eq!(bytes, b"ring contents"),
            other => panic!("expected Snapshot, got {other:?}"),
        }
        server.join().expect("server thread");
    }

    #[test]
    fn an_observe_refusal_carries_the_daemons_message() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            match ClientMsg::read(&mut r).expect("read Observe") {
                ClientMsg::Observe { pane_id, .. } => assert_eq!(pane_id, 42),
                other => panic!("expected Observe, got {other:?}"),
            }
            DaemonMsg::Error("no such pane 42".into())
                .encode(&mut w)
                .expect("refuse the observe");
        });

        let err = PaneSession::observe_over(client_end, 42, size(), REPLY_WAIT)
            .expect_err("observing a missing pane must fail");
        assert!(
            err.to_string().contains("no such pane 42"),
            "the daemon's reason was lost: {err}"
        );
        server.join().expect("server thread");
    }

    #[test]
    fn an_accepted_attach_keeps_the_replay_it_peeked_at() {
        let (client_end, server_end) = stream_pair();
        let server = std::thread::spawn(move || {
            let mut r = server_end.try_clone().expect("clone server end");
            let mut w = server_end;
            match ClientMsg::read(&mut r).expect("read Attach") {
                ClientMsg::Attach { pane_id, .. } => assert_eq!(pane_id, 9),
                other => panic!("expected Attach, got {other:?}"),
            }
            DaemonMsg::Size(size()).encode(&mut w).expect("replay size");
            DaemonMsg::Snapshot(b"screen contents".to_vec())
                .encode(&mut w)
                .expect("replay snapshot");
        });

        let mut session =
            PaneSession::attach_over(client_end, 9, size(), REPLY_WAIT).expect("attach");
        match session.recv().expect("replayed size") {
            DaemonMsg::Size(_) => {}
            other => panic!("expected Size, got {other:?}"),
        }
        match session.recv().expect("replayed snapshot") {
            DaemonMsg::Snapshot(bytes) => assert_eq!(bytes, b"screen contents"),
            other => panic!("expected Snapshot, got {other:?}"),
        }
        server.join().expect("server thread");
    }

    /// Its plain `SendInput` would type whatever the session.
    #[cfg(unix)]
    #[test]
    fn input_to_a_session_sends_an_old_daemon_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let sock = dir.path().join("fake.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let mut old = DaemonVersion::current();
        old.features.retain(|f| f != FEATURE_INPUT_TO_SESSION);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(ClientMsg::read(&mut stream).unwrap(), ClientMsg::Version);
            DaemonMsg::Version(old).encode(&mut stream).unwrap();
            listener
        });
        let sent = PaneClient::at(&sock).input_to_session(7, b"text", "one");
        let Ok(InputSent::Withheld(why)) = sent else {
            panic!("expected it withheld, got {sent:?}");
        };
        assert!(why.contains("too old"), "{why}");
        let listener = server.join().expect("it was asked for its version");
        listener.set_nonblocking(true).unwrap();
        assert!(listener.accept().is_err(), "it was asked for more");
    }

    #[cfg(unix)]
    #[test]
    fn decision_event_fails_open_on_an_old_daemon_and_reads_the_new_reply() {
        use crate::core::agent_session::AgentSessionDecision;
        use std::os::unix::net::UnixListener;

        let dir = tempfile::TempDir::new().unwrap();
        let sock = dir.path().join("fake.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let old_features: Vec<String> = DaemonVersion::current()
            .features
            .into_iter()
            .filter(|f| f != crate::daemon::protocol::FEATURE_AGENT_DECISIONS)
            .collect();
        let old_version = DaemonVersion {
            protocol: 6,
            build: "old".into(),
            features: old_features,
            instance: String::new(),
        };
        let server = std::thread::spawn(move || {
            // Old daemon: version without the additive feature, then InputAck
            // for AgentEvent carrying decision fields.
            for _ in 0..1 {
                let (mut stream, _) = listener.accept().unwrap();
                match ClientMsg::read(&mut stream).unwrap() {
                    ClientMsg::Version => {}
                    other => panic!("expected Version, got {other:?}"),
                }
                DaemonMsg::Version(old_version.clone())
                    .encode(&mut stream)
                    .unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                match ClientMsg::read(&mut stream).unwrap() {
                    ClientMsg::AgentEvent { pane_id, event, .. } => {
                        assert_eq!(pane_id, 7);
                        assert!(event.contains("decision_via_hook"));
                    }
                    other => panic!("expected AgentEvent, got {other:?}"),
                }
                DaemonMsg::InputAck { pane_id: 7 }
                    .encode(&mut stream)
                    .unwrap();
            }
            // New daemon: feature advertised, decision allow returned.
            for reply in [Some(AgentSessionDecision::Allow), None] {
                let (mut stream, _) = listener.accept().unwrap();
                match ClientMsg::read(&mut stream).unwrap() {
                    ClientMsg::Version => {}
                    other => panic!("expected Version, got {other:?}"),
                }
                DaemonMsg::Version(DaemonVersion::current())
                    .encode(&mut stream)
                    .unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                match ClientMsg::read(&mut stream).unwrap() {
                    ClientMsg::AgentEvent { .. } => {}
                    other => panic!("expected AgentEvent, got {other:?}"),
                }
                DaemonMsg::AgentDecision { decision: reply }
                    .encode(&mut stream)
                    .unwrap();
            }
            // Old daemon that somehow answers with a future unknown frame is
            // an error, which the hook treats as fail-open too. Here just
            // close one event connection to cover broken links.
            let (mut stream, _) = listener.accept().unwrap();
            match ClientMsg::read(&mut stream).unwrap() {
                ClientMsg::Version => {}
                other => panic!("expected Version, got {other:?}"),
            }
            DaemonMsg::Version(DaemonVersion::current())
                .encode(&mut stream)
                .unwrap();
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
        });
        let client = PaneClient::at(&sock);
        let body = r#"{"v":1,"agent":"claude","event":"permission-request","decision_via_hook":true,"request_id":"r1"}"#;
        assert_eq!(
            client.report_agent_event_decision(7, 9, body).unwrap(),
            None,
            "old daemon InputAck means no decision (fail-open)"
        );
        assert_eq!(
            client.report_agent_event_decision(7, 9, body).unwrap(),
            Some(AgentSessionDecision::Allow)
        );
        assert_eq!(
            client.report_agent_event_decision(7, 9, body).unwrap(),
            None,
            "explicit None decision is fail-open"
        );
        assert!(
            client.report_agent_event_decision(7, 9, body).is_err(),
            "broken connection errors and the hook returns to normal flow"
        );
        server.join().unwrap();
    }
}

#[cfg(all(test, unix))]
mod end_tests {
    use super::*;

    /// Plays a daemon that has pane 1, and pane 7 of `owner` until it has
    /// been told to end it and then asked for its panes `looks` more times.
    /// It serves until the client is gone, and answers what it was told to
    /// kill.
    fn daemon(
        owner: Option<&'static str>,
        looks: usize,
    ) -> (PaneClient, impl FnOnce() -> Vec<u64>) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("panes.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let served = std::thread::spawn(move || {
            let mut killed = Vec::new();
            let mut left = looks;
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                match ClientMsg::read(&mut stream) {
                    Ok(ClientMsg::Kill { pane_id }) => killed.push(pane_id),
                    Ok(ClientMsg::List) => {
                        let gone = !killed.is_empty() && left == 0;
                        if !killed.is_empty() {
                            left = left.saturating_sub(1);
                        }
                        let pane = |pane_id, owner: Option<&str>| PaneInfo {
                            pane_id,
                            cwd: None,
                            title: String::new(),
                            osc_title: None,
                            alive: true,
                            owner: owner.map(str::to_string),
                        };
                        let mut panes = vec![pane(1, Some("ws"))];
                        if !gone {
                            panes.push(pane(7, owner));
                        }
                        DaemonMsg::PaneList(panes).encode(&mut stream).unwrap();
                    }
                    // A connection that says nothing is the test's, done.
                    Err(_) => return killed,
                    Ok(other) => panic!("unexpected {other:?}"),
                }
            }
        });
        let client = PaneClient::at(&sock);
        let killed = move || {
            drop(std::os::unix::net::UnixStream::connect(&sock).unwrap());
            drop(dir);
            served.join().unwrap()
        };
        (client, killed)
    }

    #[test]
    fn ending_a_pane_waits_until_the_daemon_no_longer_lists_it() {
        let (client, killed) = daemon(Some("ws"), 3);
        client.end(7, "ws").expect("the pane went");
        assert!(client.list().unwrap().iter().all(|p| p.pane_id != 7));
        assert_eq!(killed(), [7], "once, and no other");
    }

    #[test]
    fn a_pane_that_is_gone_by_itself_is_ended_already() {
        let (client, killed) = daemon(Some("ws"), 0);
        client.end(6, "ws").expect("there is none");
        assert_eq!(killed(), [0; 0]);
    }

    /// The daemon was started again, or is too old to say whose a pane is.
    #[test]
    fn a_pane_of_that_id_that_is_not_the_owners_is_left_alone() {
        for other in [Some("another"), None] {
            let (client, killed) = daemon(other, 0);
            assert!(client.end(7, "ws").is_err(), "{other:?}");
            assert_eq!(killed(), [0; 0], "{other:?}");
        }
    }

    /// The daemon took the kill and is gone before it says what became of it.
    #[test]
    fn a_kill_nobody_can_confirm_is_not_reported_as_done() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("panes.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert_eq!(ClientMsg::read(&mut stream).unwrap(), ClientMsg::List);
            let mine = PaneInfo {
                pane_id: 7,
                cwd: None,
                title: String::new(),
                osc_title: None,
                alive: true,
                owner: Some("ws".into()),
            };
            DaemonMsg::PaneList(vec![mine]).encode(&mut stream).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            ClientMsg::read(&mut stream).unwrap()
        });
        let client = PaneClient::at(&sock);
        assert!(client.end(7, "ws").is_err());
        assert_eq!(served.join().unwrap(), ClientMsg::Kill { pane_id: 7 });
    }
}
