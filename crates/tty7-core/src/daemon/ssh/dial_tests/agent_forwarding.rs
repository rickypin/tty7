//! A pane whose profile forwards the agent lets programs on its host use the
//! one here, and nothing else on any connection does.

use std::io::Read as _;
use std::path::PathBuf;

use russh::ChannelMsg;
use russh::ChannelOpenFailure::{self, AdministrativelyProhibited};

use super::super::agent::{MOST_AT_ONCE, MOST_WAITING};
use super::agent::AuthSock;
use super::closed_pane::Session;
use super::input_that_waits::stuck;
use super::*;

const SIZE: WinSize = WinSize {
    cols: 80,
    rows: 24,
    cell_w: 8,
    cell_h: 17,
};

/// What `ssh-add -l` asks, and what an agent without any key says.
const LIST: &[u8] = &[0, 0, 0, 1, 11];
const NO_KEYS: &[u8] = &[0, 0, 0, 5, 12, 0, 0, 0, 0];

/// What the agent does with a connection.
#[derive(Clone, Copy)]
enum Manner {
    /// Answers each request, and stays until it is hung up on.
    Answers,
    /// Hangs up on the first request.
    HangsUp,
    /// Answers when `let_go` says so.
    Waits,
    /// Takes the connection and reads nothing.
    Deaf,
    /// Sends without end, whatever it is asked.
    Floods,
}

#[derive(Default)]
struct Visits {
    came: AtomicUsize,
    left: AtomicUsize,
    /// What a [`Manner::Floods`] agent got rid of.
    sent: AtomicUsize,
    let_go: tokio::sync::Notify,
}

/// An agent in a directory of its own, and `SSH_AUTH_SOCK` pointed at it.
struct FakeAgent {
    dir: tempfile::TempDir,
    visits: Arc<Visits>,
    serving: tokio::task::JoinHandle<()>,
    /// How often [`came`](Self::came) has connected itself.
    asked: AtomicUsize,
    _var: AuthSock,
}

impl FakeAgent {
    fn start(manner: Manner) -> FakeAgent {
        let dir = tempfile::tempdir().expect("scratch directory");
        let path = Self::socket(&dir);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind the agent");
        let visits = Arc::new(Visits::default());
        let serving = tokio::spawn({
            let visits = Arc::clone(&visits);
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    visits.came.fetch_add(1, Ordering::SeqCst);
                    let visits = Arc::clone(&visits);
                    tokio::spawn(async move {
                        let _ = serve(manner, stream, &visits).await;
                        visits.left.fetch_add(1, Ordering::SeqCst);
                    });
                }
            }
        });
        FakeAgent {
            _var: AuthSock::set(Some(&path)),
            dir,
            visits,
            serving,
            asked: AtomicUsize::new(0),
        }
    }

    fn socket(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("agent")
    }

    /// Nobody listens on the socket any more, which is still there.
    async fn stop(&mut self) {
        self.serving.abort();
        let _ = (&mut self.serving).await;
        assert!(Self::socket(&self.dir).exists());
    }

    /// How many had connected by the time this was called, for an agent that
    /// answers. It takes them in the order they come, so when the one from here
    /// is answered the others have been counted.
    async fn came(&self) -> usize {
        let mut last = tokio::net::UnixStream::connect(Self::socket(&self.dir))
            .await
            .expect("the agent is there");
        last.write_all(LIST).await.expect("ask");
        last.read_exact(&mut [0; NO_KEYS.len()])
            .await
            .expect("an answer");
        let from_here = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        self.visits.came.load(Ordering::SeqCst) - from_here
    }

    /// How many it has seen hang up, or hung up on. A pane that is to forward
    /// it connects once itself, to see whether it is there.
    fn left(&self) -> usize {
        self.visits.left.load(Ordering::SeqCst)
    }
}

/// Returns when the other side has hung up, or this one wants to.
async fn serve(
    manner: Manner,
    mut stream: tokio::net::UnixStream,
    visits: &Visits,
) -> std::io::Result<()> {
    match manner {
        Manner::Deaf => std::future::pending().await,
        Manner::Floods => loop {
            stream.write_all(&[0; 4096]).await?;
            visits.sent.fetch_add(4096, Ordering::SeqCst);
        },
        Manner::Answers | Manner::HangsUp | Manner::Waits => loop {
            let mut request = vec![0; stream.read_u32().await? as usize];
            stream.read_exact(&mut request).await?;
            assert_eq!(request, LIST[4..]);
            match manner {
                Manner::HangsUp => return Ok(()),
                Manner::Waits => visits.let_go.notified().await,
                _ => {}
            }
            stream.write_all(NO_KEYS).await?;
        },
    }
}

