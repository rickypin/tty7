//! Servers that stop answering and connections that drop, at every step of
//! what this module asks of them.
//!
//! Most of it over a stream in memory and under a clock that jumps ahead
//! whenever there is nothing to do, so that the times are the ones the app
//! uses, and cost none.

use tokio::io::DuplexStream;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};

use super::super::test_files::{Answer, ME, RemoteFiles};
use super::super::test_support::{FakeSshd, Subsystem};
use super::remote::WRITE;
use super::*;

const USUAL: Patience = Patience::USUAL;

/// More than any answer is waited for.
const FOR_GOOD: Duration = Duration::from_secs(24 * 3600);

/// What the clock may be past a limit when what the limit ends is over.
const SLACK: Duration = Duration::from_secs(1);

/// The connection to a server, as far as it can be cut or slow.
#[derive(Clone, Default)]
struct Link {
    cut: Arc<Notify>,
    /// What a KiB takes in either direction.
    pace: Duration,
}

impl Link {
    fn cut(&self) {
        self.cut.notify_one();
    }

    /// A stream to the program serving `files`.
    fn to(&self, files: &RemoteFiles) -> DuplexStream {
        let (near, mine) = tokio::io::duplex(4096);
        let (theirs, far) = tokio::io::duplex(4096);
        let files = files.clone();
        let link = self.clone();
        tokio::spawn(async move {
            russh_sftp::server::run(far, files).await;
            let ((near_in, near_out), (far_in, far_out)) =
                (tokio::io::split(mine), tokio::io::split(theirs));
            tokio::select! {
                () = async { tokio::join!(
                    pass(near_in, far_out, link.pace),
                    pass(far_in, near_out, link.pace),
                ); } => {}
                () = link.cut.notified() => {}
            }
        });
        near
    }
}

async fn pass(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, pace: Duration) {
    let mut buf = [0u8; 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        if !pace.is_zero() {
            sleep(pace).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
}

async fn session_over(link: &Link, files: &RemoteFiles) -> Arc<Sftp> {
    speak_sftp(link.to(files)).await.expect("it speaks SFTP")
}

fn no_other() -> AnotherSession {
    Box::new(|| Box::pin(async { None }))
}

/// Sessions with another program that serves the same files and answers.
fn others_on(files: &RemoteFiles) -> AnotherSession {
    let files = files.another_server();
    Box::new(move || {
        let files = files.clone();
        Box::pin(async move { Some(session_over(&Link::default(), &files).await) })
    })
}

/// How the server fails to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// It hangs with the request before it, and may yet do it.
    Hangs,
    /// It does what it is asked, and that is the last of it.
    HangsAfter,
    /// The connection drops as the request comes in.
    Drops,
    /// The connection drops with the request carried out and not answered.
    DropsAfter,
}

impl Fault {
    const ALL: [Fault; 4] = [Self::Hangs, Self::HangsAfter, Self::Drops, Self::DropsAfter];

    /// How long whoever waits for the server may take to notice.
    fn noticed_in(self, patience: Duration) -> Duration {
        SLACK
            + match self {
                Self::Hangs | Self::HangsAfter => patience,
                Self::Drops | Self::DropsAfter => Duration::ZERO,
            }
    }

    /// Strikes with the `nth` request from here on.
    fn strike(self, files: &RemoteFiles, link: &Link, nth: usize) -> Struck {
        let notify = Arc::new(Notify::new());
        let (wake, told) = tokio::sync::oneshot::channel();
        let (tell, link, mut told) = (Arc::clone(&notify), link.clone(), Some(told));
        let mut seen = 0;
        files.on_request(move |_, _| {
            seen += 1;
            if seen <= nth {
                return None;
            }
            tell.notify_one();
            if let Self::Drops | Self::DropsAfter = self {
                link.cut();
            }
            Some(match (self, told.take()) {
                (Self::Hangs, Some(told)) => Answer::Until(told),
                (Self::Hangs | Self::Drops, _) => Answer::Silence,
                (Self::HangsAfter | Self::DropsAfter, _) => Answer::Late(FOR_GOOD),
            })
        });
        Struck { notify, wake }
    }
}

/// Holds back the answer to the `nth` request `which` applies to, and all
/// after it, until the test sends word. The other end says when it came in.
fn hold_back(
    files: &RemoteFiles,
    nth: usize,
    mut which: impl FnMut(&str) -> bool + Send + 'static,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (tell, held) = tokio::sync::oneshot::channel();
    let (wake, told) = tokio::sync::oneshot::channel();
    let mut once = Some((tell, told));
    let mut seen = 0;
    files.on_request(move |request, _| {
        seen += usize::from(which(request));
        let (tell, told) = once.take_if(|_| seen > nth)?;
        let _ = tell.send(());
        Some(Answer::Until(told))
    });
    (held, wake)
}

struct Struck {
    notify: Arc<Notify>,
    /// Lets a server that [`Fault::Hangs`] go on where it was.
    wake: tokio::sync::oneshot::Sender<()>,
}

impl Struck {
    async fn notified(&self) {
        self.notify.notified().await;
    }
}

fn spec(kind: SftpTransferKind, local: &Path, remote: &str) -> SftpTransferSpec {
    SftpTransferSpec {
        pane_id: 1,
        kind,
        local: local.to_path_buf(),
        remote: remote.to_string(),
        recursive: true,
        keep_existing: false,
    }
}

/// A transfer in the background, with the job to watch it by.
fn begin(
    sftp: Arc<Sftp>,
    another: AnotherSession,
    spec: SftpTransferSpec,
) -> (Arc<Job>, tokio::task::JoinHandle<()>) {
    begin_within(USUAL, sftp, another, spec)
}

fn begin_within(
    patience: Patience,
    sftp: Arc<Sftp>,
    another: AnotherSession,
    spec: SftpTransferSpec,
) -> (Arc<Job>, tokio::task::JoinHandle<()>) {
    let job = Arc::new(Job::new(1, &spec));
    let transfer = Transfer {
        sftp,
        job: Arc::clone(&job),
        patience,
        another,
    };
    (job, tokio::spawn(run_transfer(transfer, spec)))
}

/// What an upload leaves in `/srv` has to agree with what is said of it.
fn assert_honest(files: &RemoteFiles, end: &SftpJobProgress, before: Option<&str>, case: &str) {
    let said = end.error.clone().unwrap_or_default();
    let case = format!(
        "{case}: {:?} {said:?}, on the server: {:?}",
        end.state,
        files.names()
    );
    for left in files.names() {
        if left != "/srv/f" {
            assert!(said.contains(&left), "something left unsaid: {case}");
        }
    }
    match files.at("/srv/f").map(|file| file.data) {
        Some(data) if data == b"new" => {
            assert_ne!(end.state, SftpJobState::Cancelled, "{case}");
            for claim in ["failed", "was not put", "left as it is"] {
                assert!(!said.contains(claim), "{case}");
            }
        }
        Some(data) => {
            let before = before.unwrap_or_else(|| panic!("half a file: {case}"));
            assert_eq!(data, before.as_bytes(), "{case}");
            assert!(!said.contains("most likely it did"), "{case}");
        }
        // Deleted to make room, with the upload still there and named above.
        None if before.is_some() => assert_eq!(files.names().len(), 1, "{case}"),
        None => {}
    }
}

/// Every step of an upload without its answer, in each of the ways one is put
/// in place, with and without another session to clean up over, and with and
/// without somebody to cancel it.
#[tokio::test(start_paused = true)]
async fn whichever_answer_an_upload_misses_it_ends_and_says_what_it_left() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    let mut cut_short = 0;
    for (posix_rename, before) in [(true, Some("old")), (false, Some("old")), (true, None)] {
        for fault in Fault::ALL {
            for (other, cancel) in [(true, false), (false, false), (true, true), (false, true)] {
                for nth in 0.. {
                    let case = format!(
                        "posix rename {posix_rename}, before {before:?}, {fault:?} at request \
                         {nth}, another session {other}, cancel {cancel}"
                    );
                    let files = RemoteFiles::new();
                    files.tree().posix_rename = posix_rename;
                    if let Some(before) = before {
                        files.file("/srv/f", 0o640, ME, before);
                    }
                    let link = Link::default();
                    let sftp = session_over(&link, &files).await;
                    let struck = fault.strike(&files, &link, nth);
                    let another = match other {
                        true => others_on(&files),
                        false => no_other(),
                    };
                    let mut upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
                    upload.keep_existing = before.is_none();
                    let started = Instant::now();
                    let (job, task) = begin(sftp, another, upload);
                    let mut shown = None;
                    if cancel {
                        let _ = timeout(SLACK, struck.notified()).await;
                        sleep(SLACK / 2).await;
                        job.cancel();
                        let requests = files.tree().requests.join(" ");
                        if requests.contains("rename ") {
                            sleep(LAST_STEP).await;
                        }
                        sleep(Duration::from_millis(1)).await;
                        let now = job.snapshot().state;
                        assert_ne!(now, SftpJobState::Running, "after a cancel: {case}");
                        shown = Some(now);
                    }
                    let limit = fault.noticed_in(USUAL.transfer) + 2 * SLACK;
                    // A cancelled one asks for the clean-up on its own time.
                    let limit = limit + if cancel { USUAL.answer } else { Duration::ZERO };
                    let over = timeout(limit, task).await;
                    over.unwrap_or_else(|_| panic!("still going: {case}"))
                        .unwrap();
                    let end = job.snapshot();
                    assert!(started.elapsed() <= limit, "{case}");
                    if let Some(shown) = shown {
                        assert_eq!(end.state, shown, "changed its mind: {case}");
                    }
                    if end.state == SftpJobState::Done {
                        assert_eq!(files.text("/srv/f"), "new", "{case}");
                        break;
                    }
                    cut_short += 1;
                    assert_honest(&files, &end, before, &case);
                    if fault == Fault::Hangs {
                        // Whatever it was asked before, it now does.
                        struck.wake.send(()).expect("the server is there still");
                        sleep(SLACK).await;
                        assert_honest(&files, &end, before, &format!("{case}, woken up"));
                    }
                }
            }
        }
    }
    assert!(cut_short > 200, "only {cut_short} uploads were cut short");
}

