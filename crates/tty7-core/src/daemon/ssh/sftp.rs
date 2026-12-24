use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::File as RemoteFile;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::daemon::protocol::{
    SftpEntry, SftpEntryKind, SftpJobProgress, SftpJobState, SftpOp, SftpOpResult,
    SftpTransferKind, SftpTransferSpec,
};

use super::{ConnectionKey, SshConnection, SshManager};

const CHUNK: usize = 256 * 1024;

const JOB_RETENTION: Duration = Duration::from_secs(30);

pub fn remote_join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "/" {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!(
            "{}/{}",
            dir.trim_end_matches('/'),
            name.trim_start_matches('/')
        )
    }
}

pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

pub fn remote_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

pub fn upload_temp_name(remote: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{remote}.tty7-upload-{:x}{:x}", nanos, n)
}

pub fn safe_local_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn download_temp_path(lpath: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut os = lpath.as_os_str().to_os_string();
    os.push(format!(".tty7-download-{:x}{:x}", nanos, n));
    PathBuf::from(os)
}

fn classify(attrs: &FileAttributes) -> SftpEntryKind {
    if attrs.is_symlink() {
        SftpEntryKind::Symlink
    } else if attrs.is_dir() {
        SftpEntryKind::Dir
    } else {
        SftpEntryKind::File
    }
}

fn entry_from_attrs(name: &str, attrs: &FileAttributes) -> SftpEntry {
    SftpEntry {
        name: name.to_string(),
        kind: classify(attrs),
        size: attrs.size.unwrap_or(0),
        mtime: attrs.mtime.map(u64::from).unwrap_or(0),
        permissions: attrs.permissions.unwrap_or(0),
        target_is_dir: false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProgress {
    pub state: SftpJobState,
    pub current: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub error: Option<String>,
}

impl JobProgress {
    pub fn new() -> Self {
        Self {
            state: SftpJobState::Running,
            current: String::new(),
            bytes_done: 0,
            bytes_total: 0,
            error: None,
        }
    }

    fn is_terminal(&self) -> bool {
        !matches!(self.state, SftpJobState::Running)
    }

    pub fn set_total(&mut self, total: u64) {
        if !self.is_terminal() {
            self.bytes_total = total;
        }
    }

    pub fn set_current(&mut self, path: impl Into<String>) {
        if !self.is_terminal() {
            self.current = path.into();
        }
    }

    pub fn add_bytes(&mut self, n: u64) {
        if !self.is_terminal() {
            self.bytes_done = self.bytes_done.saturating_add(n);
        }
    }

    pub fn finish(&mut self) {
        if !self.is_terminal() {
            self.state = SftpJobState::Done;
        }
    }

    pub fn fail(&mut self, reason: impl Into<String>) {
        if !self.is_terminal() {
            self.state = SftpJobState::Error;
            self.error = Some(reason.into());
        }
    }

    pub fn cancel(&mut self) {
        if !self.is_terminal() {
            self.state = SftpJobState::Cancelled;
        }
    }
}

impl Default for JobProgress {
    fn default() -> Self {
        Self::new()
    }
}

struct Job {
    id: u64,
    pane_id: u64,
    kind: SftpTransferKind,
    local: String,
    remote: String,
    cancel: AtomicBool,
    progress: Mutex<JobProgress>,
    done_at: Mutex<Option<Instant>>,
}

impl Job {
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn set_total(&self, total: u64) {
        self.progress.lock().unwrap().set_total(total);
    }

    fn set_current(&self, path: impl Into<String>) {
        self.progress.lock().unwrap().set_current(path);
    }

    fn add_bytes(&self, n: u64) {
        self.progress.lock().unwrap().add_bytes(n);
    }

    fn finish(&self) {
        self.progress.lock().unwrap().finish();
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn fail(&self, reason: impl Into<String>) {
        self.progress.lock().unwrap().fail(reason);
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn mark_cancelled(&self) {
        self.progress.lock().unwrap().cancel();
        *self.done_at.lock().unwrap() = Some(Instant::now());
    }

    fn snapshot(&self) -> SftpJobProgress {
        let p = self.progress.lock().unwrap();
        SftpJobProgress {
            job_id: self.id,
            pane_id: self.pane_id,
            kind: self.kind,
            state: p.state,
            current: p.current.clone(),
            bytes_done: p.bytes_done,
            bytes_total: p.bytes_total,
            error: p.error.clone(),
            local: self.local.clone(),
            remote: self.remote.clone(),
        }
    }

    fn is_expired(&self) -> bool {
        matches!(
            *self.done_at.lock().unwrap(),
            Some(t) if t.elapsed() > JOB_RETENTION
        )
    }
}

struct SessionSlot {
    inner: tokio::sync::Mutex<Option<CachedSession>>,
}

struct CachedSession {
    conn: Weak<SshConnection>,
    sftp: Arc<Sftp>,
}

pub struct SftpManager {
    sessions: Mutex<HashMap<ConnectionKey, Arc<SessionSlot>>>,
    jobs: Mutex<HashMap<u64, Arc<Job>>>,
    next_job: AtomicU64,
}

impl SftpManager {
    pub fn global() -> &'static SftpManager {
        static MANAGER: OnceLock<SftpManager> = OnceLock::new();
        MANAGER.get_or_init(|| SftpManager {
            sessions: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            next_job: AtomicU64::new(1),
        })
    }

    pub fn list(&self, conn: &Arc<SshConnection>, path: &str) -> Result<Vec<SftpEntry>, String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move { list_dir(&sftp, path).await })
                .await
        })
    }

    pub fn put_bytes(
        &self,
        conn: &Arc<SshConnection>,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move {
                let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
                let mut file = sftp
                    .open_with_flags(path.to_string(), flags)
                    .await
                    .map_err(|e| format!("{e}"))?;
                let mut written = 0u64;
                for chunk in bytes.chunks(CHUNK) {
                    file.write_all(chunk).await.map_err(|e| format!("{e}"))?;
                    written += chunk.len() as u64;
                    on_progress(written);
                }
                file.flush().await.map_err(|e| format!("{e}"))?;
                file.shutdown().await.map_err(|e| format!("{e}"))?;
                Ok(())
            })
            .await
        })
    }

    pub fn op(&self, conn: &Arc<SshConnection>, op: &SftpOp) -> SftpOpResult {
        let result = SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move { run_op(&sftp, op).await })
                .await
        });
        match result {
            Ok(r) => r,
            Err(e) => SftpOpResult::Error(e),
        }
    }

    pub fn start_transfer(
        &'static self,
        conn: &Arc<SshConnection>,
        spec: SftpTransferSpec,
    ) -> Result<u64, String> {
        let sftp = SshManager::global()
            .handle()
            .block_on(async { self.session_for(conn).await })?;

        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(Job {
            id,
            pane_id: spec.pane_id,
            kind: spec.kind,
            local: spec.local.to_string_lossy().to_string(),
            remote: spec.remote.clone(),
            cancel: AtomicBool::new(false),
            progress: Mutex::new(JobProgress::new()),
            done_at: Mutex::new(None),
        });
        self.jobs.lock().unwrap().insert(id, job.clone());

        SshManager::global().handle().spawn(async move {
            run_transfer(sftp, spec, job).await;
        });
        Ok(id)
    }

    pub fn cancel(&self, job_id: u64) -> Vec<SftpJobProgress> {
        let pane = {
            let jobs = self.jobs.lock().unwrap();
            if let Some(job) = jobs.get(&job_id) {
                job.cancel.store(true, Ordering::SeqCst);
                Some(job.pane_id)
            } else {
                None
            }
        };
        match pane {
            Some(pane_id) => self.list_jobs(pane_id),
            None => Vec::new(),
        }
    }

    pub fn list_jobs(&self, pane_id: u64) -> Vec<SftpJobProgress> {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|_, job| !job.is_expired());
        let mut out: Vec<SftpJobProgress> = jobs
            .values()
            .filter(|j| j.pane_id == pane_id)
            .map(|j| j.snapshot())
            .collect();
        out.sort_by_key(|j| j.job_id);
        out
    }

    async fn with_session<T, F, Fut>(&self, conn: &Arc<SshConnection>, f: F) -> Result<T, String>
    where
        F: Fn(Arc<Sftp>) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let sftp = self.session_for(conn).await?;
        match f(sftp).await {
            Ok(v) => Ok(v),
            Err(e) if is_transport_failure(&e) => {
                self.invalidate(conn.key());
                let sftp = self.session_for(conn).await?;
                f(sftp).await
            }
            Err(e) => Err(e),
        }
    }

    async fn session_for(&self, conn: &Arc<SshConnection>) -> Result<Arc<Sftp>, String> {
        let slot = {
            let mut map = self.sessions.lock().unwrap();
            map.entry(conn.key().clone())
                .or_insert_with(|| {
                    Arc::new(SessionSlot {
                        inner: tokio::sync::Mutex::new(None),
                    })
                })
                .clone()
        };
        let mut guard = slot.inner.lock().await;
        if let Some(cached) = guard.as_ref() {
            let same = cached.conn.upgrade().is_some_and(|c| Arc::ptr_eq(&c, conn));
            if same && conn.is_alive() {
                return Ok(cached.sftp.clone());
            }
        }
        let sftp = open_sftp(conn).await?;
        *guard = Some(CachedSession {
            conn: Arc::downgrade(conn),
            sftp: sftp.clone(),
        });
        Ok(sftp)
    }

    fn invalidate(&self, key: &ConnectionKey) {
        self.sessions.lock().unwrap().remove(key);
    }
}

