//! What becomes of the connections that came in by a forward when the forward is
//! taken down, or the pane or workspace it is for is closed.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::super::forward::{Until, by_socks};
use super::*;
use crate::core::session::WorkspaceId;
use crate::daemon::protocol::SshForwardKind::{self, Dynamic, Local, Remote};

/// Sends back what it gets, and counts who came and who has gone.
struct Echo {
    port: u16,
    came: Arc<AtomicUsize>,
    gone: Arc<AtomicUsize>,
}

impl Echo {
    async fn start() -> Echo {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let echo = Echo {
            port: listener.local_addr().expect("bound address").port(),
            came: Arc::default(),
            gone: Arc::default(),
        };
        let (came, gone) = (Arc::clone(&echo.came), Arc::clone(&echo.gone));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                came.fetch_add(1, Ordering::SeqCst);
                let gone = Arc::clone(&gone);
                tokio::spawn(async move {
                    let (mut from, mut to) = socket.split();
                    let _ = tokio::io::copy(&mut from, &mut to).await;
                    gone.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        echo
    }

    fn came(&self) -> usize {
        self.came.load(Ordering::SeqCst)
    }

    fn gone(&self) -> usize {
        self.gone.load(Ordering::SeqCst)
    }

    /// A forward to this. One of the server's is told apart by its port, and
    /// one of ours gets any that is free.
    fn by(&self, kind: SshForwardKind, far_port: u16) -> SshForwardRule {
        SshForwardRule {
            kind,
            bind_host: "127.0.0.1".into(),
            bind_port: if kind == Remote { far_port } else { 0 },
            target_host: "127.0.0.1".into(),
            target_port: self.port,
            description: None,
            enabled: true,
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// The end of a connection that came in by a forward.
type Line = Box<dyn Stream>;

/// Comes in by `forward`, on the side it listens on.
async fn enter(host: &Host, echo: &Echo, forward: &ManagedForward) -> Line {
    if forward.kind == Remote {
        let far = host.seen.forwarding.lock().unwrap().clone().unwrap();
        let port = u32::from(forward.bind_port);
        let channel = far.channel_open_forwarded_tcpip("127.0.0.1", port, "", 0);
        return Box::new(channel.await.expect("the forward is up").into_stream());
    }
    let mut line = connect_to(forward.bind_port).await;
    if forward.kind == Dynamic {
        greet(&mut line).await;
        ask_for(&mut line, echo.port).await;
        let mut reply = [0u8; 10];
        line.read_exact(&mut reply).await.expect("a SOCKS reply");
        assert_eq!(reply[..2], [5, 0]);
    }
    Box::new(line)
}

async fn connect_to(port: u16) -> TcpStream {
    let line = TcpStream::connect(("127.0.0.1", port)).await;
    line.expect("the forward listens")
}

/// The first half of a SOCKS5 negotiation. Its answer shows that somebody is at
/// it for this connection.
async fn greet(line: &mut TcpStream) {
    line.write_all(&[5, 1, 0]).await.unwrap();
    let mut method = [0u8; 2];
    line.read_exact(&mut method).await.expect("a SOCKS answer");
    assert_eq!(method, [5, 0]);
}

/// The other half, without waiting for the reply.
async fn ask_for(line: &mut TcpStream, port: u16) {
    let mut request = vec![5, 1, 0, 1, 127, 0, 0, 1];
    request.extend(port.to_be_bytes());
    let _ = line.write_all(&request).await;
}

async fn answers(line: &mut Line) {
    let mut back = [0u8; 4];
    let there_and_back = async {
        line.write_all(b"ping").await?;
        line.read_exact(&mut back).await
    };
    tokio::time::timeout(TOO_LONG, there_and_back)
        .await
        .expect("no answer")
        .expect("it is cut");
    assert_eq!(&back, b"ping");
}

/// Waits for the other side to be gone, with nothing said before that.
async fn is_cut(line: &mut (impl AsyncRead + Unpin)) {
    let read = tokio::time::timeout(TOO_LONG, line.read_u8()).await;
    assert!(read.expect("it goes on").is_err(), "it was answered");
}

async fn establish(
    mgr: &SshManager,
    pane: u64,
    conn: &Arc<SshConnection>,
    rule: &SshForwardRule,
) -> ManagedForward {
    let up = mgr.forwards.establish(pane, Arc::clone(conn), rule).await;
    up.expect("the pane is open")
}

#[test]
fn what_came_in_by_a_panes_forwards_ends_with_the_pane_and_not_with_another() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let _panes = [1, 2].map(|id| mgr.forwards.open_pane(id));
        let mut lines = [Vec::new(), Vec::new()];
        for (id, far_port) in [(1, 4021), (2, 4022)] {
            for kind in [Local, Dynamic, Remote] {
                establish(mgr, id, &conn, &echo.by(kind, far_port)).await;
            }
            // And one that a link in the pane asks for.
            mgr.forwards
                .ensure_loopback(id, Arc::clone(&conn), "", "127.0.0.1", echo.port)
                .await
                .expect("the link leads there");
            for up in mgr.list_forwards(id) {
                let mut line = enter(&host, &echo, &up).await;
                answers(&mut line).await;
                lines[id as usize - 1].push(line);
            }
        }
        let [closed, open] = &mut lines;

        mgr.close_pane(1);
        for line in closed {
            is_cut(line).await;
        }
        until("the targets are let go", || echo.gone() == 4).await;
        for (line, forward) in open.iter_mut().zip(mgr.list_forwards(2)) {
            answers(line).await;
            answers(&mut enter(&host, &echo, &forward).await).await;
        }
        assert_eq!((host.seen.taken(), host.seen.closed()), (1, 0));

        mgr.close_pane(2);
        drop(conn);
        until("nothing holds the connection", || host.seen.closed() == 1).await;
    });
}

/// All in all, so that a byte now and then does not keep the connection. The
/// time the server needs, and what goes through after that, are not in it.
#[test]
fn a_socks_client_has_only_so_long_to_say_where_to() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let forwards = SshForwardRegistry::with_socks_limit(SOON);
        let _pane = forwards.open_pane(1);
        let rule = echo.by(Dynamic, 0);
        let up = forwards.establish(1, Arc::clone(&conn), &rule).await;
        let up = up.expect("the pane is open");
        let before = Arc::strong_count(&conn);

        is_cut(&mut connect_to(up.bind_port).await).await;
        let mut slow = connect_to(up.bind_port).await;
        let (mut from, mut to) = slow.split();
        let bit_by_bit = async {
            let _ = to.write_all(&[5, 255]).await;
            for _ in 0..255 {
                tokio::time::sleep(SOON / 8).await;
                let _ = to.write_all(&[0]).await;
            }
        };
        tokio::select! {
            () = is_cut(&mut from) => {}
            () = bit_by_bit => panic!("it takes all the time it wants"),
        }
        until("both let go", || Arc::strong_count(&conn) == before).await;
        assert_eq!(host.seen.count("tunnel"), 0);

        host.seen.hold("tunnel");
        let mut prompt = loop {
            let mut line = connect_to(up.bind_port).await;
            let mut both = vec![5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1];
            both.extend(echo.port.to_be_bytes());
            let _ = line.write_all(&both).await;
            // A busy machine can be too slow for even that.
            if line.read_exact(&mut [0u8; 2]).await.is_err() {
                continue;
            }
            tokio::select! {
                () = until("the server is asked", || host.seen.count("tunnel") == 1) => break line,
                _ = line.read_u8() => {}
            }
        };
        tokio::time::sleep(SOON * 2).await;
        host.seen.release();
        let mut reply = [0u8; 10];
        prompt.read_exact(&mut reply).await.expect("a SOCKS reply");
        assert_eq!(reply[..2], [5, 0]);
        tokio::time::sleep(SOON * 2).await;
        answers(&mut (Box::new(prompt) as Line)).await;
        forwards.teardown_pane(1).await;
    });
}

