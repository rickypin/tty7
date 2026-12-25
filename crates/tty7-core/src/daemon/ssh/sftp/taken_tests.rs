//! Transfers to a name that turns out to be taken, by a client that says it
//! was not told to replace what is there: on the server when uploading, on
//! this machine when downloading.

use std::path::Path;

use super::super::test_files::{Answer, ME, RemoteFiles};
use super::super::test_support::{FakeSshd, Subsystem};
use super::*;

/// Somebody else on the server.
const ALICE: (u32, u32) = (1001, 1001);

const BRIEF: Patience = Patience {
    answer: Duration::from_secs(1),
    save: Duration::from_secs(1),
    transfer: Duration::from_secs(1),
};

/// What the panel sends for a name nobody agreed to replace.
fn unasked(kind: SftpTransferKind, local: &Path, remote: &str) -> SftpTransferSpec {
    SftpTransferSpec {
        pane_id: 1,
        kind,
        local: local.to_path_buf(),
        remote: remote.to_string(),
        recursive: true,
        keep_existing: true,
    }
}

/// `spec` as it reaches the daemon from a client that knows nothing of
/// `keep_existing`.
fn from_an_older_client(spec: SftpTransferSpec) -> SftpTransferSpec {
    let mut json = serde_json::to_value(spec).unwrap();
    let left_out = json.as_object_mut().unwrap().remove("keep_existing");
    assert!(left_out.is_some());
    serde_json::from_value(json).unwrap()
}

/// Runs the transfer to its end.
async fn run(files: &RemoteFiles, spec: SftpTransferSpec) -> SftpJobProgress {
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files.clone())).await;
    let sftp = open_sftp(&sshd.conn).await.expect("the fake speaks SFTP");
    let job = Arc::new(Job::new(1, &spec));
    let transfer = Transfer {
        sftp,
        job: Arc::clone(&job),
        patience: BRIEF,
        another: Box::new(|| Box::pin(async { None })),
    };
    run_transfer(transfer, spec).await;
    job.snapshot()
}

/// A server that has `posix-rename@openssh.com`, and one that does not.
fn both_kinds() -> [RemoteFiles; 2] {
    [true, false].map(|posix_rename| {
        let files = RemoteFiles::new();
        files.tree().posix_rename = posix_rename;
        files
    })
}

/// A file `f`, and a folder `up` with a file `inner/f` in it.
fn local_files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "mine").unwrap();
    std::fs::create_dir_all(dir.path().join("up/inner")).unwrap();
    std::fs::write(dir.path().join("up/inner/f"), "mine").unwrap();
    dir
}

fn assert_taken(end: &SftpJobProgress, path: &str) {
    assert_eq!(end.state, SftpJobState::Error);
    assert!(end.taken, "{end:?}");
    let said = end.error.as_deref().unwrap();
    assert!(
        said.starts_with(path) && said.ends_with("was left as it is"),
        "{said}"
    );
}

/// The panel asks about the names it had listed. This one came after that.
#[tokio::test]
async fn a_file_from_before_the_upload_is_left_alone() {
    let local = local_files();
    let upload = unasked(
        SftpTransferKind::Upload,
        &local.path().join("f"),
        "/srv/new",
    );
    for files in both_kinds() {
        files.file("/srv/new", 0o600, ALICE, "theirs");
        assert_taken(&run(&files, upload.clone()).await, "/srv/new ");
        assert_eq!(files.text("/srv/new"), "theirs");
        assert_eq!(files.names(), ["/srv/new"]);
        assert_eq!(files.requests("open"), 0, "nothing was sent");

        // Replaced once told to, and by a client that cannot say it was not.
        let agreed = SftpTransferSpec {
            keep_existing: false,
            ..upload.clone()
        };
        for upload in [agreed, from_an_older_client(upload.clone())] {
            files.file("/srv/new", 0o600, ALICE, "theirs");
            let end = run(&files, upload).await;
            assert_eq!((end.state, end.taken), (SftpJobState::Done, false));
            assert_eq!(files.text("/srv/new"), "mine");
        }
    }
}

/// Also where the link would be kept and only the file it leads to replaced.
#[tokio::test]
async fn a_file_behind_a_link_is_left_alone() {
    let local = local_files();
    for files in both_kinds() {
        files.file("/srv/theirs", 0o600, ALICE, "theirs");
        files.link("/srv/new", "theirs");
        let local = local.path().join("f");
        let upload = unasked(SftpTransferKind::Upload, &local, "/srv/new");
        assert_taken(&run(&files, upload).await, "/srv/new ");
        assert_eq!(files.text("/srv/theirs"), "theirs");
    }
}