fn is_transport_failure(msg: &str) -> bool {
    const MARKERS: &[&str] = &[
        "I/O:",
        "Unexpected EOF",
        "Timeout",
        "Unexpected packet",
        "SendError",
        "RecvError",
    ];
    MARKERS.iter().any(|m| msg.contains(m))
}

#[cfg(not(test))]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

const SFTP_REFUSED: &str = "the server refused to start SFTP — its sshd_config needs a \
     `Subsystem sftp` line";
const SFTP_EXITED: &str = "the server's SFTP program exited before it answered — is \
     sftp-server installed where its sshd_config `Subsystem sftp` line points?";

/// SFTP failures that happen before the protocol starts all used to surface
/// as the library's request timeout, ten seconds later, as "Timeout". Each
/// has its own cause on the server and its own fix, so each is told apart
/// here: the subsystem request's answer is read instead of ignored, and the
/// first bytes back are checked to be an SFTP version reply.
async fn open_sftp(conn: &Arc<SshConnection>) -> Result<Arc<Sftp>, String> {
    let mut channel = conn
        .open_session_channel()
        .await
        .map_err(|e| format!("open sftp channel failed: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem request failed: {e}"))?;
    match tokio::time::timeout(SUBSYSTEM_REPLY_TIMEOUT, subsystem_reply(&mut channel)).await {
        Ok(reply) => reply?,
        Err(_) => return Err("sftp subsystem request got no answer: Timeout".into()),
    }
    let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
    let probe = FirstPacketProbe::new(channel.into_stream(), verdict_tx);
    let posix_rename = Arc::clone(&probe.posix_rename);
    let stream = PosixRenameRequests::new(probe);
    // Biased, verdict first: a rejected probe hands the library an end of
    // stream, and its own error for that must not win the race against the
    // reason the probe already sent.
    tokio::select! {
        biased;
        Ok(reason) = verdict_rx => Err(reason),
        session = SftpSession::new(stream) => match session {
            Ok(session) => Ok(Arc::new(Sftp {
                session,
                posix_rename: posix_rename.load(Ordering::SeqCst),
            })),
            Err(e) => Err(format!("sftp init failed: {e}")),
        }
    }
}

/// An SFTP session, and whether its server declared
/// `posix-rename@openssh.com`.
struct Sftp {
    session: SftpSession,
    posix_rename: bool,
}

impl std::ops::Deref for Sftp {
    type Target = SftpSession;

    fn deref(&self) -> &SftpSession {
        &self.session
    }
}

impl Sftp {
    /// Renames `from` over the file at `to` in one step, so there is no moment
    /// without a file there. `None` when the server does not offer it.
    async fn posix_rename(&self, from: &str, to: &str) -> Option<Result<(), SftpError>> {
        if !self.posix_rename {
            return None;
        }
        let to = format!("{POSIX_RENAME_MARK}{to}");
        Some(self.session.rename(from.to_string(), to).await)
    }
}

async fn subsystem_reply(channel: &mut russh::Channel<russh::client::Msg>) -> Result<(), String> {
    use russh::ChannelMsg;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => return Err(SFTP_REFUSED.into()),
            Some(ChannelMsg::Data { data }) => return Err(not_sftp(&data)),
            Some(ChannelMsg::Eof | ChannelMsg::Close | ChannelMsg::ExitStatus { .. }) | None => {
                return Err(SFTP_EXITED.into());
            }
            Some(_) => {}
        }
    }
}

fn not_sftp(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line: String = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    format!(
        "the server printed text where SFTP should start (\"{line}\") — a shell startup \
         file that prints on non-interactive logins breaks SFTP; guard it with an \
         interactive-shell check"
    )
}

/// The largest version reply worth believing: the library's own default cap
/// on a packet. Text read as a length prefix lands far above it.
const MAX_VERSION_PACKET: u32 = 256 * 1024;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_RENAME: u8 = 18;
const SSH_FXP_EXTENDED: u8 = 200;