/// Not only `posix-rename` can have taken the place of the file there: some
/// servers replace with their only rename, and somebody may have deleted it.
#[tokio::test(start_paused = true)]
async fn a_plain_rename_without_an_answer_may_have_worked_over_a_file_too() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o644, ME, "old");
    let sftp = session_over(&Link::default(), &files).await;
    files.on_request(|request, tree| {
        request.starts_with("rename ").then(|| {
            tree.unlink("/srv/f");
            Answer::Late(FOR_GOOD)
        })
    });
    let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
    let (job, task) = begin(sftp, others_on(&files), upload);
    task.await.unwrap();
    assert_eq!(files.text("/srv/f"), "new");
    let said = job.snapshot().error.unwrap();
    assert!(said.contains("most likely it did"), "{said}");
}

/// The one of the report: well into the contents, with nothing but the
/// answers to writes to wait for.
#[tokio::test(start_paused = true)]
async fn an_upload_ends_when_writes_are_no_longer_answered() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, vec![b'x'; 8 << 20]).unwrap();
    for (fault, why) in [
        (Fault::Hangs, "has not answered for 30s"),
        (Fault::Drops, "connection was lost"),
    ] {
        let files = RemoteFiles::new();
        files.file("/srv/f", 0o644, ME, "old");
        let link = Link::default();
        let sftp = session_over(&link, &files).await;
        let struck = fault.strike(&files, &link, 20);
        let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
        let (job, task) = begin(sftp, others_on(&files), upload);
        struck.notified().await;
        let since = Instant::now();
        task.await.unwrap();
        assert!(since.elapsed() <= fault.noticed_in(USUAL.transfer));
        let end = job.snapshot();
        assert_eq!(end.state, SftpJobState::Error);
        let said = end.error.unwrap();
        assert!(said.contains(why), "{said}");
        assert!(!said.contains("may still be"), "{said}");
        assert_eq!(files.names(), ["/srv/f"]);
        assert_eq!(files.text("/srv/f"), "old");
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_transfer_that_keeps_moving_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (local, back) = (dir.path().join("f"), dir.path().join("back"));
    let contents: Vec<u8> = (0..WRITE * 10).map(|n| (n / 7) as u8).collect();
    std::fs::write(&local, &contents).unwrap();
    let files = RemoteFiles::new();
    let link = Link {
        // One write in 25 seconds, and one read in more than three minutes.
        pace: Duration::from_millis(800),
        ..Link::default()
    };
    let sftp = session_over(&link, &files).await;
    for spec in [
        spec(SftpTransferKind::Upload, &local, "/srv/f"),
        spec(SftpTransferKind::Download, &back, "/srv/f"),
    ] {
        let started = Instant::now();
        let (job, task) = begin(Arc::clone(&sftp), no_other(), spec);
        task.await.unwrap();
        let end = job.snapshot();
        assert_eq!((end.state, end.error), (SftpJobState::Done, None));
        assert!(started.elapsed() > 5 * USUAL.transfer);
    }
    assert_eq!(files.at("/srv/f").unwrap().data, contents);
    assert_eq!(std::fs::read(&back).unwrap(), contents);
}