/// It has come in, and has said nothing yet, or not where to. That is no way
/// to get anywhere later, nor to keep the connection up.
#[test]
fn a_socks_client_of_a_closed_pane_gets_nowhere() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let _pane = mgr.forwards.open_pane(1);
        let up = establish(mgr, 1, &conn, &echo.by(Dynamic, 0)).await;
        let before = Arc::strong_count(&conn);
        let mut silent = connect_to(up.bind_port).await;
        until("the first is taken", || {
            Arc::strong_count(&conn) == before + 1
        })
        .await;
        let mut greeted = connect_to(up.bind_port).await;
        greet(&mut greeted).await;

        mgr.close_pane(1);
        drop(conn);
        ask_for(&mut greeted, echo.port).await;
        is_cut(&mut greeted).await;
        is_cut(&mut silent).await;
        until("nothing holds the connection", || host.seen.closed() == 1).await;
        assert_eq!((host.seen.count("tunnel"), echo.came()), (0, 0));
    });
}

/// A client whose pane is closed just before the last of its request is read, in
/// the turn that reads it.
struct ClosedMeanwhile {
    client: DuplexStream,
    left: usize,
    pane: Option<watch::Sender<()>>,
}

impl AsyncRead for ClosedMeanwhile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.client).poll_read(cx, buf);
        self.left -= buf.filled().len() - before;
        if self.left == 0 {
            self.pane = None;
        }
        read
    }
}