const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// Passes a channel through to the SFTP library once its first five bytes
/// read as the header of a version reply. Anything else — text, or the end
/// of the stream — is reported on `verdict` and read as end of stream, since
/// the library itself would only wait out its request timeout on it.
///
/// The version reply is held until it is whole: it is where the server says
/// what it can do beyond the protocol, and the library keeps that to itself.
struct FirstPacketProbe<S> {
    inner: S,
    head: Vec<u8>,
    passed: bool,
    verdict: Option<tokio::sync::oneshot::Sender<String>>,
    /// Whether the version reply declared [`POSIX_RENAME`]. Settled before
    /// the library is given the first byte of it.
    posix_rename: Arc<AtomicBool>,
}

impl<S> FirstPacketProbe<S> {
    fn new(inner: S, verdict: tokio::sync::oneshot::Sender<String>) -> Self {
        Self {
            inner,
            head: Vec::new(),
            passed: false,
            verdict: Some(verdict),
            posix_rename: Arc::new(AtomicBool::new(false)),
        }
    }

    fn reject(&mut self, reason: String) {
        if let Some(tx) = self.verdict.take() {
            let _ = tx.send(reason);
        }
    }
}

fn is_version_header(head: &[u8]) -> bool {
    let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    (1..=MAX_VERSION_PACKET).contains(&len) && head[4] == SSH_FXP_VERSION
}

/// The length of the packet `bytes` starts with, its own length field
/// included.
fn packet_len(bytes: &[u8]) -> Option<usize> {
    let len = bytes.first_chunk::<4>()?;
    Some(u32::from_be_bytes(*len) as usize + 4)
}

/// The length-prefixed string `bytes` starts with, and what follows it.
fn wire_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = bytes.split_first_chunk::<4>()?;
    rest.split_at_checked(u32::from_be_bytes(*len) as usize)
}

/// Whether a version reply lists [`POSIX_RENAME`]: past the header and the
/// version number it is pairs of an extension's name and its version.
fn declares_posix_rename(version_reply: &[u8]) -> bool {
    let mut rest = version_reply.get(9..).unwrap_or_default();
    while let Some((name, after)) = wire_string(rest) {
        let Some((version, after)) = wire_string(after) else {
            return false;
        };
        if name == POSIX_RENAME.as_bytes() {
            return version == b"1";
        }
        rest = after;
    }
    false
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for FirstPacketProbe<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if !this.passed {
            if this.verdict.is_none() {
                return Poll::Ready(Ok(()));
            }
            loop {
                if this.head.len() >= 5 {
                    if !is_version_header(&this.head) {
                        let reason = not_sftp(&this.head);
                        this.reject(reason);
                        return Poll::Ready(Ok(()));
                    }
                    if packet_len(&this.head).is_some_and(|len| this.head.len() >= len) {
                        break;
                    }
                }
                let mut chunk = [0u8; 512];
                let mut rb = tokio::io::ReadBuf::new(&mut chunk);
                match std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) if rb.filled().is_empty() => {
                        this.reject(SFTP_EXITED.into());
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Ok(())) => this.head.extend_from_slice(rb.filled()),
                }
            }
            this.posix_rename
                .store(declares_posix_rename(&this.head), Ordering::SeqCst);
            this.passed = true;
            this.verdict = None;
        }
        if !this.head.is_empty() {
            let n = this.head.len().min(buf.remaining());
            buf.put_slice(&this.head[..n]);
            this.head.drain(..n);
            return Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for FirstPacketProbe<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Put in front of a rename's new path by [`Sftp::posix_rename`]. No path on a
/// server can hold a NUL, so nothing else asks for a rename that looks so.
const POSIX_RENAME_MARK: &str = "\0posix-rename\0";

/// Sends the renames that carry [`POSIX_RENAME_MARK`] as [`POSIX_RENAME`].
///
/// The SFTP library in use (russh-sftp 2) has no such request, and keeps the
/// raw session one could be sent on to itself. Rewritten here, the request
/// goes out under the id the library gave the rename, and its answer, a plain
/// status either way, comes back to that caller. russh-sftp 4 has the request;
/// this goes when the dependency moves there.
struct PosixRenameRequests<S> {
    inner: S,
    /// How much of the packet being passed through is still to come. A packet
    /// can take several writes, and the later ones are file contents, which
    /// may read as anything.
    rest: usize,
    /// The request being sent in place of the one handed in, and how much of
    /// it has gone out.
    rewritten: Option<(Vec<u8>, usize)>,
}

impl<S> PosixRenameRequests<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            rest: 0,
            rewritten: None,
        }
    }
}