/// With a folder in it, and nothing half done left on this side.
#[tokio::test(start_paused = true)]
async fn whichever_answer_a_download_misses_it_ends() {
    for fault in Fault::ALL {
        for cancel in [false, true] {
            for nth in 0.. {
                let case = format!("{fault:?} at request {nth}, cancel {cancel}");
                let files = RemoteFiles::new();
                files.dir("/srv/d");
                files.file("/srv/d/a", 0o644, ME, "whole");
                files.file("/srv/d/b", 0o644, ME, "whole");
                let dir = tempfile::tempdir().unwrap();
                let link = Link::default();
                let sftp = session_over(&link, &files).await;
                let struck = fault.strike(&files, &link, nth);
                let to = dir.path().join("d");
                let download = spec(SftpTransferKind::Download, &to, "/srv/d");
                let (job, task) = begin(sftp, no_other(), download);
                let limit = fault.noticed_in(USUAL.transfer);
                if cancel {
                    let _ = timeout(SLACK, struck.notified()).await;
                    job.cancel();
                    sleep(Duration::from_millis(1)).await;
                    let now = job.snapshot().state;
                    assert_ne!(now, SftpJobState::Running, "after a cancel: {case}");
                }
                let over = timeout(limit, task).await;
                over.unwrap_or_else(|_| panic!("still going: {case}"))
                    .unwrap();
                for file in std::fs::read_dir(&to).into_iter().flatten() {
                    let file = file.unwrap().path();
                    assert_eq!(std::fs::read(&file).unwrap(), b"whole", "{case}: {file:?}");
                    assert!(
                        !file.to_string_lossy().contains(".tty7-download-"),
                        "{case}"
                    );
                }
                match job.snapshot().state {
                    SftpJobState::Done => {
                        for name in ["a", "b"] {
                            assert!(to.join(name).exists(), "{name} is missing: {case}");
                        }
                        // Both read to the end, there is only a file to close.
                        match files.tree().requests.get(nth) {
                            Some(missed) => assert!(missed.starts_with("close "), "{case}"),
                            None => break,
                        }
                    }
                    SftpJobState::Cancelled if cancel => {}
                    // The connection may be lost, and seen to be, first.
                    SftpJobState::Error => {
                        assert!(
                            !cancel || fault.noticed_in(Duration::ZERO) == SLACK,
                            "{case}"
                        )
                    }
                    other => panic!("{other:?}: {case}"),
                }
            }
        }
    }
}

/// One of each thing the panel, the editor and the installer ask for.
fn one_of_each() -> Vec<SftpOp> {
    let path = || "/srv/f".to_string();
    vec![
        SftpOp::Stat { path: path() },
        SftpOp::Mkdir {
            path: "/srv/new".into(),
        },
        SftpOp::CreateFile {
            path: "/srv/new".into(),
        },
        SftpOp::RemoveFile { path: path() },
        SftpOp::RemoveDir {
            path: "/srv/d".into(),
        },
        SftpOp::Rename {
            from: path(),
            to: "/srv/new".into(),
        },
        SftpOp::Chmod {
            path: path(),
            mode: 0o600,
        },
        SftpOp::Readlink {
            path: "/srv/link".into(),
        },
        SftpOp::Realpath { path: path() },
        SftpOp::ReadFile {
            path: path(),
            max_bytes: 1024,
        },
        SftpOp::WriteFile {
            path: path(),
            bytes: b"new".to_vec(),
        },
    ]
}

fn a_bit_of_everything() -> RemoteFiles {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o644, ME, "old");
    files.link("/srv/link", "f");
    files.dir("/srv/d");
    files.dir("/srv/d/e");
    for n in 0..5 {
        files.file(&format!("/srv/d/{n}"), 0o644, ME, "");
        files.link(&format!("/srv/d/link{n}"), "../f");
    }
    files
}

#[tokio::test(start_paused = true)]
async fn whichever_answer_an_operation_misses_it_ends_within_one_wait() {
    enum Ask {
        List,
        Op(SftpOp),
    }
    let ops = one_of_each().into_iter().map(Ask::Op);
    for ask in std::iter::once(Ask::List).chain(ops) {
        for fault in Fault::ALL {
            for nth in 0.. {
                let files = a_bit_of_everything();
                let link = Link::default();
                let sftp = session_over(&link, &files).await;
                let total = files.tree().requests.len();
                fault.strike(&files, &link, nth);
                let remote = sftp.within(USUAL.answer);
                let started = Instant::now();
                let (what, result) = match &ask {
                    Ask::List => (
                        "list".to_string(),
                        list_dir(remote, "/srv/d").await.map(|_| ()),
                    ),
                    Ask::Op(op) => (format!("{op:?}"), run_op(remote, op).await.map(|_| ())),
                };
                let case = format!("{fault:?} at request {nth} of {what}: {result:?}");
                assert!(
                    started.elapsed() <= fault.noticed_in(USUAL.answer),
                    "{case}"
                );
                let asked = files.tree().requests.len() - total;
                if asked <= nth {
                    assert_eq!(result, Ok(()), "{case}");
                    assert!(nth > 0, "{case}");
                    break;
                }
                assert!(sftp.is_spent(), "{case}");
                if nth > 0 {
                    continue;
                }
                // It may be done, whatever it was.
                let said = result.expect_err("nothing was answered");
                let changes = match &ask {
                    Ask::List => false,
                    Ask::Op(op) => Again::after(op) == Again::No,
                };
                let several = matches!(ask, Ask::Op(SftpOp::RemoveDir { .. }));
                assert_eq!(said.contains("did not say whether"), changes, "{case}");
                assert!(!said.contains("failed"), "{case}");
                assert!(!several || said.contains("all of"), "{case}");
            }
        }
    }
}