/// A pane's session, and what the pane shows.
struct Pane {
    mgr: &'static SshManager,
    id: u64,
    shell: Shell,
    shows: Arc<Mutex<Vec<u8>>>,
    conn: Arc<SshConnection>,
    handle: Arc<SshSessionHandle>,
    _writer: session::SshWriter,
}

impl Pane {
    async fn open(mgr: &'static SshManager, id: u64, host: &Host, forwards: bool) -> Pane {
        let mut spec = host.spec();
        spec.agent_forward = forwards;
        Self::open_as(mgr, id, host, spec).await
    }

    async fn open_as(
        mgr: &'static SshManager,
        id: u64,
        host: &Host,
        mut spec: NativeSshSpec,
    ) -> Pane {
        spec.shell_integration = false;
        let before = host.seen.count("shell");
        let session::BridgeEnds {
            mut reader,
            writer,
            handle,
            data_tx,
            cmd_rx,
        } = session::make_bridge();
        let slot = SharedConnection::default();
        mgr.spawn_native_session(
            id,
            Box::new(spec),
            None,
            SIZE,
            nobody(),
            data_tx,
            cmd_rx,
            Arc::clone(&slot),
        );
        let shows = Arc::<Mutex<Vec<u8>>>::default();
        tokio::task::spawn_blocking({
            let shows = Arc::clone(&shows);
            move || {
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = reader.read(&mut buf) {
                    shows.lock().unwrap().extend(&buf[..n]);
                }
            }
        });
        until("the shell is up", || host.seen.count("shell") > before).await;
        Pane {
            mgr,
            id,
            shell: host.seen.shell(before),
            shows,
            conn: slot.lock().unwrap().upgrade().expect("a connection"),
            handle,
            _writer: writer,
        }
    }

    fn shows(&self) -> String {
        String::from_utf8_lossy(&self.shows.lock().unwrap()).into_owned()
    }

    fn close(&self) {
        self.mgr.close_pane(self.id);
    }
}

/// A program on the host that has connected to the agent it was given.
struct Program(Channel<Msg>);

impl Program {
    /// Or why the client did not let it through.
    async fn start(server: &russh::server::Handle) -> Result<Program, ChannelOpenFailure> {
        match in_time(server.channel_open_agent()).await {
            Ok(channel) => Ok(Program(channel)),
            Err(russh::Error::ChannelOpenFailure(why)) => Err(why),
            Err(e) => panic!("the connection is gone: {e}"),
        }
    }

    async fn lists_the_keys(&mut self) {
        self.0.data(LIST).await.expect("ask");
        assert_eq!(self.reads(NO_KEYS.len()).await, NO_KEYS);
    }

    async fn reads(&mut self, len: usize) -> Vec<u8> {
        let mut read = Vec::new();
        while read.len() < len {
            match in_time(self.0.wait()).await {
                Some(ChannelMsg::Data { data }) => read.extend_from_slice(&data),
                other => panic!("no answer from the agent but {other:?}"),
            }
        }
        read
    }

    /// Nothing more comes from the agent, and the channel is closed.
    async fn is_hung_up_on(mut self) {
        loop {
            match in_time(self.0.wait()).await {
                Some(ChannelMsg::Close) | None => return,
                Some(ChannelMsg::Eof | ChannelMsg::WindowAdjusted { .. }) => {}
                Some(other) => panic!("{other:?} before the end"),
            }
        }
    }
}

async fn in_time<T>(answer: impl Future<Output = T>) -> T {
    tokio::time::timeout(TOO_LONG, answer)
        .await
        .expect("the program on the host was left waiting")
}

fn refused(program: Result<Program, ChannelOpenFailure>) -> ChannelOpenFailure {
    match program {
        Ok(_) => panic!("it was let through"),
        Err(why) => why,
    }
}

#[test]
fn a_program_on_the_host_gets_its_answers_from_the_agent_here() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Answers);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        assert_eq!(host.seen.count("agent"), 1);

        let mut program = Program::start(&pane.shell.server).await.expect("let in");
        program.lists_the_keys().await;
        program.lists_the_keys().await;
        program.0.eof().await.expect("hang up");
        program.is_hung_up_on().await;
        until("the agent is hung up on", || agent.left() == 2).await;
        assert!(!pane.shows().contains("tty7"), "{}", pane.shows());
    });
}

/// The agent is there for the taking, and is not even connected to.
#[test]
fn a_host_that_was_given_no_agent_gets_none_by_asking() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Answers);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, false).await;
        let program = Program::start(&pane.shell.server).await;
        assert!(matches!(refused(program), AdministrativelyProhibited));
        assert_eq!(host.seen.count("agent"), 0);
        assert_eq!(agent.came().await, 0);
    });
}