/// The [`POSIX_RENAME`] request to send for `packet`, when it is a rename that
/// carries the mark.
fn posix_rename_request(packet: &[u8]) -> Option<Vec<u8>> {
    let (kind, body) = packet.get(4..)?.split_first()?;
    if *kind != SSH_FXP_RENAME {
        return None;
    }
    let (id, body) = body.split_first_chunk::<4>()?;
    let (from, body) = wire_string(body)?;
    let (to, _) = wire_string(body)?;
    let to = to.strip_prefix(POSIX_RENAME_MARK.as_bytes())?;

    let mut request = vec![SSH_FXP_EXTENDED];
    request.extend_from_slice(id);
    for part in [POSIX_RENAME.as_bytes(), from, to] {
        request.extend_from_slice(&(part.len() as u32).to_be_bytes());
        request.extend_from_slice(part);
    }
    let mut out = (request.len() as u32).to_be_bytes().to_vec();
    out.append(&mut request);
    Some(out)
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PosixRenameRequests<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PosixRenameRequests<S> {
    /// The library writes one packet at a time with `write_all`, so a write
    /// that starts a packet holds all of it, and one that was not taken whole
    /// comes back with the rest.
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::task::{Poll, ready};
        let this = self.get_mut();
        if this.rest == 0 && this.rewritten.is_none() {
            this.rewritten = posix_rename_request(data).map(|request| (request, 0));
        }
        if let Some((request, sent)) = &mut this.rewritten {
            while *sent < request.len() {
                let n =
                    ready!(std::pin::Pin::new(&mut this.inner).poll_write(cx, &request[*sent..]))?;
                if n == 0 {
                    return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                *sent += n;
            }
            this.rewritten = None;
            return Poll::Ready(Ok(data.len()));
        }
        let n = ready!(std::pin::Pin::new(&mut this.inner).poll_write(cx, data))?;
        if this.rest == 0 {
            this.rest = packet_len(data).unwrap_or(data.len());
        }
        this.rest = this.rest.saturating_sub(n);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

async fn list_dir(sftp: &SftpSession, path: &str) -> Result<Vec<SftpEntry>, String> {
    let read_dir = sftp.read_dir(path).await.map_err(|e| format!("{e}"))?;
    let mut out = Vec::new();
    for entry in read_dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let attrs = entry.metadata();
        let mut e = entry_from_attrs(&name, &attrs);
        if e.kind == SftpEntryKind::Symlink {
            if let Ok(target) = sftp.metadata(remote_join(path, &name)).await {
                e.target_is_dir = target.is_dir();
            }
        }
        out.push(e);
    }
    Ok(out)
}

async fn run_op(sftp: &SftpSession, op: &SftpOp) -> Result<SftpOpResult, String> {
    Ok(match op {
        SftpOp::Stat { path } => {
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Stat(entry_from_attrs(&remote_basename(path), &attrs))
        }
        SftpOp::Mkdir { path } => {
            sftp.create_dir(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::CreateFile { path } => {
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
            let mut file = sftp
                .open_with_flags(path.clone(), flags)
                .await
                .map_err(|e| format!("{e}"))?;
            file.flush().await.ok();
            file.shutdown().await.ok();
            SftpOpResult::Done
        }
        SftpOp::RemoveFile { path } => {
            sftp.remove_file(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::RemoveDir { path } => {
            remove_dir_recursive(sftp, path).await?;
            SftpOpResult::Done
        }
        SftpOp::Rename { from, to } => {
            sftp.rename(from.clone(), to.clone())
                .await
                .map_err(|e| format!("rename failed: {e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Chmod { path, mode } => {
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(*mode);
            sftp.set_metadata(path.clone(), attrs)
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Readlink { path } => {
            let target = sftp
                .read_link(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Link(target)
        }
        SftpOp::Realpath { path } => {
            let resolved = sftp
                .canonicalize(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Link(resolved)
        }
        SftpOp::ReadFile { path, max_bytes } => {
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            if attrs.is_dir() {
                return Err("is a directory".to_string());
            }
            // Checked before the read, not after: a body clipped at the limit
            // would round-trip through the editor and be saved back short.
            let size = attrs.size.unwrap_or(0);
            if size > *max_bytes {
                return Err(format!(
                    "file is {size} bytes, larger than the {max_bytes}-byte limit"
                ));
            }
            let mut file = sftp.open(path.clone()).await.map_err(|e| format!("{e}"))?;
            let mut bytes = Vec::with_capacity(size.min(*max_bytes) as usize);
            let mut buf = vec![0u8; CHUNK];
            loop {
                let n = file.read(&mut buf).await.map_err(|e| format!("{e}"))?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                // The size the stat reported is a moment old; the file may
                // have grown since. The limit holds either way.
                if bytes.len() as u64 > *max_bytes {
                    return Err(format!(
                        "file grew past the {max_bytes}-byte limit mid-read"
                    ));
                }
            }
            SftpOpResult::File {
                entry: entry_from_attrs(&remote_basename(path), &attrs),
                bytes,
            }
        }
        SftpOp::WriteFile { path, bytes } => {
            // In place on purpose — truncate and rewrite the same inode. The
            // temp-and-rename dance the transfer path does cannot always give
            // the file its owner back, and never its hard links or ACL. This
            // op overwrites a file the user just had open in the editor, so
            // its identity is worth more than crash-atomicity here.
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
            let mut file = sftp
                .open_with_flags(path.clone(), flags)
                .await
                .map_err(|e| format!("{e}"))?;
            for chunk in bytes.chunks(CHUNK) {
                file.write_all(chunk).await.map_err(|e| format!("{e}"))?;
            }
            file.flush().await.map_err(|e| format!("{e}"))?;
            file.shutdown().await.map_err(|e| format!("{e}"))?;
            // The fresh stat is the editor's baseline for spotting external
            // changes; without it every save would read as a conflict.
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("written, but stat after failed: {e}"))?;
            SftpOpResult::Stat(entry_from_attrs(&remote_basename(path), &attrs))
        }
    })
}

async fn remove_dir_recursive(sftp: &SftpSession, path: &str) -> Result<(), String> {
    enum Step {
        Enter(String),
        RemoveDir(String),
    }
    let mut stack = vec![Step::Enter(path.to_string())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(dir) => {
                stack.push(Step::RemoveDir(dir.clone()));
                let read_dir = sftp
                    .read_dir(dir.clone())
                    .await
                    .map_err(|e| format!("{e}"))?;
                for entry in read_dir {
                    let name = entry.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    let child = remote_join(&dir, &name);
                    let attrs = entry.metadata();
                    if attrs.is_dir() && !attrs.is_symlink() {
                        stack.push(Step::Enter(child));
                    } else {
                        let _ = sftp.remove_file(child).await;
                    }
                }
            }
            Step::RemoveDir(dir) => {
                sftp.remove_dir(dir).await.map_err(|e| format!("{e}"))?;
            }
        }
    }
    Ok(())
}

async fn run_transfer(sftp: Arc<Sftp>, spec: SftpTransferSpec, job: Arc<Job>) {
    let result = match spec.kind {
        SftpTransferKind::Download => download(&sftp, &spec, &job).await,
        SftpTransferKind::Upload => upload(&sftp, &spec, &job).await,
    };
    match result {
        Ok(()) => job.finish(),
        // Only what the cancel itself ended: an upload can fail after it in a
        // way that leaves something to be told.
        Err(e) if job.is_cancelled() && e == cancelled() => job.mark_cancelled(),
        Err(e) => job.fail(e),
    }
}

fn cancelled() -> String {
    "cancelled".to_string()
}

async fn download(sftp: &SftpSession, spec: &SftpTransferSpec, job: &Job) -> Result<(), String> {
    let total = remote_size(sftp, &spec.remote, spec.recursive, job).await?;
    job.set_total(total);

    let root_attrs = sftp
        .metadata(spec.remote.clone())
        .await
        .map_err(|e| format!("{e}"))?;
    let mut stack = vec![(spec.remote.clone(), spec.local.clone(), root_attrs)];
    while let Some((rpath, lpath, attrs)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if attrs.is_dir() {
            if !spec.recursive {
                return Err("remote path is a directory (enable recursive)".to_string());
            }
            tokio::fs::create_dir_all(&lpath)
                .await
                .map_err(|e| format!("create local dir: {e}"))?;
            let read_dir = sftp
                .read_dir(rpath.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            for entry in read_dir {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                if !safe_local_name(&name) {
                    log::warn!(
                        "sftp download: skipping remote entry with unsafe name {name:?} under {rpath}"
                    );
                    continue;
                }
                let cattrs = entry.metadata();
                if cattrs.is_symlink() {
                    log::debug!("sftp download: skipping symlink {name:?} under {rpath}");
                    continue;
                }
                stack.push((remote_join(&rpath, &name), lpath.join(&name), cattrs));
            }
        } else {
            download_file(sftp, &rpath, &lpath, attrs.permissions, job).await?;
        }
    }
    Ok(())
}

async fn download_file(
    sftp: &SftpSession,
    rpath: &str,
    lpath: &Path,
    mode: Option<u32>,
    job: &Job,
) -> Result<(), String> {
    job.set_current(rpath.to_string());
    if let Some(parent) = lpath.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let temp = download_temp_path(lpath);
    let result: Result<(), String> = async {
        let mut remote = sftp
            .open(rpath.to_string())
            .await
            .map_err(|e| format!("{e}"))?;
        let mut local = tokio::fs::File::create(&temp)
            .await
            .map_err(|e| format!("create {}: {e}", temp.display()))?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            if job.is_cancelled() {
                return Err(cancelled());
            }
            let n = remote.read(&mut buf).await.map_err(|e| format!("{e}"))?;
            if n == 0 {
                break;
            }
            local
                .write_all(&buf[..n])
                .await
                .map_err(|e| format!("write local: {e}"))?;
            job.add_bytes(n as u64);
        }
        local
            .flush()
            .await
            .map_err(|e| format!("write local: {e}"))?;
        Ok(())
    }
    .await;

    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&temp, lpath).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(format!("rename into {}: {e}", lpath.display()));
    }
    preserve_mode(lpath, mode);
    Ok(())
}

async fn upload(sftp: &Sftp, spec: &SftpTransferSpec, job: &Job) -> Result<(), String> {
    let total = local_size(&spec.local, spec.recursive, job).await?;
    job.set_total(total);

    let root_is_dir = tokio::fs::metadata(&spec.local)
        .await
        .map_err(|e| format!("stat {}: {e}", spec.local.display()))?
        .is_dir();
    let mut stack = vec![(spec.local.clone(), spec.remote.clone(), root_is_dir)];
    while let Some((lpath, rpath, is_dir)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if is_dir {
            if !spec.recursive {
                return Err("local path is a directory (enable recursive)".to_string());
            }
            if let Err(e) = sftp.create_dir(rpath.clone()).await {
                // Usually because there is one already, and then what is in
                // the two is merged. Not every server says what is there.
                match sftp.metadata(rpath.clone()).await {
                    Ok(there) if matches!(type_bits(&there), 0 | 0o040000) => {}
                    Ok(_) => {
                        return Err(format!(
                            "{rpath} is not a folder on the server, and a folder cannot replace it"
                        ));
                    }
                    Err(_) => return Err(format!("create {rpath}: {e}")),
                }
            }
            let mut read_dir = tokio::fs::read_dir(&lpath)
                .await
                .map_err(|e| format!("read local dir: {e}"))?;
            while let Some(child) = read_dir
                .next_entry()
                .await
                .map_err(|e| format!("read local dir: {e}"))?
            {
                let ftype = child
                    .file_type()
                    .await
                    .map_err(|e| format!("stat {}: {e}", child.path().display()))?;
                if ftype.is_symlink() {
                    log::debug!("sftp upload: skipping symlink {}", child.path().display());
                    continue;
                }
                let name = child.file_name().to_string_lossy().to_string();
                stack.push((child.path(), remote_join(&rpath, &name), ftype.is_dir()));
            }
        } else {
            upload_file(sftp, &lpath, &rpath, job).await?;
        }
    }
    Ok(())
}

/// Uploads one file: under a temporary name beside the target, then renamed
/// into place. A file already there is not touched before that rename. It
/// keeps its permissions, the link it was reached through, and its owner as
/// far as the server lets this login set one.
async fn upload_file(sftp: &Sftp, lpath: &Path, rpath: &str, job: &Job) -> Result<(), String> {
    job.set_current(rpath.to_string());
    let mut local = tokio::fs::File::open(lpath)
        .await
        .map_err(|e| format!("open {}: {e}", lpath.display()))?;
    let (target, replaced) = upload_target(sftp, rpath).await?;
    let temp = upload_temp_name(&target);

    let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
    let mut attrs = FileAttributes::empty();
    if replaced.as_ref().and_then(mode_bits).is_some() {
        attrs.permissions = Some(PRIVATE_MODE);
    }
    let remote = sftp
        .open_with_flags_and_attributes(temp.clone(), flags, attrs)
        .await
        .map_err(|e| format!("open remote temp {temp}: {e}"))?;
    let replaces = replaced.as_ref().map(|before| (target.as_str(), before));
    if let Err(e) = write_upload(sftp, &mut local, remote, &temp, replaces, job).await {
        discard(sftp, &temp).await;
        return Err(e);
    }
    match replaced {
        Some(_) => replace_file(sftp, &temp, &target).await,
        None => place_new_file(sftp, &temp, &target).await,
    }
}

/// The mode an upload is written under when it is to replace a file: whatever
/// that file allows, nobody but this login reads the upload before it is done.
const PRIVATE_MODE: u32 = 0o600;

/// Links followed one after another before they count as a circle: what the
/// kernel allows.
const MAX_LINK_HOPS: usize = 40;

/// A server answers for both alike.
const NOWHERE: &str = "leads nowhere (what it points to is missing, or it points back to itself)";

fn is_missing(e: &SftpError) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile)
}

fn mode_bits(attrs: &FileAttributes) -> Option<u32> {
    attrs.permissions.map(|mode| mode & 0o7777)
}

/// The type part of a mode. Zero when the server does not say.
fn type_bits(attrs: &FileAttributes) -> u32 {
    attrs.permissions.unwrap_or(0) & 0o170000
}

/// A regular file, or something the server gives no type for.
fn is_plain_file(attrs: &FileAttributes) -> bool {
    matches!(type_bits(attrs), 0 | 0o100000)
}

/// Where the link at `link` points, given the text it holds.
fn link_destination(link: &str, text: &str) -> String {
    match link.rfind('/') {
        Some(slash) if !text.starts_with('/') => format!("{}/{text}", &link[..slash]),
        _ => text.to_string(),
    }
}

/// The path an upload to `rpath` has to land on, and the file there now, if
/// there is one. Through a link that is the file it leads to, since a rename
/// onto the link itself would put the upload in the link's place.
async fn upload_target(
    sftp: &SftpSession,
    rpath: &str,
) -> Result<(String, Option<FileAttributes>), String> {
    let mut path = rpath.to_string();
    let mut attrs = match sftp.symlink_metadata(path.clone()).await {
        Ok(attrs) => attrs,
        Err(e) if is_missing(&e) => return Ok((path, None)),
        Err(e) => return Err(format!("look at {rpath}: {e}")),
    };
    if attrs.is_symlink() {
        // The server is asked to follow it first, and its refusal stands: the
        // kernel may not follow a link someone else left in a shared
        // directory, and reading the link's text below would step around that.
        sftp.metadata(path.clone()).await.map_err(|e| {
            let why = match is_missing(&e) {
                true => NOWHERE.to_string(),
                false => format!("cannot be followed ({e})"),
            };
            format!("{rpath} is a link that {why}, and was left as it is")
        })?;
        let mut hops = 0;
        while attrs.is_symlink() {
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return Err(format!(
                    "{rpath} is a link that {NOWHERE}, and was left as it is"
                ));
            }
            let text = sftp
                .read_link(path.clone())
                .await
                .map_err(|e| format!("read the link {path}: {e}"))?;
            path = link_destination(&path, &text);
            attrs = sftp
                .symlink_metadata(path.clone())
                .await
                .map_err(|e| format!("{rpath} is a link to {path}: {e}"))?;
        }
    }
    let there = match path == rpath {
        true => path.clone(),
        false => format!("{path}, which {rpath} links to,"),
    };
    if attrs.file_type().is_dir() {
        return Err(format!(
            "{there} is a folder on the server, and a file cannot replace it"
        ));
    }
    if !is_plain_file(&attrs) {
        return Err(format!(
            "{there} is not a regular file on the server, and was left as it is"
        ));
    }
    Ok((path, Some(attrs)))
}

/// Copies `local` into the open temporary file, makes it match the one at the
/// path in `replaces`, and closes it.
async fn write_upload(
    sftp: &SftpSession,
    local: &mut tokio::fs::File,
    mut remote: RemoteFile,
    temp: &str,
    replaces: Option<(&str, &FileAttributes)>,
    job: &Job,
) -> Result<(), String> {
    if let Some(mode) = replaces.and_then(|(_, before)| mode_bits(before)) {
        keep_private(sftp, &remote, temp, mode).await?;
    }
    let mut buf = vec![0u8; CHUNK];
    loop {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        let n = local.read(&mut buf).await.map_err(|e| format!("{e}"))?;
        if n == 0 {
            break;
        }
        remote
            .write_all(&buf[..n])
            .await
            .map_err(|e| format!("write remote: {e}"))?;
        job.add_bytes(n as u64);
    }
    remote
        .flush()
        .await
        .map_err(|e| format!("write remote: {e}"))?;
    if let Some((target, before)) = replaces {
        match_replaced(sftp, &remote, target, before).await?;
    }
    remote
        .shutdown()
        .await
        .map_err(|e| format!("write remote: {e}"))
}

/// Refuses to go on when the temporary file is open to others in a way the one
/// it is to replace is not. [`PRIVATE_MODE`] went out with the open, but a
/// server is free to ignore that.
async fn keep_private(
    sftp: &SftpSession,
    remote: &RemoteFile,
    temp: &str,
    replaced_mode: u32,
) -> Result<(), String> {
    let too_open = |attrs: Result<FileAttributes, SftpError>| match attrs {
        Ok(attrs) => Ok(mode_bits(&attrs).is_some_and(|mode| mode & 0o077 & !replaced_mode != 0)),
        Err(e) => Err(format!("check the remote temp: {e}")),
    };
    if !too_open(remote.metadata().await)? {
        return Ok(());
    }
    let mut attrs = FileAttributes::empty();
    attrs.permissions = Some(PRIVATE_MODE);
    let _ = remote.set_metadata(attrs).await;
    if !too_open(remote.metadata().await)? {
        return Ok(());
    }
    // OpenSSH on Windows says the same of every open file. Asked by path, as
    // the file to be replaced was, it says what others may do.
    match too_open(sftp.symlink_metadata(temp.to_string()).await)? {
        true => Err(
            "the server gives others access to the upload that they do not have to the file it \
             replaces, which was left as it is"
                .to_string(),
        ),
        false => Ok(()),
    }
}

/// Gives the finished upload the owner, group and mode of the file it is to
/// replace. Only the mode has to succeed: giving a file away takes root.
///
/// All of it on the open file. Its path may by now lead somewhere else, if
/// others can write to the folder, and root would give that file away.
async fn match_replaced(
    sftp: &SftpSession,
    upload: &RemoteFile,
    target: &str,
    before: &FileAttributes,
) -> Result<(), String> {
    // Looked at again: a long upload leaves time for a chmod, and the later
    // mode is the one to keep.
    let now = match sftp.symlink_metadata(target.to_string()).await {
        Ok(now) if is_plain_file(&now) => now,
        Ok(_) => {
            return Err(format!(
                "{target} is no longer a regular file, and was left as it is"
            ));
        }
        Err(e) if is_missing(&e) => before.clone(),
        Err(e) => return Err(format!("look at {target}: {e}")),
    };
    let Some(mode) = mode_bits(&now) else {
        return Ok(());
    };
    let own = upload
        .metadata()
        .await
        .map_err(|e| format!("check the remote temp: {e}"))?;
    let mut same_uid = own.uid == now.uid;
    let mut same_gid = own.gid == now.gid;
    if !(same_uid && same_gid) {
        if set_owner(upload, now.uid, now.gid).await {
            (same_uid, same_gid) = (true, true);
        } else if !same_uid && !same_gid {
            // The two go in one request, and a member of the group may still
            // set that half.
            same_gid = set_owner(upload, own.uid, now.gid).await;
        }
    }
    // Last, since a change of owner clears the setuid and setgid bits.
    let was = mode;
    let mode = mode_for(was, same_uid, same_gid);
    if mode != was {
        log::warn!(
            "sftp upload: {target} goes from mode {was:o} to {mode:o}, as its owner or group \
             could not be given back"
        );
    }
    let mut attrs = FileAttributes::empty();
    attrs.permissions = Some(mode);
    if let Err(e) = upload.set_metadata(attrs).await {
        // No loss where the server has no modes to set and reports one for
        // every file.
        let has = upload.metadata().await;
        if has.ok().as_ref().and_then(mode_bits) != Some(mode) {
            return Err(format!(
                "could not give the upload the permissions of {target}, which was left as it is: {e}"
            ));
        }
    }
    Ok(())
}

async fn set_owner(upload: &RemoteFile, uid: Option<u32>, gid: Option<u32>) -> bool {
    let mut attrs = FileAttributes::empty();
    attrs.uid = uid;
    attrs.gid = gid;
    upload.set_metadata(attrs).await.is_ok()
}

/// What is left of `mode` on a file that did not get its owner or group back.
/// Setuid and setgid would hand out another identity than they did. And in
/// another group, both that group's members and the old one's are people the
/// file treated as something else before, so each gets only what the group and
/// everyone else had in common.
fn mode_for(mode: u32, same_uid: bool, same_gid: bool) -> u32 {
    let mut mode = mode;
    if !same_uid {
        mode &= !0o4000;
    }
    if !same_gid {
        let shared = (mode >> 3) & mode & 0o7;
        mode = (mode & !0o2077) | (shared << 3) | shared;
    }
    mode
}

/// Removes an upload nothing is to come of.
async fn discard(sftp: &SftpSession, temp: &str) {
    if let Err(e @ SftpError::Status(_)) = sftp.remove_file(temp.to_string()).await
        && !is_missing(&e)
        && let Ok(there) = sftp.symlink_metadata(temp.to_string()).await
        && there.file_type().is_file()
    {
        // Windows does not delete a read-only file, which it has become if
        // the one it was to replace is. The upload is closed by now, so this
        // goes by its path, and not through a link put there since.
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(PRIVATE_MODE);
        if sftp.set_metadata(temp.to_string(), attrs).await.is_ok() {
            let _ = sftp.remove_file(temp.to_string()).await;
        }
    }
}

/// Puts an upload where there was no file when it began. One that has turned
/// up since is somebody else's, and stays.
async fn place_new_file(sftp: &SftpSession, temp: &str, target: &str) -> Result<(), String> {
    let Err(e) = sftp.rename(temp.to_string(), target.to_string()).await else {
        return Ok(());
    };
    discard(sftp, temp).await;
    Err(match sftp.symlink_metadata(target.to_string()).await {
        Ok(_) => format!("{target} appeared during the upload, and was left as it is"),
        Err(_) => format!("rename failed: {e}"),
    })
}

/// Puts an upload in place of the file at `target`, which stays as it is when
/// this fails, except as [`replace_by_deleting`] says.
async fn replace_file(sftp: &Sftp, temp: &str, target: &str) -> Result<(), String> {
    match sftp.posix_rename(temp, target).await {
        Some(Ok(())) => Ok(()),
        // Declared, and then not there after all.
        Some(Err(SftpError::Status(s))) if s.status_code == StatusCode::OpUnsupported => {
            replace_by_deleting(sftp, temp, target).await
        }
        Some(Err(e)) => {
            discard(sftp, temp).await;
            Err(format!("rename failed: {e}"))
        }
        None => replace_by_deleting(sftp, temp, target).await,
    }
}

/// [`replace_file`] on a server whose only rename gives way to a file that is
/// there, which then has to be deleted first. From that moment the upload may
/// be the only copy, so whatever goes wrong after it, the upload is kept and
/// the error says where.
async fn replace_by_deleting(sftp: &SftpSession, temp: &str, target: &str) -> Result<(), String> {
    let rename = async |from: &str, to: &str| sftp.rename(from.to_string(), to.to_string()).await;
    let Err(refused) = rename(temp, target).await else {
        return Ok(());
    };
    // The status does not say why: a full disk and a file in the way are both
    // a plain failure. The file is in the way if it is there and the same
    // rename to a name nobody has works.
    let upload = upload_temp_name(target);
    let in_the_way = rename(temp, &upload).await.is_ok()
        && matches!(
            sftp.symlink_metadata(target.to_string()).await,
            Ok(attrs) if is_plain_file(&attrs)
        );
    if !in_the_way {
        discard(sftp, temp).await;
        discard(sftp, &upload).await;
        return Err(format!("rename failed: {refused}"));
    }
    let mut at = upload.clone();
    let lost = match sftp.remove_file(target.to_string()).await {
        Ok(()) => match rename(&upload, target).await {
            Ok(()) => return Ok(()),
            Err(e @ SftpError::Status(_)) => format!(
                "{target} was deleted to make room for the upload, which then could not be \
                 renamed into place ({e})"
            ),
            Err(e) => {
                at = format!("{target} or as {upload}");
                format!(
                    "{target} was deleted to make room for the upload, and the server did not \
                     say whether it renamed that into place ({e})"
                )
            }
        },
        Err(e @ SftpError::Status(_)) => {
            discard(sftp, &upload).await;
            return Err(format!("{target} could not be replaced: {e}"));
        }
        Err(e) => format!(
            "the server did not say whether it deleted {target} to make room for the upload ({e})"
        ),
    };
    let error = format!("{lost}. The uploaded file is on the server as {at}");
    log::error!("sftp upload: {error}");
    Err(error)
}

async fn remote_size(
    sftp: &SftpSession,
    root: &str,
    recursive: bool,
    job: &Job,
) -> Result<u64, String> {
    let mut total = 0u64;
    let root_attrs = match sftp.metadata(root.to_string()).await {
        Ok(a) => a,
        Err(_) => return Ok(0),
    };
    let mut stack = vec![(root.to_string(), root_attrs)];
    while let Some((path, attrs)) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        if attrs.is_dir() {
            if !recursive {
                continue;
            }
            if let Ok(read_dir) = sftp.read_dir(path.clone()).await {
                for entry in read_dir {
                    let name = entry.file_name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    if !safe_local_name(&name) {
                        continue;
                    }
                    let cattrs = entry.metadata();
                    if cattrs.is_symlink() {
                        continue;
                    }
                    stack.push((remote_join(&path, &name), cattrs));
                }
            }
        } else {
            total = total.saturating_add(attrs.size.unwrap_or(0));
        }
    }
    Ok(total)
}

async fn local_size(root: &Path, recursive: bool, job: &Job) -> Result<u64, String> {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if job.is_cancelled() {
            return Err(cancelled());
        }
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            if !recursive {
                continue;
            }
            if let Ok(mut rd) = tokio::fs::read_dir(&path).await {
                while let Ok(Some(child)) = rd.next_entry().await {
                    match child.file_type().await {
                        Ok(t) if t.is_symlink() => continue,
                        Ok(_) => stack.push(child.path()),
                        Err(_) => continue,
                    }
                }
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

#[cfg(unix)]
fn preserve_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        let bits = mode & 0o777;
        if bits != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits));
        }
    }
}