/// At any step of the upload up to the rename, and at that with a server that
/// refuses to rename over a file.
#[tokio::test]
async fn a_file_that_turns_up_during_the_upload_is_left_alone() {
    let local = local_files();
    let local = local.path().join("f");
    let turns_up = async |at: &'static str, rename_replaces: bool, old_client: bool| {
        for files in both_kinds() {
            files.tree().rename_replaces = rename_replaces;
            files.on_request(move |request, tree| {
                if request.starts_with(at) {
                    tree.add_file("/srv/new", 0o600, ALICE, "theirs");
                }
                None
            });
            let mut upload = unasked(SftpTransferKind::Upload, &local, "/srv/new");
            if old_client {
                upload = from_an_older_client(upload);
            }
            let end = run(&files, upload).await;
            assert_eq!(files.text("/srv/new"), "theirs", "at {at}");
            assert_taken(&end, "/srv/new ");
            assert_eq!(files.names(), ["/srv/new"], "at {at}");
        }
    };
    for old_client in [false, true] {
        for at in ["open ", "write ", "close "] {
            turns_up(at, true, old_client).await;
            turns_up(at, false, old_client).await;
        }
        turns_up("rename ", false, old_client).await;
    }
}

/// A folder where a file is to go, and a link that leads nowhere: the same
/// upload would fail again, so it is not one to offer.
#[tokio::test]
async fn what_an_upload_cannot_replace_is_not_called_taken() {
    let local = local_files();
    let file = local.path().join("f");
    let upload = unasked(SftpTransferKind::Upload, &file, "/srv/new");
    for at in ["lstat ", "close ", "rename "] {
        for a_folder in [true, false] {
            let files = RemoteFiles::new();
            files.on_request(move |request, tree| {
                if request.starts_with(at) {
                    match a_folder {
                        true => tree.add_dir("/srv/new", ALICE),
                        false => tree.add_link("/srv/new", "nowhere"),
                    }
                }
                None
            });
            let end = run(&files, upload.clone()).await;
            let case = format!("{at}, a folder {a_folder}: {end:?}");
            assert_eq!(
                (end.state, end.taken),
                (SftpJobState::Error, false),
                "{case}"
            );
            let why = match a_folder {
                true => "/srv/new is a folder on the server",
                false => "/srv/new is a link that leads nowhere",
            };
            assert!(end.error.unwrap().contains(why), "{case}");
            assert_eq!(files.names(), ["/srv/new"], "{case}");
        }
    }

    let files = RemoteFiles::new();
    files.file("/srv/up", 0o600, ALICE, "theirs");
    let folder = local.path().join("up");
    let end = run(
        &files,
        unasked(SftpTransferKind::Upload, &folder, "/srv/up"),
    )
    .await;
    assert_eq!((end.state, end.taken), (SftpJobState::Error, false));
    assert_eq!(files.text("/srv/up"), "theirs");
}

#[tokio::test]
async fn a_folder_from_before_the_upload_is_left_alone() {
    let local = local_files();
    let upload = unasked(
        SftpTransferKind::Upload,
        &local.path().join("up"),
        "/srv/up",
    );
    for files in both_kinds() {
        files.dir("/srv/up");
        files.dir("/srv/up/inner");
        files.file("/srv/up/inner/f", 0o600, ALICE, "theirs");
        assert_taken(&run(&files, upload.clone()).await, "/srv/up ");
        assert_eq!(files.text("/srv/up/inner/f"), "theirs");

        // To replace it is to merge the two.
        files.file("/srv/up/other", 0o600, ALICE, "theirs");
        let agreed = SftpTransferSpec {
            keep_existing: false,
            ..upload.clone()
        };
        assert_eq!(run(&files, agreed).await.state, SftpJobState::Done);
        assert_eq!(files.text("/srv/up/inner/f"), "mine");
        assert_eq!(files.text("/srv/up/other"), "theirs");
    }
}

/// The folder is new, and somebody else is already at work in it.
#[tokio::test]
async fn what_turns_up_in_a_folder_during_its_upload_is_left_alone() {
    let local = local_files();
    let local = local.path().join("up");
    let upload = unasked(SftpTransferKind::Upload, &local, "/srv/up");
    for files in both_kinds() {
        files.on_request(|request, tree| {
            if request == "mkdir /srv/up/inner" {
                tree.add_dir("/srv/up/inner", ALICE);
                tree.add_file("/srv/up/inner/other", 0o600, ALICE, "theirs");
            }
            None
        });
        let end = run(&files, upload.clone()).await;
        assert_eq!(end.state, SftpJobState::Done, "nothing is in the way");
        assert_eq!(files.text("/srv/up/inner/f"), "mine");
        assert_eq!(files.text("/srv/up/inner/other"), "theirs");
    }
    for files in both_kinds() {
        files.on_request(|request, tree| {
            if request == "lstat /srv/up/inner/f" {
                tree.add_file("/srv/up/inner/f", 0o600, ALICE, "theirs");
            }
            None
        });
        assert_taken(&run(&files, upload.clone()).await, "/srv/up/inner/f ");
        assert_eq!(files.text("/srv/up/inner/f"), "theirs");
    }
}