impl AsyncWrite for ClosedMeanwhile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.client).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.client).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.client).poll_shutdown(cx)
    }
}

/// The pane can also be closed while its client is being served.
#[test]
fn a_socks_request_that_is_read_as_the_pane_is_closed_gets_nowhere() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let mut both = vec![5, 1, 0, 5, 1, 0, 1, 127, 0, 0, 1];
        both.extend(echo.port.to_be_bytes());
        let (mut line, client) = tokio::io::duplex(64);
        line.write_all(&both).await.unwrap();
        let (pane, owner) = watch::channel(());
        let (_up, forward) = watch::channel(());
        let client = ClosedMeanwhile {
            client,
            left: both.len(),
            pane: Some(pane),
        };
        let far_off = tokio::time::Instant::now() + TOO_LONG;
        let way = by_socks(client, &conn, far_off);
        Until { owner, forward }.carry(way).await;

        line.read_exact(&mut [0u8; 2])
            .await
            .expect("a SOCKS answer");
        is_cut(&mut line).await;
        // The server gets to this one after any that was asked for before it.
        let next = conn.open_tunnel("127.0.0.1", echo.port).await;
        assert!(next.is_ok());
        assert_eq!(host.seen.count("tunnel"), 1);
    });
}

/// The server is still connecting to where it wants to go, and may never say
/// how that went. The pane had the connection to itself.
#[test]
fn a_connection_on_its_way_does_not_outlast_its_pane() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        // A link to a port over there gets the same number here, or another one
        // when that is taken, as it is where the target runs.
        for by in ["a rule", "SOCKS", "a link", "a link to a taken port"] {
            let host = Host::start(Plan::default()).await;
            let echo = Echo::start().await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            let link = async |port| {
                let conn = Arc::clone(&conn);
                let up = mgr.forwards.ensure_loopback(1, conn, "", "127.0.0.1", port);
                up.await.expect("the link leads there").local_port
            };
            let port = match by {
                "a rule" => establish(mgr, 1, &conn, &echo.by(Local, 0)).await.bind_port,
                "SOCKS" => {
                    establish(mgr, 1, &conn, &echo.by(Dynamic, 0))
                        .await
                        .bind_port
                }
                "a link" => link(a_free_port().await).await,
                _ => link(echo.port).await,
            };
            host.seen.hold("tunnel");
            let mut line = connect_to(port).await;
            if by == "SOCKS" {
                greet(&mut line).await;
                ask_for(&mut line, echo.port).await;
            }
            until("the server is asked", || host.seen.count("tunnel") == 1).await;

            mgr.close_pane(1);
            drop(conn);
            is_cut(&mut line).await;
            until("the connection is closed", || host.seen.closed() == 1).await;
            assert_eq!(echo.came(), 0, "{by}: the server was held");
        }
    });
}