#[cfg(not(unix))]
fn preserve_mode(_path: &Path, _mode: Option<u32>) {}

#[cfg(test)]
mod upload_tests;

#[cfg(test)]
mod tests {
    use super::super::test_support::{FakeSshd, Subsystem};
    use super::*;

    /// Opens SFTP on a server that answers as `subsystem` says, giving up
    /// well inside the library's own 10s request timeout so a test that
    /// waits that long fails instead of passing on the old message.
    async fn start_sftp(subsystem: Subsystem) -> Result<Arc<Sftp>, String> {
        let sshd = FakeSshd::with_subsystem(subsystem).await;
        tokio::time::timeout(Duration::from_secs(5), open_sftp(&sshd.conn))
            .await
            .unwrap_or_else(|_| Err("still waiting after 5s".into()))
    }

    #[tokio::test]
    async fn a_server_that_speaks_sftp_opens_a_session() {
        if let Err(e) = start_sftp(Subsystem::Sftp).await {
            panic!("a working SFTP server must open: {e}");
        }
    }

    /// #1126: sshd with no `Subsystem sftp` line answers the request with
    /// CHANNEL_FAILURE. That answer used to go unread, so the Files panel sat
    /// out the init timeout and then said only "Timeout".
    #[tokio::test]
    async fn a_refused_sftp_subsystem_is_reported_as_refused() {
        let err = start_sftp(Subsystem::Refused).await.err().expect("refused");
        assert!(err.contains("Subsystem sftp"), "{err}");
    }