/// Programs over there look for other keys then, rather than wait for an agent
/// that is not there.
#[test]
fn with_no_agent_here_the_host_is_promised_none_and_the_pane_says_why() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let says = |pane: &Pane, why: &str| {
            let shows = pane.shows();
            shows.contains("tty7: no SSH agent to forward to this host: ") && shows.contains(why)
        };

        let unset = AuthSock::set(None);
        let pane = Pane::open(mgr, 1, &host, true).await;
        until("it says so", || says(&pane, "`SSH_AUTH_SOCK` not found")).await;
        drop(unset);

        let mut agent = FakeAgent::start(Manner::Answers);
        agent.stop().await;
        let pane = Pane::open(mgr, 2, &host, true).await;
        until("it says so", || says(&pane, "Connection refused")).await;

        assert_eq!(host.seen.count("agent"), 0);
        refused(Program::start(&pane.shell.server).await);
    });
}

#[test]
fn an_agent_that_has_gone_since_is_a_refusal_and_not_a_wait() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let mut agent = FakeAgent::start(Manner::Answers);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        agent.stop().await;
        refused(Program::start(&pane.shell.server).await);
    });
}

/// Not even one whose own profile says to forward it: that is for its panes.
#[test]
fn a_jump_host_gets_no_agent() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Answers);
        let bastion = Host::start(Plan::default()).await;
        let host = Host::start(Plan::default()).await;
        let mut jump = bastion.spec();
        jump.agent_forward = true;
        let mut spec = host.spec();
        spec.agent_forward = true;
        spec.jump = Some(Box::new(jump));
        let pane = Pane::open_as(mgr, 1, &host, spec).await;

        let on_the_way = bastion.seen.links.lock().unwrap()[0].clone();
        refused(Program::start(&on_the_way).await);
        assert_eq!(bastion.seen.count("agent"), 0);
        assert_eq!(agent.came().await, 1, "that was the pane, to see");

        let mut there = Program::start(&pane.shell.server).await.expect("let in");
        there.lists_the_keys().await;
    });
}

#[test]
fn a_connection_has_the_agent_while_one_of_its_panes_forwards_it() {
    for the_later_one_first in [false, true] {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let agent = FakeAgent::start(Manner::Answers);
            let host = Host::start(Plan::default()).await;
            let without = Pane::open(mgr, 1, &host, false).await;
            let server = &without.shell.server;
            refused(Program::start(server).await);

            let mut panes = vec![
                Pane::open(mgr, 2, &host, true).await,
                Pane::open(mgr, 3, &host, true).await,
            ];
            assert_eq!(host.seen.taken(), 1, "all on one connection");
            let mut program = Program::start(server).await.expect("let in");
            program.lists_the_keys().await;

            if the_later_one_first {
                panes.reverse();
            }
            panes[0].close();
            until("its channel is closed", || {
                host.seen.count("channel closed") == 1
            })
            .await;
            program.lists_the_keys().await;
            let mut another = Program::start(server).await.expect("let in");
            another.lists_the_keys().await;

            panes[1].close();
            program.is_hung_up_on().await;
            another.is_hung_up_on().await;
            until("so is the agent", || agent.left() == 4).await;
            refused(Program::start(server).await);
        });
    }
}

/// While the host is slow to open the session, and to say which shell it has.
/// The answer comes in the end, for a pane that is gone.
#[test]
fn a_pane_closed_while_it_is_set_up_does_not_forward_it() {
    for (step, lent) in [("open", false), ("exec", true)] {
        let mgr = manager(FAR);
        mgr.runtime.block_on(async {
            let _agent = FakeAgent::start(Manner::Answers);
            let host = Host::start(Plan::default()).await;
            let other = Pane::open(mgr, 1, &host, false).await;
            let is_lent = || other.conn.agent().lent().is_some();
            let mut spec = host.spec();
            spec.agent_forward = true;
            let before = host.seen.count(step);
            host.seen.hold(step);
            let pane = Session::start(mgr, 2, spec);
            until(step, || host.seen.count(step) > before).await;
            assert_eq!(is_lent(), lent, "at {step}");

            pane.close();
            assert!(!is_lent(), "at {step}, closed");
            host.seen.release();
            pane.ended().await;
            assert!(!is_lent(), "at {step}, over");
            assert_eq!(host.seen.taken(), 1, "all on one connection");
            refused(Program::start(&other.shell.server).await);
            assert_eq!(host.seen.count("agent"), usize::from(lent), "at {step}");
        });
    }
}

/// The word that the session is over waits in line then, here behind output
/// that nobody takes. The pane is closed, or its session ends some other way.
#[test]
fn a_stuck_connection_does_not_keep_the_agent() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        for (id, close) in [(1, true), (2, false)] {
            let agent = FakeAgent::start(Manner::Answers);
            let host = Host::start(Plan::default()).await;
            let pane = Pane::open(mgr, id, &host, true).await;
            let mut program = Program::start(&pane.shell.server).await.expect("let in");
            program.lists_the_keys().await;

            let other = pane.conn.open_session_channel().await.expect("a channel");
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

            match close {
                true => pane.close(),
                false => pane.handle.close(),
            }
            until("it is taken back", || pane.conn.agent().lent().is_none()).await;
            until("the agent is hung up on", || agent.left() == 2).await;
            assert_eq!(host.seen.count("signal HUP"), 0, "the host has been told");
            telling.abort();
            until("the host is told", || host.seen.count("signal HUP") == 1).await;
        }
    });
}

