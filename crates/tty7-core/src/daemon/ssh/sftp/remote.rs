//! An SFTP session as the rest of `sftp` uses it: one in which no wait for the
//! server is without an end.
//!
//! The library (russh-sftp 2) gives every answer ten seconds, however slow the
//! link, except the answers to writes, which it waits for as long as it takes.
//! When the stream ends, it leaves whoever is waiting where they are. So the
//! waiting is done here. What ends it is the server's silence: bytes that keep
//! coming, for this request or another one, say that it is still at work.

use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::{File as LibraryFile, ReadDir};
use russh_sftp::client::{Config, SftpSession};
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::POSIX_RENAME_MARK;

/// How long the server may say nothing while it owes an answer.
#[derive(Debug, Clone, Copy)]
pub(super) struct Patience {
    /// For a request somebody waits for on screen.
    pub(super) answer: Duration,
    /// For a save from the editor, which should not be given up lightly. In
    /// the window of another machine's workspace the app itself waits thirty
    /// seconds, and past those it cannot say what happened.
    pub(super) save: Duration,
    /// For the contents of files. A disk or a link that hangs for a while must
    /// not cost a transfer that has been going for an hour.
    pub(super) transfer: Duration,
}

impl Patience {
    pub(super) const USUAL: Patience = Patience {
        answer: Duration::from_secs(10),
        save: Duration::from_secs(20),
        transfer: Duration::from_secs(30),
    };
}

/// How long the library waits for one answer when bytes do keep coming, and
/// the answer is not among them.
const ONE_ANSWER: Duration = Duration::from_secs(600);

/// How much goes out in one write request, as in OpenSSH's `sftp`. Each is
/// answered on its own, and those answers are all that says a slow upload is
/// moving.
pub(super) const WRITE: usize = 32 * 1024;

/// Write requests under way at a time, for what one channel's window holds.
const WRITES_AT_ONCE: usize = 64;

const LOST: &str = "the connection was lost, or the server ended SFTP";

/// What is known of the stream a session runs over.
pub(super) struct Line {
    heard: Mutex<Heard>,
    ended: watch::Sender<bool>,
}

struct Heard {
    /// When the server last sent anything.
    last: Instant,
    /// The start of a silence somebody has given up on.
    silent_since: Option<Instant>,
}

impl Line {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            heard: Mutex::new(Heard {
                last: Instant::now(),
                silent_since: None,
            }),
            ended: watch::Sender::new(false),
        })
    }

    fn heard(&self) -> std::sync::MutexGuard<'_, Heard> {
        self.heard.lock().unwrap()
    }

    /// The silence that was given up on, if it is still going on.
    fn known_silence(&self) -> Option<Instant> {
        let heard = self.heard();
        heard.silent_since.filter(|since| heard.last <= *since)
    }

    fn end(&self) {
        self.ended.send_replace(true);
    }

    fn has_ended(&self) -> bool {
        *self.ended.borrow()
    }

    async fn until_ended(&self) {
        let _ = self.ended.subscribe().wait_for(|ended| *ended).await;
    }
}

/// Tells [`Line`] what the stream does, and ends it with the session.
pub(super) struct Watched<S> {
    inner: S,
    line: Arc<Line>,
    /// One for each direction, as two tasks run them.
    let_go: [LetGo; 2],
}

/// Done once the [`Sftp`] with the other end is dropped.
struct LetGo {
    held: oneshot::Receiver<()>,
    over: bool,
}

impl LetGo {
    fn is_over(&mut self, cx: &mut Context<'_>) -> bool {
        self.over = self.over || Pin::new(&mut self.held).poll(cx).is_ready();
        self.over
    }
}

/// What an [`Sftp`] keeps of its stream.
pub(super) struct Hold {
    line: Arc<Line>,
    _let_go: [oneshot::Sender<()>; 2],
}