    #[tokio::test]
    async fn an_sftp_server_that_exits_unanswered_is_reported_as_such() {
        let err = start_sftp(Subsystem::Exits).await.err().expect("exited");
        assert!(err.contains("sftp-server"), "{err}");
    }

    /// A startup file that prints on a non-interactive login puts its text
    /// where the SFTP version reply belongs; read as a packet length it asks
    /// for gigabytes that never come.
    #[tokio::test]
    async fn text_ahead_of_sftp_is_reported_with_the_text() {
        let err = start_sftp(Subsystem::Prints(b"Welcome to the box\r\n"))
            .await
            .err()
            .expect("garbled");
        assert!(err.contains("Welcome to the box"), "{err}");
    }

    #[test]
    fn remote_join_handles_root_and_nested_and_slashes() {
        assert_eq!(remote_join("/", "file"), "/file");
        assert_eq!(remote_join("", "file"), "/file");
        assert_eq!(remote_join("/home/deploy", "src"), "/home/deploy/src");
        assert_eq!(remote_join("/home/deploy/", "/src"), "/home/deploy/src");
        assert_eq!(remote_join("/家", "文件"), "/家/文件");
    }

    #[test]
    fn remote_parent_walks_up_and_stops_at_root() {
        assert_eq!(remote_parent("/home/deploy/src"), "/home/deploy");
        assert_eq!(remote_parent("/home"), "/");
        assert_eq!(remote_parent("/"), "/");
        assert_eq!(remote_parent(""), "/");
        assert_eq!(remote_parent("/a/b/"), "/a");
        assert_eq!(remote_parent("/项目/子"), "/项目");
    }