async fn a_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    listener.local_addr().expect("bound address").port()
}

/// Taken down by the switch or for good: nobody comes in by it any more, and
/// who is not through yet does not get there. What the server opens after that
/// is closed again. Who is through stays, as long as the pane does.
#[test]
fn a_forward_taken_down_leaves_who_is_through_until_the_pane_is_closed() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        for (kind, for_good) in [
            (Local, false),
            (Local, true),
            (Dynamic, false),
            (Dynamic, true),
        ] {
            let host = Host::start(Plan::default()).await;
            let echo = Echo::start().await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            let up = establish(mgr, 1, &conn, &echo.by(kind, 0)).await;
            let mut through = enter(&host, &echo, &up).await;
            answers(&mut through).await;

            let mut says_no_more = None;
            if kind == Dynamic {
                greet(says_no_more.insert(connect_to(up.bind_port).await)).await;
            }
            host.seen.hold("tunnel");
            let mut on_its_way = connect_to(up.bind_port).await;
            if kind == Dynamic {
                greet(&mut on_its_way).await;
                ask_for(&mut on_its_way, echo.port).await;
            }
            until("the server is asked", || host.seen.count("tunnel") == 2).await;

            if for_good {
                assert_eq!(mgr.forwards.remove(1, up.id).await, []);
            } else {
                let off = mgr.forwards.set_enabled(1, None, up.id, false).await;
                assert!(off.is_ok_and(|list| !list[0].enabled));
            }
            is_cut(&mut on_its_way).await;
            if let Some(line) = &mut says_no_more {
                ask_for(line, echo.port).await;
                is_cut(line).await;
            }
            host.seen.release();
            until("what came too late is closed", || {
                (echo.came(), echo.gone()) == (2, 1)
            })
            .await;
            assert_eq!(host.seen.count("tunnel"), 2);
            answers(&mut through).await;

            let mut after = None;
            if !for_good {
                let conn = Some(Arc::clone(&conn));
                let on = mgr.forwards.set_enabled(1, conn, up.id, true).await;
                let up = &on.expect("it is switched on again")[0];
                answers(after.insert(enter(&host, &echo, up).await)).await;
            }
            mgr.close_pane(1);
            for line in after.iter_mut().chain([&mut through]) {
                is_cut(line).await;
            }
            until("the targets are let go", || echo.gone() == echo.came()).await;
        }
    });
}

/// The same for a forward of the server's.
#[test]
fn a_remote_forward_taken_down_leaves_who_is_through_until_the_pane_is_closed() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        for for_good in [false, true] {
            let host = Host::start(Plan::default()).await;
            let echo = Echo::start().await;
            let conn = dial(mgr, &host.spec()).await.expect("connect");
            let _pane = mgr.forwards.open_pane(1);
            let up = establish(mgr, 1, &conn, &echo.by(Remote, 4022)).await;
            let mut through = enter(&host, &echo, &up).await;
            answers(&mut through).await;

            if for_good {
                assert_eq!(mgr.forwards.remove(1, up.id).await, []);
            } else {
                let off = mgr.forwards.set_enabled(1, None, up.id, false).await;
                assert!(off.is_ok_and(|list| !list[0].enabled));
            }
            assert_eq!(host.seen.count("withdrawn"), 1);
            answers(&mut through).await;

            mgr.close_pane(1);
            is_cut(&mut through).await;
            drop(conn);
            until("nothing holds the connection", || host.seen.closed() == 1).await;
        }
    });
}