/// Neither a file nor a link takes a wait of its own once the server is known
/// to be silent.
#[tokio::test(start_paused = true)]
async fn a_folder_full_of_links_and_files_takes_one_wait() {
    let files = RemoteFiles::new();
    files.dir("/srv/d");
    for n in 0..200 {
        files.link(&format!("/srv/d/{n}"), "nowhere");
    }
    for ask in ["stat", "remove"] {
        let sftp = session_over(&Link::default(), &files).await;
        files.on_request(move |request, _| request.starts_with(ask).then_some(Answer::Silence));
        let started = Instant::now();
        let remote = sftp.within(USUAL.answer);
        match ask {
            // What is known of the folder is better than nothing.
            "stat" => assert_eq!(list_dir(remote, "/srv/d").await.unwrap().len(), 200),
            _ => assert!(remove_dir_recursive(remote, "/srv/d").await.is_err()),
        }
        assert!(started.elapsed() <= USUAL.answer + SLACK, "{ask}");
    }
}

/// An answer that comes after all goes with what was asked then, and a
/// transfer on the same session goes on.
#[tokio::test(start_paused = true)]
async fn a_late_answer_is_not_taken_for_another() {
    let files = RemoteFiles::new();
    files.file("/srv/a", 0o644, ME, "a");
    files.file("/srv/b", 0o644, ME, "of b");
    files.on_request(|request, _| {
        (request == "stat /srv/a").then_some(Answer::Late(Duration::from_secs(20)))
    });
    let sftp = session_over(&Link::default(), &files).await;
    let started = Instant::now();
    let a = sftp.within(USUAL.answer).metadata("/srv/a".into());
    let b = async {
        sleep(Duration::from_secs(1)).await;
        sftp.within(USUAL.transfer).metadata("/srv/b".into()).await
    };
    let (a, b) = tokio::join!(a, b);
    assert!(!matches!(a, Ok(_) | Err(SftpError::Status(_))), "{a:?}");
    assert_eq!(b.unwrap().size, Some(4));
    assert_eq!(started.elapsed().as_secs(), 20);
    assert!(sftp.is_spent(), "nothing new is to be asked of it");
    // Known to be back, it gets the whole wait again.
    let b = sftp.within(USUAL.answer).metadata("/srv/b".into()).await;
    assert_eq!(b.unwrap().size, Some(4));
}

#[tokio::test(start_paused = true)]
async fn a_cancel_does_not_break_off_the_last_rename_or_wait_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    for (answer, end, there) in [
        (
            Answer::Late(Duration::from_secs(5)),
            "has been uploaded",
            "new",
        ),
        (Answer::Refuse(StatusCode::Failure), "rename failed", "old"),
    ] {
        let files = RemoteFiles::new();
        files.file("/srv/f", 0o644, ME, "old");
        let refused = matches!(answer, Answer::Refuse(_));
        let mut answer = Some(answer);
        let (tell, renaming) = tokio::sync::oneshot::channel();
        let mut tell = Some(tell);
        files.on_request(move |request, _| {
            if !request.starts_with("posix-rename") {
                return None;
            }
            let _ = tell.take()?.send(());
            answer.take()
        });
        let link = Link {
            // For the refusal to be under way when the cancel comes.
            pace: Duration::from_secs(u64::from(refused)),
            ..Link::default()
        };
        let sftp = session_over(&link, &files).await;
        let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
        let (job, task) = begin(sftp, no_other(), upload);
        renaming.await.unwrap();
        job.cancel();
        sleep(LAST_STEP + Duration::from_millis(1)).await;
        let now = job.snapshot();
        assert_eq!(now.state, SftpJobState::Error);
        let said = now.error.unwrap();
        assert!(said.contains("may already be the new file"), "{said}");
        task.await.unwrap();
        let after = job.snapshot();
        assert_eq!(after.state, SftpJobState::Error);
        let said = after.error.unwrap();
        assert!(said.contains(end), "{said}");
        assert_eq!(files.text("/srv/f"), there);
        assert_eq!(files.names(), ["/srv/f"]);
    }
}

/// On a server whose rename gives way to a file that is there, up to the
/// request that deletes that file.
#[tokio::test(start_paused = true)]
async fn a_cancel_while_making_room_leaves_the_old_file() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    let last = |files: &RemoteFiles| files.tree().requests.last().cloned().unwrap();
    for step in 0..3 {
        for slow in [false, true] {
            let files = RemoteFiles::new();
            files.tree().posix_rename = false;
            files.file("/srv/f", 0o644, ME, "old");
            let sftp = session_over(&Link::default(), &files).await;
            // The two renames, and the look at what is in the way.
            let mut renamed = false;
            let (held, wake) = hold_back(&files, step, move |request| {
                renamed |= request.starts_with("rename ");
                renamed
            });
            let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
            let (job, task) = begin(sftp, no_other(), upload);
            held.await.unwrap();
            let case = format!("cancelled at {:?}, slow {slow}", last(&files));
            job.cancel();
            if slow {
                sleep(LAST_STEP + Duration::from_millis(1)).await;
                let said = job.snapshot().error.unwrap();
                assert!(said.contains("may already be the new file"), "{said}");
            }
            wake.send(()).unwrap();
            task.await.unwrap();
            let end = job.snapshot();
            assert_eq!(files.text("/srv/f"), "old", "{case}");
            assert_eq!(files.names(), ["/srv/f"], "{case}");
            assert_eq!(files.requests("remove"), 1, "only of the upload: {case}");
            match slow {
                false => {
                    let end = (end.state, end.error);
                    assert_eq!(end, (SftpJobState::Cancelled, None), "{case}");
                }
                true => {
                    assert_eq!(end.state, SftpJobState::Error, "{case}");
                    let said = end.error.unwrap();
                    assert_eq!(said, "cancelled, and /srv/f was left as it is", "{case}");
                }
            }
        }
    }
}