    #[test]
    fn remote_basename_extracts_final_component() {
        assert_eq!(remote_basename("/a/b/c"), "c");
        assert_eq!(remote_basename("/a/b/"), "b");
        assert_eq!(remote_basename("/"), "/");
        assert_eq!(remote_basename("/项目/子"), "子");
    }

    #[test]
    fn upload_temp_name_is_distinct_and_marked() {
        let a = upload_temp_name("/dir/file.txt");
        let b = upload_temp_name("/dir/file.txt");
        assert!(a.starts_with("/dir/file.txt.tty7-upload-"));
        assert!(b.starts_with("/dir/file.txt.tty7-upload-"));
        assert_ne!(a, b);
    }

    #[test]
    fn safe_local_name_rejects_traversal_and_accepts_plain_names() {
        assert!(!safe_local_name(""));
        assert!(!safe_local_name("."));
        assert!(!safe_local_name(".."));
        assert!(!safe_local_name("a/b"));
        assert!(!safe_local_name("/abs"));
        assert!(!safe_local_name("../../.ssh/authorized_keys"));
        assert!(!safe_local_name("a\\b"));
        assert!(safe_local_name("file.txt"));
        assert!(safe_local_name("项目"));
        assert!(safe_local_name("a.tar.gz"));
        assert!(safe_local_name(".hidden"));
    }