#[test]
fn whichever_side_hangs_up_the_other_is_told() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        {
            let _agent = FakeAgent::start(Manner::HangsUp);
            let pane = Pane::open(mgr, 1, &host, true).await;
            let program = Program::start(&pane.shell.server).await.expect("let in");
            program.0.data(LIST).await.expect("ask");
            program.is_hung_up_on().await;
        }
        let agent = FakeAgent::start(Manner::Waits);
        let pane = Pane::open(mgr, 2, &host, true).await;
        let program = Program::start(&pane.shell.server).await.expect("let in");
        program.0.data(LIST).await.expect("ask");
        program.0.close().await.expect("hang up");
        agent.visits.let_go.notify_one();
        until("the agent is hung up on", || agent.left() == 2).await;
    });
}

#[test]
fn a_connection_that_ends_lets_go_of_the_agent() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Answers);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        let mut program = Program::start(&pane.shell.server).await.expect("let in");
        program.lists_the_keys().await;
        let bye = russh::Disconnect::ByApplication;
        let _ = pane
            .shell
            .server
            .disconnect(bye, String::new(), String::new())
            .await;
        until("the agent is hung up on", || agent.left() == 2).await;
    });
}

/// The agent never hangs up by itself here, as one behind a named pipe does not
/// when only the asking is over.
#[test]
fn every_answer_gets_there_after_the_last_request_and_ends_it() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Waits);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        let mut program = Program::start(&pane.shell.server).await.expect("let in");
        program.0.data(LIST).await.expect("ask");
        program.0.data(LIST).await.expect("ask");
        program.0.eof().await.expect("nothing more to ask");
        // What a server sends comes in the order it is sent.
        let _next = Program::start(&pane.shell.server).await.expect("let in");
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            agent.visits.let_go.notify_one();
            assert_eq!(program.reads(NO_KEYS.len()).await, NO_KEYS);
        }
        program.is_hung_up_on().await;
    });
}

/// The rest of the connection would stand still with what is sent to it.
#[test]
fn an_agent_that_takes_nothing_holds_up_nobody_else() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let _agent = FakeAgent::start(Manner::Deaf);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        let program = Program::start(&pane.shell.server).await.expect("let in");
        // More than the socket and the client have room for between them.
        let _ = in_time(program.0.data(&vec![0; 4 * MOST_WAITING][..])).await;
        let Shell {
            server, channel, ..
        } = pane.shell.clone();
        server
            .data(channel, &b"still here"[..])
            .await
            .expect("print");
        until("the shell's output is shown", || {
            pane.shows().contains("still here")
        })
        .await;
        program.is_hung_up_on().await;
    });
}

#[test]
fn the_agent_is_read_no_faster_than_the_host_takes_it() {
    const ROOM: usize = 64 << 10;
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Floods);
        let host = Host::start(Plan {
            window: Some(ROOM as u32),
            in_the_clear: true,
            ..Plan::default()
        })
        .await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        host.seen.hold("room");
        let mut program = Program::start(&pane.shell.server).await.expect("let in");
        program.reads(ROOM).await;
        until("the pane's own look at it is over", || agent.left() == 1).await;
        let sent = || agent.visits.sent.load(Ordering::SeqCst);
        let (mut before, mut turns) = (sent(), 0);
        while turns < 40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            turns = if sent() == before { turns + 1 } else { 0 };
            before = sent();
            assert!(
                before < 4 << 20,
                "the client keeps what the host has no room for"
            );
        }

        host.seen.release();
        program.reads(ROOM).await;
        until("the agent goes on", || sent() > before).await;
    });
}

#[test]
fn only_so_many_programs_have_the_agent_at_once() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let agent = FakeAgent::start(Manner::Answers);
        let host = Host::start(Plan::default()).await;
        let pane = Pane::open(mgr, 1, &host, true).await;
        let mut programs = Vec::new();
        for _ in 0..MOST_AT_ONCE {
            programs.push(Program::start(&pane.shell.server).await.expect("let in"));
        }
        refused(Program::start(&pane.shell.server).await);
        assert_eq!(agent.came().await, 1 + MOST_AT_ONCE);

        let first = programs.swap_remove(0);
        first.0.close().await.expect("hang up");
        let next = in_time(async {
            loop {
                match Program::start(&pane.shell.server).await {
                    Ok(program) => return program,
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        });
        next.await.lists_the_keys().await;
    });
}