/// The server holds back one answer after another while the cancel comes, and
/// then goes on. Whatever it was asked to open is closed, and once.
#[tokio::test(start_paused = true)]
async fn a_cancel_whenever_it_comes_leaves_nothing_open() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("from");
    std::fs::create_dir(&from).unwrap();
    std::fs::write(from.join("a"), "new").unwrap();
    for kind in [SftpTransferKind::Download, SftpTransferKind::Upload] {
        for nth in 0.. {
            let case = format!("{kind:?}, cancelled at request {nth}");
            let files = RemoteFiles::new();
            files.dir("/srv/d");
            files.dir("/srv/d/e");
            for name in ["a", "e/a"] {
                files.file(&format!("/srv/d/{name}"), 0o644, ME, "old");
            }
            let sftp = session_over(&Link::default(), &files).await;
            let (held, wake) = hold_back(&files, nth, |_| true);
            let to = tempfile::tempdir().unwrap();
            let local = match kind {
                SftpTransferKind::Download => to.path(),
                SftpTransferKind::Upload => &from,
            };
            let (job, task) = begin(Arc::clone(&sftp), no_other(), spec(kind, local, "/srv/d"));
            let hit = timeout(SLACK, held).await.is_ok();
            let placing = files.requests("posix-rename") > 0;
            job.cancel();
            if placing {
                sleep(LAST_STEP).await;
            }
            sleep(Duration::from_millis(1)).await;
            assert_ne!(job.snapshot().state, SftpJobState::Running, "{case}");
            let _ = wake.send(());
            task.await.unwrap();
            sleep(SLACK).await;
            assert_eq!(files.open_handles(), 0, "{case}");
            assert_eq!(
                files.requests("close"),
                files.requests("open") + files.requests("opendir"),
                "{case}"
            );
            assert!(!sftp.is_spent(), "{case}");
            let left = files
                .names()
                .into_iter()
                .any(|name| name.contains(".tty7-"));
            assert!(!left, "{case}: {:?}", files.names());
            if !hit {
                assert!(nth > 5, "{case}");
                break;
            }
        }
    }
}

/// The panel lists the folder once more, as soon as the cancel shows.
#[tokio::test(start_paused = true)]
async fn a_cancelled_upload_is_not_in_the_listing_that_follows() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, vec![b'x'; 8 << 20]).unwrap();
    let files = RemoteFiles::new();
    let link = Link {
        pace: Duration::from_millis(1),
        ..Link::default()
    };
    let sftp = session_over(&link, &files).await;
    let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
    let (job, task) = begin(Arc::clone(&sftp), no_other(), upload);
    while files.requests("write") < 20 {
        sleep(Duration::from_millis(1)).await;
    }
    job.cancel();
    // Without letting any time pass, or the clean-up is done by then.
    for _ in 0..100 {
        if job.snapshot().state != SftpJobState::Running {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(job.snapshot().state, SftpJobState::Cancelled);
    let listed = list_dir(sftp.within(USUAL.answer), "/srv").await.unwrap();
    assert!(listed.is_empty(), "{listed:?}");
    task.await.unwrap();
}

/// One answer goes astray, while what else is asked of the session keeps it
/// alive, so that it can still say that there is a folder: this upload's own.
#[tokio::test(start_paused = true)]
async fn a_folder_is_not_called_taken_for_want_of_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    for keep_existing in [true, false] {
        let files = RemoteFiles::new();
        files.tree().answers_mkdir = false;
        let sftp = session_over(&Link::default(), &files).await;
        let mut upload = spec(SftpTransferKind::Upload, dir.path(), "/srv/up");
        upload.keep_existing = keep_existing;
        let (job, task) = begin(Arc::clone(&sftp), no_other(), upload);
        while !task.is_finished() {
            sleep(USUAL.answer).await;
            let other = sftp.within(USUAL.answer).metadata("/srv".into());
            other.await.unwrap();
        }
        let end = job.snapshot();
        assert_eq!(files.names(), ["/srv/up"]);
        // With nothing against a folder that is there, it does for that one.
        let state = match keep_existing {
            true => SftpJobState::Error,
            false => SftpJobState::Done,
        };
        assert_eq!((end.state, end.taken), (state, false), "{end:?}");
    }
}

/// The disk is busy, and by the time Downloads is there nobody wants the folder
/// any more.
#[test]
fn a_cancelled_download_makes_no_folder() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let here = tempfile::tempdir().unwrap();
        let downloads = here.path().join("Downloads");
        let files = RemoteFiles::new();
        files.dir("/srv/logs");
        let sftp = session_over(&Link::default(), &files).await;
        let (free, busy) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || busy.recv());
        let local = downloads.join("logs");
        let mut download = spec(SftpTransferKind::Download, &local, "/srv/logs");
        download.keep_existing = true;
        let (job, task) = begin(sftp, no_other(), download);
        // As far as it gets.
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert!(!downloads.exists());
        job.cancel();
        free.send(()).unwrap();
        task.await.unwrap();
        assert_eq!(job.snapshot().state, SftpJobState::Cancelled);
        let made = std::fs::read_dir(&downloads).expect("it got that far");
        assert_eq!(made.count(), 0);
    });
}

/// The number the server knew a file by goes out again with the next one it
/// opens, so a second request to close the first would close that one.
#[tokio::test(start_paused = true)]
async fn closing_a_file_does_not_close_the_next_one_too() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    for cancel in [true, false] {
        let files = RemoteFiles::new();
        let sftp = session_over(&Link::default(), &files).await;
        let (closing, wake) = hold_back(&files, 0, |request| request.starts_with("close "));
        let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
        let (job, task) = begin(Arc::clone(&sftp), others_on(&files), upload);
        closing.await.unwrap();
        if !cancel {
            sleep(USUAL.transfer - 5 * SLACK).await;
        }
        let save = {
            let sftp = Arc::clone(&sftp);
            async move { put(sftp.within(USUAL.transfer), "/srv/g", b"saved", &|_| {}).await }
        };
        let save = tokio::spawn(save);
        sleep(SLACK).await;
        match cancel {
            true => job.cancel(),
            false => sleep(10 * SLACK).await,
        }
        sleep(SLACK).await;
        wake.send(()).expect("the server is there still");
        assert_eq!(save.await.unwrap(), Ok(()), "cancel {cancel}");
        assert_eq!(files.text("/srv/g"), "saved");
        task.await.unwrap();
        assert_eq!(files.requests("close"), files.requests("open"));
        let end = match cancel {
            true => SftpJobState::Cancelled,
            false => SftpJobState::Error,
        };
        assert_eq!(job.snapshot().state, end);
        assert_eq!(files.names(), ["/srv/g"]);
    }
}