    #[test]
    fn download_temp_path_is_sibling_and_distinct() {
        let target = Path::new("/dest/dir/file.bin");
        let a = download_temp_path(target);
        let b = download_temp_path(target);
        assert_eq!(a.parent(), target.parent());
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("file.bin.tty7-download-")
        );
        assert_ne!(a, b);
    }

    #[test]
    fn is_transport_failure_distinguishes_channel_from_logical_errors() {
        assert!(is_transport_failure("I/O: broken pipe"));
        assert!(is_transport_failure("rename failed: I/O: connection reset"));
        assert!(is_transport_failure("Unexpected EOF on stream"));
        assert!(is_transport_failure("Timeout"));
        assert!(is_transport_failure("SendError: channel closed"));
        assert!(!is_transport_failure("3: Permission denied"));
        assert!(!is_transport_failure("2: No such file or directory"));
        assert!(!is_transport_failure(
            "remote path is a directory (enable recursive)"
        ));
    }

    #[test]
    fn classify_prefers_symlink_over_regular_bit() {
        let mut link = FileAttributes::empty();
        link.permissions = Some(0o120777);
        assert_eq!(classify(&link), SftpEntryKind::Symlink);

        let mut dir = FileAttributes::empty();
        dir.permissions = Some(0o040755);
        assert_eq!(classify(&dir), SftpEntryKind::Dir);

        let mut file = FileAttributes::empty();
        file.permissions = Some(0o100644);
        assert_eq!(classify(&file), SftpEntryKind::File);

        assert_eq!(classify(&FileAttributes::empty()), SftpEntryKind::File);
    }

    #[test]
    fn entry_from_attrs_maps_fields() {
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(4096);
        attrs.mtime = Some(1_700_000_000);
        attrs.permissions = Some(0o100644);
        let e = entry_from_attrs("readme", &attrs);
        assert_eq!(e.name, "readme");
        assert_eq!(e.kind, SftpEntryKind::File);
        assert_eq!(e.size, 4096);
        assert_eq!(e.mtime, 1_700_000_000);
        assert_eq!(e.permissions, 0o100644);
        assert!(!e.target_is_dir);
    }

    #[test]
    fn job_progress_transitions_are_monotonic_and_latch() {
        let mut p = JobProgress::new();
        assert_eq!(p.state, SftpJobState::Running);

        p.set_total(1000);
        p.set_current("a.bin");
        p.add_bytes(400);
        p.add_bytes(200);
        assert_eq!(p.bytes_total, 1000);
        assert_eq!(p.bytes_done, 600);
        assert_eq!(p.current, "a.bin");

        p.finish();
        assert_eq!(p.state, SftpJobState::Done);

        p.add_bytes(999);
        p.fail("late error");
        p.cancel();
        assert_eq!(p.state, SftpJobState::Done);
        assert_eq!(p.bytes_done, 600);
        assert_eq!(p.error, None);
    }

    #[test]
    fn job_progress_cancel_and_fail_paths_latch() {
        let mut c = JobProgress::new();
        c.cancel();
        assert_eq!(c.state, SftpJobState::Cancelled);
        c.finish();
        assert_eq!(c.state, SftpJobState::Cancelled);

        let mut f = JobProgress::new();
        f.fail("boom");
        assert_eq!(f.state, SftpJobState::Error);
        assert_eq!(f.error.as_deref(), Some("boom"));
        f.finish();
        assert_eq!(f.state, SftpJobState::Error);
    }

    #[test]
    fn job_snapshot_reflects_progress() {
        let job = Job {
            id: 7,
            pane_id: 3,
            kind: SftpTransferKind::Download,
            local: "/l".into(),
            remote: "/r".into(),
            cancel: AtomicBool::new(false),
            progress: Mutex::new(JobProgress::new()),
            done_at: Mutex::new(None),
        };
        job.set_total(500);
        job.set_current("f");
        job.add_bytes(120);
        let snap = job.snapshot();
        assert_eq!(snap.job_id, 7);
        assert_eq!(snap.pane_id, 3);
        assert_eq!(snap.kind, SftpTransferKind::Download);
        assert_eq!(snap.state, SftpJobState::Running);
        assert_eq!(snap.bytes_total, 500);
        assert_eq!(snap.bytes_done, 120);
        assert_eq!(snap.current, "f");

        job.finish();
        assert_eq!(job.snapshot().state, SftpJobState::Done);
        assert!(!job.is_expired(), "just-finished job is not yet expired");
    }
}