impl<S> Watched<S> {
    pub(super) fn new(inner: S) -> (Self, Hold) {
        let line = Line::new();
        let [(read_end, read), (write_end, write)] = [oneshot::channel(), oneshot::channel()];
        let watched = Self {
            inner,
            line: Arc::clone(&line),
            let_go: [read, write].map(|held| LetGo { held, over: false }),
        };
        let hold = Hold {
            line,
            _let_go: [read_end, write_end],
        };
        (watched, hold)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.let_go[0].is_over(cx) {
            this.line.end();
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let read = ready!(Pin::new(&mut this.inner).poll_read(cx, buf));
        match read.is_ok() && buf.filled().len() > before {
            true => this.line.heard().last = Instant::now(),
            false => this.line.end(),
        }
        Poll::Ready(read)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.let_go[1].is_over(cx) {
            return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
        }
        Pin::new(&mut this.inner).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.let_go[1].is_over(cx) {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// An SFTP session. Asked for anything through [`Sftp::within`].
///
/// Once dropped, its channel is closed, even with the server not reading what
/// was sent to it: left open, each such channel would count against the
/// sessions the server allows on the connection, which panes need too.
pub(super) struct Sftp {
    session: SftpSession,
    /// Whether the server declared `posix-rename@openssh.com`.
    posix_rename: bool,
    spent: AtomicBool,
    hold: Hold,
}

impl Sftp {
    /// Starts the protocol on `stream`, which `hold` came with.
    pub(super) async fn start<S>(
        stream: S,
        hold: Hold,
        posix_rename: &AtomicBool,
    ) -> Result<Self, SftpError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let config = Config {
            max_concurrent_writes: WRITES_AT_ONCE,
            ..Config::default()
        };
        let session = SftpSession::new_with_config(stream, config).await?;
        session.set_timeout(ONE_ANSWER.as_secs());
        Ok(Self {
            session,
            posix_rename: posix_rename.load(Ordering::SeqCst),
            spent: AtomicBool::new(false),
            hold,
        })
    }

    /// The session, for requests that wait out a silence of `patience`.
    pub(super) fn within(&self, patience: Duration) -> Remote<'_> {
        Remote {
            sftp: self,
            patience,
        }
    }

    /// Whether to open another session rather than ask this one for more. An
    /// answer that comes late goes by its request's number and is dropped, so
    /// it cannot be taken for another; but the server may be stuck on that
    /// request for good, and what it opened for one is never closed. The
    /// library, too, can run out: it counts what is open up to what the server
    /// allows, and a file given up or a listing refused stays in that count.
    pub(super) fn is_spent(&self) -> bool {
        self.spent.load(Ordering::SeqCst) || self.hold.line.has_ended()
    }
}

/// An [`Sftp`] and how long to wait for its server.
///
/// An error that is not [`SftpError::Status`] is no answer: unless it was for
/// reading, the request may have been carried out.
#[derive(Clone, Copy)]
pub(super) struct Remote<'a> {
    sftp: &'a Sftp,
    patience: Duration,
}

impl<'a> Remote<'a> {
    async fn answer<T>(
        self,
        request: impl Future<Output = Result<T, SftpError>>,
    ) -> Result<T, SftpError> {
        let line = &self.sftp.hold.line;
        // A server found silent before is not waited for all over again, or a
        // folder of a thousand files would take a thousand times as long.
        let mut since = line.known_silence().unwrap_or_else(Instant::now);
        if line.has_ended() || since.elapsed() >= self.patience {
            return Err(self.unanswered());
        }
        let (mut request, mut ended) = (pin!(request), pin!(line.until_ended()));
        loop {
            tokio::select! {
                biased;
                answer = &mut request => {
                    if let Err(
                        SftpError::UnexpectedPacket | SftpError::Timeout | SftpError::Limited(_),
                    ) = answer
                    {
                        self.sftp.spent.store(true, Ordering::SeqCst);
                    }
                    return answer;
                }
                () = &mut ended => return Err(self.unanswered()),
                () = tokio::time::sleep_until(since + self.patience) => {}
            }
            let mut heard = line.heard();
            if heard.last <= since {
                heard.silent_since = Some(since);
                self.sftp.spent.store(true, Ordering::SeqCst);
                drop(heard);
                return Err(self.unanswered());
            }
            since = heard.last;
        }
    }

    fn unanswered(self) -> SftpError {
        SftpError::UnexpectedBehavior(match self.sftp.hold.line.has_ended() {
            true => LOST.to_string(),
            false => format!("the server has not answered for {:?}", self.patience),
        })
    }

    pub(super) async fn metadata(self, path: String) -> Result<FileAttributes, SftpError> {
        self.answer(self.sftp.session.metadata(path)).await
    }

    pub(super) async fn symlink_metadata(self, path: String) -> Result<FileAttributes, SftpError> {
        self.answer(self.sftp.session.symlink_metadata(path)).await
    }

    pub(super) async fn set_metadata(
        self,
        path: String,
        attrs: FileAttributes,
    ) -> Result<(), SftpError> {
        self.answer(self.sftp.session.set_metadata(path, attrs))
            .await
    }

    pub(super) async fn read_dir(self, path: String) -> Result<ReadDir, SftpError> {
        self.answer(self.sftp.session.read_dir(path)).await
    }

    pub(super) async fn create_dir(self, path: String) -> Result<(), SftpError> {
        self.answer(self.sftp.session.create_dir(path)).await
    }

    pub(super) async fn remove_dir(self, path: String) -> Result<(), SftpError> {
        self.answer(self.sftp.session.remove_dir(path)).await
    }

    pub(super) async fn remove_file(self, path: String) -> Result<(), SftpError> {
        self.answer(self.sftp.session.remove_file(path)).await
    }

    pub(super) async fn rename(self, from: &str, to: &str) -> Result<(), SftpError> {
        self.answer(self.sftp.session.rename(from, to)).await
    }