/// The library counts what is open against what the server says there can be,
/// and asks for nothing more once it finds that many.
#[tokio::test(start_paused = true)]
async fn a_session_does_not_run_out_of_files_to_open() {
    let files = RemoteFiles::new();
    files.tree().max_open_handles = Some(4);
    files.file("/srv/f", 0o644, ME, "whole");
    files.file("/srv/bad", 0o644, ME, "");
    files.on_request(|request, tree| {
        if request.starts_with("read ") && tree.requests.iter().rev().nth(1)? == "open /srv/bad" {
            return Some(Answer::Refuse(StatusCode::Failure));
        }
        None
    });
    let sftp = session_over(&Link::default(), &files).await;
    let to = tempfile::tempdir().unwrap();
    for n in 0..10 {
        for (path, reads) in [("/srv/f", true), ("/srv/bad", false)] {
            let download = spec(SftpTransferKind::Download, &to.path().join("f"), path);
            let (job, task) = begin(Arc::clone(&sftp), no_other(), download);
            task.await.unwrap();
            let end = job.snapshot();
            assert_eq!(end.state == SftpJobState::Done, reads, "{n}: {end:?}");
            let read = SftpOp::ReadFile {
                path: path.into(),
                max_bytes: 1024,
            };
            let read = run_op(sftp.within(USUAL.answer), &read).await;
            assert_eq!(read.is_ok(), reads, "{n}: {read:?}");
            sleep(SLACK).await;
            assert_eq!(files.open_handles(), 0);
        }
        assert!(!sftp.is_spent(), "{n}");
    }
}

/// With an answer on its way there is no need to guess: a file that got there
/// is done, and of a folder the rest is not sent.
#[tokio::test(start_paused = true)]
async fn a_cancel_during_the_last_rename_waits_a_moment_for_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("d");
    std::fs::create_dir(&folder).unwrap();
    for name in ["a", "b"] {
        std::fs::write(folder.join(name), "new").unwrap();
    }
    for (local, remote, end) in [
        (folder.join("a"), "/srv/a", SftpJobState::Done),
        (folder, "/srv", SftpJobState::Cancelled),
    ] {
        let files = RemoteFiles::new();
        let link = Link {
            pace: Duration::from_millis(100),
            ..Link::default()
        };
        let sftp = session_over(&link, &files).await;
        let (job, task) = begin(
            sftp,
            no_other(),
            spec(SftpTransferKind::Upload, &local, remote),
        );
        let cancelled = Arc::clone(&job);
        files.on_request(move |request, _| {
            if request.starts_with("rename ") {
                cancelled.cancel();
            }
            None
        });
        task.await.unwrap();
        let job = job.snapshot();
        assert_eq!((job.state, job.error), (end, None));
        let names = files.names();
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(files.text(&names[0]), "new");
    }
}

/// Its channel counts against the sessions a server allows on the connection,
/// so it has to go even if what was sent on it is never read.
#[tokio::test(start_paused = true)]
async fn a_session_lets_go_of_a_stream_nobody_reads() {
    let (near, mut far) = tokio::io::duplex(256);
    let version = [0, 0, 0, 5, SSH_FXP_VERSION, 0, 0, 0, 3];
    let sftp = async { speak_sftp(near).await.unwrap() };
    let (sftp, ()) = tokio::join!(sftp, async {
        far.write_all(&version).await.unwrap();
    });
    let long = format!("/{}", "x".repeat(4096));
    let asked = sftp.within(USUAL.answer).metadata(long).await;
    assert!(asked.is_err());
    drop(sftp);
    sleep(SLACK).await;
    assert!(
        far.write_all(b"x").await.is_err(),
        "the stream is still held"
    );
}

/// Nor does it leave a task behind that waits for a file to be closed.
#[tokio::test(start_paused = true)]
async fn nothing_waits_on_for_a_session_that_is_gone() {
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let before = tasks();
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o644, ME, "old");
    let sftp = session_over(&Link::default(), &files).await;
    let (held, wake) = hold_back(&files, 0, |request| request.starts_with("close "));
    let read = SftpOp::ReadFile {
        path: "/srv/f".into(),
        max_bytes: 1024,
    };
    run_op(sftp.within(USUAL.answer), &read).await.unwrap();
    held.await.unwrap();
    drop(sftp);
    sleep(SLACK).await;
    wake.send(()).unwrap();
    sleep(SLACK).await;
    assert_eq!(tasks(), before);
}

/// Over SSH, where the clock is the real one.
const BRIEF: Patience = Patience {
    answer: Duration::from_millis(500),
    save: Duration::from_millis(500),
    transfer: Duration::from_millis(500),
};

/// The installer deletes the file in the way of a rename that was refused, and
/// after one that was not answered that can be the renamed file.
#[tokio::test]
async fn a_rename_without_an_answer_is_not_a_refused_one() {
    let files = a_bit_of_everything();
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files.clone())).await;
    let pane = sshd.conn.open_command_channel().await.unwrap();
    let manager = SftpManager::new(BRIEF);
    let rename = |from, to| manager.ask_to_rename(&sshd.conn, from, to);

    let refused = rename("/srv/nothing", "/srv/g").await;
    assert!(
        matches!(refused, Err(NotRenamed::Refused(ref said)) if said.starts_with("rename failed")),
        "{refused:?}"
    );
    assert_eq!(rename("/srv/f", "/srv/g").await, Ok(()));

    files.on_request(|request, _| {
        request
            .starts_with("rename ")
            .then_some(Answer::Late(FOR_GOOD))
    });
    let unanswered = rename("/srv/g", "/srv/h").await;
    assert!(
        matches!(unanswered, Err(NotRenamed::Unanswered(ref said)) if said.contains("did not say")),
        "{unanswered:?}"
    );
    assert!(files.at("/srv/h").is_some(), "done all the same");
    drop(pane);

    // No session to ask on says nothing of the file either.
    sshd.hang_up().await;
    let unasked = rename("/srv/h", "/srv/i").await;
    assert!(
        matches!(unasked, Err(NotRenamed::Unanswered(_))),
        "{unasked:?}"
    );
}