/// The answer is lost, and not that the folder was made. It is there from then
/// on, as this upload's own.
#[tokio::test]
async fn a_folder_the_upload_made_itself_is_not_called_taken() {
    let local = local_files();
    let upload = unasked(
        SftpTransferKind::Upload,
        &local.path().join("up"),
        "/srv/up",
    );
    let files = RemoteFiles::new();
    files.on_request(|request, _| {
        (request == "mkdir /srv/up").then_some(Answer::Late(BRIEF.transfer * 20))
    });
    let end = run(&files, upload).await;
    assert_eq!(files.names(), ["/srv/up"]);
    assert_eq!((end.state, end.taken), (SftpJobState::Error, false));
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Writes these files on this machine as the server is first read.
fn turn_up_here(files: &RemoteFiles, paths: Vec<PathBuf>) {
    let mut paths = Some(paths);
    files.on_request(move |request, _| {
        if request.starts_with("read ") {
            for path in paths.take().into_iter().flatten() {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "theirs").unwrap();
            }
        }
        None
    });
}

#[tokio::test]
async fn a_file_that_turns_up_during_the_download_is_left_alone() {
    let here = tempfile::tempdir().unwrap();
    let path = here.path().join("notes.txt");
    let files = RemoteFiles::new();
    files.file("/srv/notes.txt", 0o640, ME, "far");
    let download = unasked(SftpTransferKind::Download, &path, "/srv/notes.txt");

    let end = run(&files, download.clone()).await;
    assert_eq!(end.state, SftpJobState::Done);
    assert_eq!(end.local, path.to_string_lossy());
    assert_eq!(read(&path), "far");
    std::fs::remove_file(&path).unwrap();

    let second = here.path().join("notes (2).txt");
    turn_up_here(&files, vec![path.clone(), second.clone()]);
    let end = run(&files, download.clone()).await;
    assert_eq!((end.state, end.taken), (SftpJobState::Done, false));
    let third = here.path().join("notes (3).txt");
    assert_eq!(end.local, third.to_string_lossy(), "and says where it is");
    assert_eq!(read(&third), "far");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&third).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }
    for theirs in [&path, &second] {
        assert_eq!(read(theirs), "theirs");
    }
    assert_eq!(names_in(here.path()).len(), 3);

    let end = run(&files, from_an_older_client(download)).await;
    assert_eq!(end.local, path.to_string_lossy());
    assert_eq!(read(&path), "far", "a client that cannot say it, as before");
}

#[tokio::test]
async fn a_folder_that_turned_up_before_the_download_is_left_alone() {
    let here = tempfile::tempdir().unwrap();
    let files = RemoteFiles::new();
    files.dir("/srv/logs");
    files.file("/srv/logs/a", 0o644, ME, "far");
    std::fs::create_dir(here.path().join("logs")).unwrap();
    std::fs::write(here.path().join("logs/a"), "theirs").unwrap();
    let local = here.path().join("logs");
    let download = unasked(SftpTransferKind::Download, &local, "/srv/logs");
    let end = run(&files, download).await;
    assert_eq!(end.state, SftpJobState::Done);
    assert_eq!(end.local, here.path().join("logs (2)").to_string_lossy());
    assert_eq!(read(&here.path().join("logs (2)/a")), "far");
    assert_eq!(names_in(&here.path().join("logs")), ["a"]);
    assert_eq!(read(&here.path().join("logs/a")), "theirs");
}

/// Into a folder nobody has made yet, as Downloads may be.
#[tokio::test]
async fn what_turns_up_in_a_folder_during_its_download_is_left_alone() {
    let here = tempfile::tempdir().unwrap();
    let local = here.path().join("Downloads/logs");
    let files = RemoteFiles::new();
    files.dir("/srv/logs");
    files.file("/srv/logs/a", 0o644, ME, "far");
    turn_up_here(&files, vec![local.join("a")]);
    let download = unasked(SftpTransferKind::Download, &local, "/srv/logs");
    let end = run(&files, download).await;
    assert_eq!(end.state, SftpJobState::Done);
    assert_eq!(end.local, local.to_string_lossy());
    assert_eq!(read(&local.join("a")), "theirs");
    assert_eq!(read(&local.join("a (2)")), "far");
    assert_eq!(names_in(&local), ["a", "a (2)"]);
}

/// The name is taken with an empty file, which goes again if the download
/// cannot be put there.
#[test]
fn a_name_is_not_kept_for_a_download_that_does_not_come() {
    let here = tempfile::tempdir().unwrap();
    let path = here.path().join("notes.txt");
    move_to_new(&here.path().join("gone"), &path).unwrap_err();
    assert_eq!(names_in(here.path()), Vec::<String>::new());

    // Somebody else has it by now.
    std::fs::write(&path, "theirs").unwrap();
    give_up_name(&path);
    assert_eq!(read(&path), "theirs");
    std::fs::remove_file(&path).unwrap();

    #[cfg(unix)]
    {
        // Nor is a link followed to where it leads, or replaced.
        std::os::unix::fs::symlink("nowhere", &path).unwrap();
        let temp = here.path().join("temp");
        std::fs::write(&temp, "far").unwrap();
        let taken = move_to_new(&temp, &path).unwrap_err();
        assert_eq!(taken.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(names_in(here.path()), ["notes.txt", "temp"]);
    }
}