    /// Renames `from` over the file at `to` in one step, so there is no moment
    /// without a file there. `None` when the server does not offer it.
    pub(super) async fn posix_rename(self, from: &str, to: &str) -> Option<Result<(), SftpError>> {
        if !self.sftp.posix_rename {
            return None;
        }
        Some(self.rename(from, &format!("{POSIX_RENAME_MARK}{to}")).await)
    }

    pub(super) async fn read_link(self, path: String) -> Result<String, SftpError> {
        self.answer(self.sftp.session.read_link(path)).await
    }

    pub(super) async fn canonicalize(self, path: String) -> Result<String, SftpError> {
        self.answer(self.sftp.session.canonicalize(path)).await
    }

    pub(super) async fn open(
        self,
        path: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<RemoteFile<'a>, SftpError> {
        let open = self
            .sftp
            .session
            .open_with_flags_and_attributes(path, flags, attrs);
        let file = self.answer(open).await?;
        Ok(RemoteFile {
            file: Some(file),
            closing: None,
            remote: self,
        })
    }
}

/// An open file on the server. Closed when dropped, without waiting for that.
///
/// The library gives a refusal to read or write as text, so here an error does
/// not say whether there was an answer.
pub(super) struct RemoteFile<'a> {
    /// `None` once it is being closed.
    file: Option<LibraryFile>,
    closing: Option<JoinHandle<Result<(), SftpError>>>,
    remote: Remote<'a>,
}

fn as_text(e: std::io::Error) -> SftpError {
    SftpError::UnexpectedBehavior(e.to_string())
}

/// Closes `file` in a task of its own, which goes on when nobody waits for it
/// any longer. The library asks for it a second time if it is broken off, and
/// by then the server may know another file by the same number. And it takes a
/// file off its count of open ones only here, not when that is dropped.
fn close_apart(mut file: LibraryFile, line: Arc<Line>) -> JoinHandle<Result<(), SftpError>> {
    tokio::spawn(async move {
        tokio::select! {
            closed = file.shutdown() => closed.map_err(as_text),
            () = line.until_ended() => Err(SftpError::UnexpectedBehavior(LOST.to_string())),
        }
    })
}

impl RemoteFile<'_> {
    fn file(&self) -> &LibraryFile {
        self.file.as_ref().expect("asked of only while open")
    }

    fn file_mut(&mut self) -> &mut LibraryFile {
        self.file.as_mut().expect("asked of only while open")
    }

    pub(super) async fn metadata(&self) -> Result<FileAttributes, SftpError> {
        self.remote.answer(self.file().metadata()).await
    }

    pub(super) async fn set_metadata(&self, attrs: FileAttributes) -> Result<(), SftpError> {
        self.remote.answer(self.file().set_metadata(attrs)).await
    }

    pub(super) async fn read(&mut self, buf: &mut [u8]) -> Result<usize, SftpError> {
        let remote = self.remote;
        let read = async { self.file_mut().read(buf).await.map_err(as_text) };
        remote.answer(read).await
    }

    /// Sends `data`, saying after each part how much that was. The answers to
    /// the last of it are waited for in [`Self::flush`].
    pub(super) async fn write_all(
        &mut self,
        data: &[u8],
        mut sent: impl FnMut(usize),
    ) -> Result<(), SftpError> {
        let remote = self.remote;
        for part in data.chunks(WRITE) {
            let write = async { self.file_mut().write_all(part).await.map_err(as_text) };
            remote.answer(write).await?;
            sent(part.len());
        }
        Ok(())
    }

    pub(super) async fn flush(&mut self) -> Result<(), SftpError> {
        let remote = self.remote;
        let flush = async { self.file_mut().flush().await.map_err(as_text) };
        remote.answer(flush).await
    }

    /// Closes the file, or waits on for that if it was begun before.
    pub(super) async fn close(&mut self) -> Result<(), SftpError> {
        let remote = self.remote;
        if let Some(file) = self.file.take() {
            self.closing = Some(close_apart(file, Arc::clone(&remote.sftp.hold.line)));
        }
        let closed = async {
            let Some(closing) = &mut self.closing else {
                return Ok(());
            };
            let closed = closing.await;
            self.closing = None;
            closed.unwrap_or_else(|e| Err(as_text(e.into())))
        };
        remote.answer(closed).await
    }

    /// Closes a file nothing is to come of. What is asked next comes after
    /// that for the server.
    ///
    /// Unless it was being closed already, this leaves it to the library's
    /// drop, for which the answers to the writes under way do not matter.
    pub(super) async fn give_up(mut self) {
        match self.file.take() {
            Some(file) => drop(file),
            None => drop(self.close().await),
        }
    }
}

impl Drop for RemoteFile<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            close_apart(file, Arc::clone(&self.remote.sftp.hold.line));
        }
    }
}