/// No session, no rename asked for: that can be tried again, and is.
#[tokio::test]
async fn a_rename_that_was_never_sent_is_tried_again() {
    let files = a_bit_of_everything();
    let sshd = FakeSshd::with_subsystem(Subsystem::RefusedOnce(files.clone())).await;
    let manager = SftpManager::new(BRIEF);
    let renamed = manager.ask_to_rename(&sshd.conn, "/srv/f", "/srv/g").await;
    assert_eq!(renamed, Ok(()));
    assert_eq!(files.requests("rename"), 1);
}

#[tokio::test]
async fn a_silent_session_is_replaced_and_only_a_question_asked_again() {
    let files = a_bit_of_everything();
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files.clone())).await;
    let pane = sshd.conn.open_command_channel().await.unwrap();
    let manager = SftpManager::new(BRIEF);
    let ask = |op: SftpOp| {
        let (manager, conn) = (&manager, &sshd.conn);
        async move { manager.run(conn, &op).await }
    };
    let stat = |path: &str| SftpOp::Stat { path: path.into() };
    let mut once = Some(());
    files.on_request(move |request, _| {
        (request == "stat /srv/f" && once.take().is_some()).then_some(Answer::Silence)
    });
    let answer = ask(stat("/srv/f")).await;
    assert!(
        matches!(answer, SftpOpResult::Stat(ref f) if f.size == 3),
        "{answer:?}"
    );
    assert_eq!(files.requests("stat"), 2);
    sshd.wait_for_closed(1).await;

    // Renamed, and not answered: again, it would find no such file.
    files.on_request(|request, _| {
        request
            .starts_with("rename ")
            .then_some(Answer::Late(FOR_GOOD))
    });
    let rename = SftpOp::Rename {
        from: "/srv/f".into(),
        to: "/srv/g".into(),
    };
    let SftpOpResult::Error(said) = ask(rename).await else {
        panic!("it was not answered");
    };
    assert!(said.contains("did not say whether it renamed"), "{said}");
    assert_eq!(files.requests("rename"), 1);

    let answer = ask(stat("/srv/g")).await;
    assert!(matches!(answer, SftpOpResult::Stat(_)), "{answer:?}");
    sshd.wait_for_closed(2).await;
    assert_eq!(sshd.opened(), 4, "a pane and three sessions");
    assert!(sshd.conn.is_alive());
    drop(pane);
}

/// The spent session is not to stand in the way of the next one, nor to be
/// what is left when the server is well again.
#[tokio::test]
async fn a_server_with_room_for_one_session_gets_a_new_one_too() {
    let files = a_bit_of_everything();
    let sshd = FakeSshd::with_room_for(1, Subsystem::Files(files.clone())).await;
    let manager = SftpManager::new(BRIEF);
    let stat = SftpOp::Stat {
        path: "/srv/f".into(),
    };
    let hang_once = || {
        let mut once = Some(Answer::Silence);
        files.on_request(move |_, _| once.take());
    };
    hang_once();
    let answer = manager.run(&sshd.conn, &stat).await;
    assert!(matches!(answer, SftpOpResult::Stat(_)), "{answer:?}");
    assert_eq!(sshd.opened(), 2);

    // As a transfer holds it, for as long as it waits.
    let held = manager.session_for(&sshd.conn).await.unwrap();
    hang_once();
    let answer = manager.run(&sshd.conn, &stat).await;
    assert!(matches!(answer, SftpOpResult::Error(_)), "{answer:?}");
    assert!(held.is_spent());
    assert_eq!(sshd.opened(), 2, "there is no room for another");
    drop(held);
    sshd.wait_for_closed(2).await;
    let answer = manager.run(&sshd.conn, &stat).await;
    assert!(matches!(answer, SftpOpResult::Stat(_)), "{answer:?}");
    assert!(sshd.conn.is_alive());
}

/// The connection still counts as full for a while after it was refused one.
#[tokio::test]
async fn a_full_server_that_goes_silent_is_waited_for_once() {
    let served = Subsystem::Files(RemoteFiles::new());
    let sshd = FakeSshd::with_room_for(1, served).await;
    let _held = sshd.conn.open_session_channel().await.unwrap();
    assert!(open_sftp_in_place(&sshd.conn).await.is_err());
    assert!(sshd.conn.is_alive() && sshd.conn.is_saturated());
    sshd.network_is_there(false);

    tokio::time::pause();
    let start = Instant::now();
    assert!(sshd.conn.open_session_channel().await.is_err());
    let once = start.elapsed();
    assert!(open_sftp_in_place(&sshd.conn).await.is_err());
    assert!(start.elapsed() < 3 * once, "{:?}", start.elapsed());
}

#[tokio::test]
async fn a_session_that_has_run_out_of_files_to_open_is_replaced() {
    let files = a_bit_of_everything();
    files.tree().max_open_handles = Some(2);
    let served = Subsystem::Files(files.clone());
    let sshd = FakeSshd::with_subsystem(served).await;
    let manager = SftpManager::new(USUAL);
    files.on_request(|request, _| {
        let write = request.starts_with("write ");
        write.then_some(Answer::Refuse(StatusCode::Failure))
    });
    // With several writes refused, the library loses count of the file.
    let save = SftpOp::WriteFile {
        path: "/srv/f".into(),
        bytes: vec![b'x'; 4 * WRITE],
    };
    for _ in 0..2 {
        let save = manager.run(&sshd.conn, &save).await;
        assert!(matches!(save, SftpOpResult::Error(_)), "{save:?}");
    }
    let read = SftpOp::ReadFile {
        path: "/srv/d/0".into(),
        max_bytes: 1024,
    };
    let read = manager.run(&sshd.conn, &read).await;
    assert!(matches!(read, SftpOpResult::File { .. }), "{read:?}");
    assert_eq!(sshd.opened(), 2);
}