/// A workspace's forwards are its own, not a pane's, and it can be opened again.
#[test]
fn what_came_in_by_a_workspaces_forwards_ends_with_it() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let (stopped, other) = (WorkspaceId::new(), WorkspaceId::new());
        let _pane = mgr.forwards.open_pane(1);
        let establish = async |workspace, rule: &SshForwardRule| {
            let up = mgr
                .forwards
                .establish_workspace(workspace, 1, Arc::clone(&conn), rule)
                .await;
            up.expect("the workspace is open")
        };
        let mut lines = Vec::new();
        for (workspace, far_port) in [(stopped, 4021), (other, 4022)] {
            for kind in [Local, Dynamic, Remote] {
                establish(workspace, &echo.by(kind, far_port)).await;
            }
            mgr.forwards
                .ensure_loopback_workspace(workspace, Arc::clone(&conn), "127.0.0.1", echo.port)
                .await
                .expect("the link leads there");
            for up in mgr.list_workspace_forwards(workspace, 1) {
                let mut line = enter(&host, &echo, &up).await;
                answers(&mut line).await;
                lines.push(line);
            }
        }

        mgr.close_pane(1);
        for line in &mut lines {
            answers(line).await;
        }
        mgr.forwards.teardown_workspace(stopped).await;
        for line in &mut lines[..4] {
            is_cut(line).await;
        }
        for line in &mut lines[4..] {
            answers(line).await;
        }
        let again = establish(stopped, &echo.by(Local, 0)).await;
        answers(&mut enter(&host, &echo, &again).await).await;
        mgr.forwards.teardown_workspace(stopped).await;
        mgr.forwards.teardown_workspace(other).await;
    });
}

/// Asked for while the workspace was open, and up only after it was closed.
/// Nobody would get through it, and nobody would stop it.
#[test]
fn a_forward_that_is_up_after_its_workspace_closed_is_stopped() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let workspace = WorkspaceId::new();
        let rule = echo.by(Remote, 4022);
        let establish = || {
            let (conn, rule) = (Arc::clone(&conn), rule.clone());
            async move {
                let forwards = &mgr.forwards;
                forwards
                    .establish_workspace(workspace, 1, conn, &rule)
                    .await
            }
        };

        host.seen.hold("remote forward");
        let adding = tokio::spawn(establish());
        until("the server is asked", || {
            host.seen.count("remote forward") == 1
        })
        .await;
        mgr.forwards.teardown_workspace(workspace).await;
        host.seen.release();
        assert_eq!(adding.await.unwrap(), None);
        assert!(mgr.list_workspace_forwards(workspace, 1).is_empty());
        until("the server is told", || host.seen.count("withdrawn") == 1).await;

        let up = establish().await.expect("it is open again");
        answers(&mut enter(&host, &echo, &up).await).await;
        mgr.forwards.teardown_workspace(workspace).await;
    });
}

/// A forward can be up for months, and take one connection after the other.
#[test]
fn a_connection_that_is_over_leaves_nothing_behind() {
    let mgr = manager(FAR);
    mgr.runtime.block_on(async {
        let host = Host::start(Plan::default()).await;
        let echo = Echo::start().await;
        let conn = dial(mgr, &host.spec()).await.expect("connect");
        let _pane = mgr.forwards.open_pane(1);
        let mut forwards = Vec::new();
        for kind in [Local, Dynamic, Remote] {
            forwards.push(establish(mgr, 1, &conn, &echo.by(kind, 4022)).await);
        }
        let waiting = mgr.forwards.waiting_for(1);
        let only_forwards_wait = || mgr.forwards.waiting_for(1) == waiting;
        let mut held = 0;
        for round in 0..20 {
            for up in &forwards {
                answers(&mut enter(&host, &echo, up).await).await;
            }
            if round == 0 {
                // A forward takes some of what it holds once its task runs,
                // which it does by now.
                until("the first are let go", only_forwards_wait).await;
                held = Arc::strong_count(&conn);
            }
        }
        assert_eq!(echo.came(), 60);
        until("they are all let go", || {
            only_forwards_wait() && Arc::strong_count(&conn) <= held
        })
        .await;
        mgr.close_pane(1);
    });
}