/// A laptop that changes networks. The clean-up asks for a session nobody
/// else wanted, and the connection, with its panes and forwards, may be back
/// in a moment.
#[tokio::test]
async fn a_clean_up_does_not_give_up_a_connection_that_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, "new").unwrap();
    let files = RemoteFiles::new();
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files.clone())).await;
    let manager: &'static SftpManager = Box::leak(Box::new(SftpManager::new(BRIEF)));
    let (held, wake) = hold_back(&files, 0, |request| request.starts_with("write "));
    let sftp = manager.session_for(&sshd.conn).await.unwrap();
    let another = manager.another_session(&sshd.conn);
    let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
    let (job, task) = begin_within(BRIEF, sftp, another, upload);
    held.await.unwrap();
    sshd.network_is_there(false);
    task.await.unwrap();
    let said = job.snapshot().error.unwrap();
    assert!(said.contains(&files.names()[0]), "{said}");

    // Longer than an open waits before it writes the connection off.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();
    sleep(Duration::from_millis(10)).await;
    assert!(sshd.conn.is_alive());
    sshd.network_is_there(true);
    let _ = wake.send(());
    let realpath = SftpOp::Realpath {
        path: "/srv".into(),
    };
    let answer = manager.run(&sshd.conn, &realpath).await;
    assert!(matches!(answer, SftpOpResult::Link(_)), "{answer:?}");
}

/// Each says in its error how long it waited.
#[test]
fn a_save_and_a_transfer_are_waited_for_longer_than_a_listing() {
    let Patience {
        answer,
        save,
        transfer,
    } = USUAL;
    assert_eq!([answer, save, transfer].map(|t| t.as_secs()), [10, 20, 30]);

    let manager: &'static SftpManager = Box::leak(Box::new(SftpManager::new(Patience {
        answer: Duration::from_millis(51),
        save: Duration::from_millis(102),
        transfer: Duration::from_millis(153),
    })));
    let files = RemoteFiles::new();
    files.on_request(|_, _| Some(Answer::Silence));
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files));
    let sshd = SshManager::global().handle().block_on(sshd);
    let conn = &sshd.conn;
    let op = |op: SftpOp| match manager.op(conn, &op) {
        SftpOpResult::Error(e) => e,
        other => panic!("{other:?}"),
    };
    let transfer = |kind| {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("f");
        std::fs::write(&local, "new").unwrap();
        let id = manager.start_transfer(conn, spec(kind, &local, "/srv/f"));
        let id = id.unwrap();
        let give_up = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            assert!(std::time::Instant::now() < give_up, "{kind:?} goes on");
            std::thread::sleep(Duration::from_millis(5));
            let jobs = manager.list_jobs(1);
            let job = jobs.into_iter().find(|job| job.job_id == id).unwrap();
            if let Some(e) = job.error {
                break e;
            }
        }
    };
    let mut waits = vec![
        ("listing", manager.list(conn, "/srv").unwrap_err(), 51),
        (
            "installer",
            manager
                .put_bytes(conn, "/srv/f", b"new", &|_| {})
                .unwrap_err(),
            153,
        ),
        ("upload", transfer(SftpTransferKind::Upload), 153),
        ("download", transfer(SftpTransferKind::Download), 153),
    ];
    for request in one_of_each() {
        let wait = match request {
            SftpOp::WriteFile { .. } => 102,
            _ => 51,
        };
        waits.push(("operation", op(request), wait));
    }
    for (what, said, wait) in waits {
        let wait = format!("has not answered for {wait}ms");
        assert!(said.contains(&wait), "{what}: {said}");
    }
}

/// From the panel's request to the end it is shown, both sides of the
/// connection included.
#[test]
fn a_transfer_ends_by_itself_and_by_a_cancel_over_ssh() {
    let manager: &'static SftpManager = Box::leak(Box::new(SftpManager::new(BRIEF)));
    let runtime = SshManager::global().handle();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("f");
    std::fs::write(&local, vec![b'x'; 8 << 20]).unwrap();
    for end in ["silence", "cancel", "hang up"] {
        let files = RemoteFiles::new();
        files.file("/srv/f", 0o644, ME, "old");
        let served = Subsystem::Files(files.clone());
        let sshd = runtime.block_on(FakeSshd::with_subsystem(served));
        let (tell, silent) = std::sync::mpsc::channel();
        let mut writes = 0;
        files.on_request(move |request, _| {
            writes += usize::from(request.starts_with("write "));
            if writes < 20 || !request.starts_with("write ") {
                return None;
            }
            let _ = tell.send(());
            Some(Answer::Silence)
        });
        let upload = spec(SftpTransferKind::Upload, &local, "/srv/f");
        let id = manager.start_transfer(&sshd.conn, upload).unwrap();
        silent.recv().unwrap();
        let mut now = None;
        match end {
            "cancel" => now = manager.cancel(id).pop(),
            "hang up" => runtime.block_on(sshd.hang_up()),
            _ => {}
        }
        let give_up = std::time::Instant::now() + Duration::from_secs(20);
        let job = || {
            manager
                .list_jobs(1)
                .into_iter()
                .find(|job| job.job_id == id)
        };
        while now
            .as_ref()
            .is_none_or(|job| job.state == SftpJobState::Running)
        {
            assert!(std::time::Instant::now() < give_up, "{end}: still running");
            std::thread::sleep(Duration::from_millis(5));
            now = job();
        }
        let shown = now.unwrap().state;
        let left = |files: &RemoteFiles| files.names().len() > 1;
        while end != "hang up" && left(&files) {
            assert!(
                std::time::Instant::now() < give_up,
                "{end}: not cleared away"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let expected = match end {
            "cancel" => SftpJobState::Cancelled,
            _ => SftpJobState::Error,
        };
        assert_eq!(shown, expected, "{end}");
        let job = job().unwrap();
        assert_eq!(job.state, expected, "{end}");
        if end == "hang up" {
            let said = job.error.unwrap();
            let kept = files.names().pop().unwrap();
            assert!(said.contains(&kept), "{said}");
        }
        assert_eq!(files.text("/srv/f"), "old");
    }
}
