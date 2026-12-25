//! Uploads onto what a server already has, over a real SSH connection to the
//! files of [`RemoteFiles`].

use std::path::Path;

use super::super::test_files::{Answer, ME, Node, RemoteFiles};
use super::super::test_support::{FakeSshd, Subsystem};
use super::*;

const ROOT: (u32, u32) = (0, 0);
const ALICE: (u32, u32) = (1001, 1001);
const STAFF: u32 = 50;

/// A session on a server with `files`, and the connection it lives on.
async fn session(files: &RemoteFiles) -> (Arc<Sftp>, FakeSshd) {
    let sshd = FakeSshd::with_subsystem(Subsystem::Files(files.clone())).await;
    let sftp = open_sftp(&sshd.conn).await.expect("the fake speaks SFTP");
    (sftp, sshd)
}

/// Only a test about a server that stops answering waits this out.
const BRIEF: Patience = Patience {
    answer: Duration::from_secs(1),
    save: Duration::from_secs(1),
    transfer: Duration::from_secs(1),
};

/// `spec` over `sftp`, with no other session to be had.
fn transfer(sftp: Arc<Sftp>, spec: &SftpTransferSpec) -> Transfer {
    Transfer {
        sftp,
        job: Arc::new(Job::new(1, spec)),
        patience: BRIEF,
        another: Box::new(|| Box::pin(async { None })),
    }
}

/// Uploads `local` to `remote` as the panel does, and says how the job ended.
async fn upload_path(files: &RemoteFiles, local: &Path, remote: &str) -> Result<(), String> {
    let (sftp, _sshd) = session(files).await;
    let spec = SftpTransferSpec {
        pane_id: 1,
        kind: SftpTransferKind::Upload,
        local: local.to_path_buf(),
        remote: remote.to_string(),
        recursive: local.is_dir(),
        keep_existing: false,
    };
    let transfer = transfer(sftp, &spec);
    let job = Arc::clone(&transfer.job);
    run_transfer(transfer, spec).await;
    let end = job.snapshot();
    match end.state {
        SftpJobState::Done => Ok(()),
        state => Err(end.error.unwrap_or_else(|| format!("{state:?}"))),
    }
}

async fn upload_text(files: &RemoteFiles, remote: &str, text: &str) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local");
    std::fs::write(&local, text).unwrap();
    upload_path(files, &local, remote).await
}

/// A server that has `posix-rename@openssh.com`, and one that does not.
fn both_kinds() -> [RemoteFiles; 2] {
    [true, false].map(|posix_rename| {
        let files = RemoteFiles::new();
        files.tree().posix_rename = posix_rename;
        files
    })
}

/// Everything a temporary file was while the upload ran, with something in it.
fn temps_with_contents(files: &RemoteFiles) -> Vec<Node> {
    let temps = files.tree().temps.clone();
    temps.into_iter().filter(|t| !t.data.is_empty()).collect()
}

#[tokio::test]
async fn an_overwritten_file_keeps_its_permissions() {
    for mode in [0o600, 0o644, 0o755, 0o640, 0o400] {
        for files in both_kinds() {
            files.file("/srv/f", mode, ME, "old");
            upload_text(&files, "/srv/f", "new").await.unwrap();
            assert_eq!(files.text("/srv/f"), "new");
            assert_eq!(files.mode("/srv/f"), mode, "{mode:o}");
            assert_eq!(files.names(), ["/srv/f"], "nothing left beside it");
        }
    }
}

#[tokio::test]
async fn an_upload_is_never_easier_to_read_than_the_file_it_replaces() {
    for honors_open_mode in [true, false] {
        for files in both_kinds() {
            files.tree().honors_open_mode = honors_open_mode;
            files.file("/srv/key", 0o600, ME, "old");
            upload_text(&files, "/srv/key", "secret").await.unwrap();
            let temps = temps_with_contents(&files);
            assert!(!temps.is_empty());
            for temp in temps {
                assert_eq!(temp.mode & 0o077, 0, "{:o} with contents", temp.mode);
            }
            if honors_open_mode {
                // Nor empty: whoever opens it then reads what comes later.
                for temp in &files.tree().temps {
                    assert_eq!(temp.mode & 0o077, 0, "{:o} while empty", temp.mode);
                }
            }
            assert_eq!(files.mode("/srv/key"), 0o600);
        }
    }
}

/// A server that neither creates a file the way it is asked nor changes one
/// afterwards. What it gives every file is fine for a file that has the same,
/// and not for one that is kept from others some other way.
#[tokio::test]
async fn a_server_without_modes_takes_an_upload_only_if_it_exposes_nothing() {
    for files in both_kinds() {
        {
            let mut tree = files.tree();
            tree.honors_open_mode = false;
            tree.can_chmod = false;
        }
        files.file("/srv/open", 0o644, ME, "old");
        upload_text(&files, "/srv/open", "new").await.unwrap();
        assert_eq!(files.text("/srv/open"), "new");

        files.tree().temps.clear();
        files.file("/srv/key", 0o600, ME, "old");
        let err = upload_text(&files, "/srv/key", "secret").await.unwrap_err();
        assert!(err.contains("gives others access"), "{err}");
        assert!(temps_with_contents(&files).is_empty(), "nothing was sent");
        assert_eq!(files.text("/srv/key"), "old");
        assert_eq!(files.names(), ["/srv/key", "/srv/open"]);
    }
}

/// Windows, where what a path and an open file say of the same file's mode has
/// little in common.
#[tokio::test]
async fn an_upload_to_windows_is_refused_only_where_the_folder_exposes_it() {
    for files in both_kinds() {
        files.tree().windows = true;
        files.file("/srv/open", 0o604, ME, "old");
        upload_text(&files, "/srv/open", "new").await.unwrap();
        assert_eq!(files.text("/srv/open"), "new");

        files.tree().temps.clear();
        files.file("/srv/key", 0o600, ME, "old");
        let err = upload_text(&files, "/srv/key", "secret").await.unwrap_err();
        assert!(err.contains("gives others access"), "{err}");
        assert!(temps_with_contents(&files).is_empty(), "nothing was sent");
        assert_eq!(files.text("/srv/key"), "old");
        assert_eq!(files.names(), ["/srv/key", "/srv/open"]);
    }
}

/// Whoever may write to the folder may also put a link where the upload is.
/// Root following it would hand them the file it leads to.
#[tokio::test]
async fn an_upload_swapped_for_a_link_changes_nothing_at_its_other_end() {
    // Before the attributes are set, and once the upload is closed.
    for moment in ["lstat /srv/f", "close "] {
        for files in both_kinds() {
            {
                let mut tree = files.tree();
                (tree.uid, tree.gids) = (ROOT.0, vec![ROOT.1]);
            }
            files.file("/srv/f", 0o666, ALICE, "old");
            files.file("/srv/secret", 0o600, ROOT, "secret");
            let secret = files.at("/srv/secret");
            swap_upload_for_link(&files, moment, "/srv/secret", |_| None);
            let _ = upload_text(&files, "/srv/f", "new").await;
            assert_eq!(files.text("/srv/f"), "/srv/secret", "never swapped");
            assert_eq!(files.at("/srv/secret"), secret, "swapped at {moment}");
        }
    }
}

#[tokio::test]
async fn cleaning_up_after_a_swapped_upload_changes_nothing_either() {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o644, ME, "old");
    files.file("/srv/other", 0o644, ME, "other");
    let other = files.at("/srv/other");
    swap_upload_for_link(&files, "posix-rename ", "/srv/other", |request| {
        (request.starts_with("posix-rename ") || request.starts_with("remove "))
            .then_some(Answer::Refuse(StatusCode::PermissionDenied))
    });
    upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert_eq!(files.at("/srv/other"), other);
    assert_eq!(files.requests("remove"), 1, "tried, and refused");
}

/// Puts a link to `to` in the place of the upload at the first request after
/// its contents that starts with `moment`, and answers as `answer` says.
fn swap_upload_for_link(
    files: &RemoteFiles,
    moment: &'static str,
    to: &'static str,
    answer: impl Fn(&str) -> Option<Answer> + Send + 'static,
) {
    let mut temp = None;
    let mut written = false;
    files.on_request(move |request, tree| {
        if let Some(path) = request.strip_prefix("open ") {
            temp = Some(path.to_string());
        }
        written |= request.starts_with("write ");
        if written
            && request.starts_with(moment)
            && let Some(temp) = temp.take()
        {
            tree.unlink(&temp);
            tree.add_link(&temp, to);
        }
        answer(request)
    });
}

#[tokio::test]
async fn a_mode_that_cannot_be_given_back_leaves_the_file_alone() {
    for files in both_kinds() {
        files.file("/srv/run", 0o755, ME, "old");
        files.tree().can_chmod = false;
        let err = upload_text(&files, "/srv/run", "new").await.unwrap_err();
        assert!(err.contains("permissions of /srv/run"), "{err}");
        assert_eq!(files.text("/srv/run"), "old");
        assert_eq!(files.names(), ["/srv/run"]);
    }
}

#[tokio::test]
async fn a_mode_tightened_during_the_upload_is_the_one_kept() {
    for files in both_kinds() {
        files.file("/srv/f", 0o644, ME, "old");
        files.on_request(|request, tree| {
            if request.starts_with("write ") {
                tree.chmod("/srv/f", 0o600);
            }
            None
        });
        upload_text(&files, "/srv/f", "new").await.unwrap();
        assert_eq!(files.text("/srv/f"), "new");
        assert_eq!(files.mode("/srv/f"), 0o600);
    }
}

#[tokio::test]
async fn root_gives_the_file_back_to_its_owner() {
    for files in both_kinds() {
        {
            let mut tree = files.tree();
            (tree.uid, tree.gids) = (ROOT.0, vec![ROOT.1]);
        }
        files.file("/srv/tool", 0o6750, (ALICE.0, STAFF), "old");
        upload_text(&files, "/srv/tool", "new").await.unwrap();
        let tool = files.at("/srv/tool").unwrap();
        assert_eq!((tool.uid, tool.gid), (ALICE.0, STAFF));
        assert_eq!(files.mode("/srv/tool"), 0o6750);
    }
}

/// Somebody else's file, in a group the login is in: the group comes back, the
/// owner cannot, and a program that ran as that owner does not start to run as
/// whoever uploaded it.
#[tokio::test]
async fn a_group_member_gives_back_the_group_and_drops_setuid() {
    for files in both_kinds() {
        files.tree().gids.push(STAFF);
        files.file("/srv/tool", 0o6750, (ALICE.0, STAFF), "old");
        upload_text(&files, "/srv/tool", "new").await.unwrap();
        let tool = files.at("/srv/tool").unwrap();
        assert_eq!((tool.uid, tool.gid), (ME.0, STAFF));
        assert_eq!(files.mode("/srv/tool"), 0o2750);
    }
}

/// With neither to be had, the login's own group is not given what was the
/// other group's to read.
#[tokio::test]
async fn a_group_that_cannot_be_given_back_takes_its_access_with_it() {
    for files in both_kinds() {
        files.file("/srv/secret", 0o2640, (ALICE.0, STAFF), "old");
        upload_text(&files, "/srv/secret", "new").await.unwrap();
        let secret = files.at("/srv/secret").unwrap();
        assert_eq!((secret.uid, secret.gid), ME);
        assert_eq!(files.mode("/srv/secret"), 0o600);
        for temp in temps_with_contents(&files) {
            assert_eq!(temp.mode & 0o6077, 0, "{:o}", temp.mode);
        }
    }
}

#[test]
fn a_mode_loses_only_what_a_changed_owner_or_group_makes_wider() {
    for (mode, same_uid, same_gid, left) in [
        (0o6755, true, true, 0o6755),
        (0o6755, false, true, 0o2755),
        (0o6755, true, false, 0o4755),
        (0o6755, false, false, 0o755),
        (0o640, true, false, 0o600),
        (0o664, true, false, 0o644),
        // Kept from a group and not from anyone else: its members are now
        // everyone else.
        (0o604, true, false, 0o600),
    ] {
        assert_eq!(
            mode_for(mode, same_uid, same_gid),
            left,
            "{mode:o} {same_uid} {same_gid}"
        );
    }
}

#[tokio::test]
async fn a_link_stays_and_the_file_it_leads_to_is_replaced() {
    for files in both_kinds() {
        files.dir("/srv/real");
        files.dir("/srv/links");
        files.file("/srv/real/f", 0o600, ME, "old");
        files.link("/srv/links/second", "../real/f");
        files.link("/srv/links/first", "/srv/links/second");
        upload_text(&files, "/srv/links/first", "new")
            .await
            .unwrap();
        assert_eq!(files.text("/srv/real/f"), "new");
        assert_eq!(files.mode("/srv/real/f"), 0o600);
        assert_eq!(files.text("/srv/links/first"), "/srv/links/second");
        assert_eq!(files.text("/srv/links/second"), "../real/f");
        assert_eq!(files.names().len(), 5, "{:?}", files.names());
    }
}

#[tokio::test]
async fn a_link_that_leads_to_no_file_is_refused_and_stays() {
    for (link, text, says) in [
        ("/srv/dangling", "gone", "leads nowhere"),
        ("/srv/circle", "circle", "leads nowhere"),
        ("/srv/folder", "dir", "/srv/dir, which /srv/folder links to"),
    ] {
        for files in both_kinds() {
            files.dir("/srv/dir");
            files.link(link, text);
            let err = upload_text(&files, link, "new").await.unwrap_err();
            assert!(err.contains(link) && err.contains(says), "{err}");
            assert_eq!(files.text(link), text);
            assert_eq!(files.names().len(), 2, "{:?}", files.names());
            assert_eq!(files.requests("open"), 0, "nothing was sent");
        }
    }
}

/// The kernel does not follow a link that somebody else left in a shared
/// directory. Working out by hand where it leads must not get around that.
#[tokio::test]
async fn a_link_the_server_will_not_follow_is_not_followed() {
    for files in both_kinds() {
        files.file("/srv/mine", 0o600, ME, "old");
        files.link("/srv/trap", "mine");
        files.on_request(|request, _| {
            (request == "stat /srv/trap").then_some(Answer::Refuse(StatusCode::PermissionDenied))
        });
        let err = upload_text(&files, "/srv/trap", "new").await.unwrap_err();
        assert!(err.contains("cannot be followed"), "{err}");
        assert_eq!(files.text("/srv/mine"), "old");
        assert_eq!(files.text("/srv/trap"), "mine");
    }
}

#[tokio::test]
async fn posix_rename_replaces_in_one_step() {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o644, ME, "old");
    upload_text(&files, "/srv/f", "new").await.unwrap();
    assert_eq!(files.requests("posix-rename"), 1);
    assert_eq!(files.requests("rename"), 0);
    assert_eq!(files.requests("remove"), 0);
}

/// Declared by the server and then answered as unknown.
#[tokio::test]
async fn an_unsupported_posix_rename_falls_back() {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o600, ME, "old");
    files.on_request(|request, _| {
        request
            .starts_with("posix-rename ")
            .then_some(Answer::Refuse(StatusCode::OpUnsupported))
    });
    upload_text(&files, "/srv/f", "new").await.unwrap();
    assert_eq!(files.text("/srv/f"), "new");
    assert_eq!(files.mode("/srv/f"), 0o600);
    assert_eq!(files.names(), ["/srv/f"]);
}

/// A server that has the one-step rename and fails it is not asked for the
/// two-step one, which could still get as far as the delete.
#[tokio::test]
async fn a_failed_posix_rename_is_not_tried_another_way() {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o600, ME, "old");
    files.on_request(|request, _| {
        request
            .starts_with("posix-rename ")
            .then_some(Answer::Refuse(StatusCode::Failure))
    });
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("rename failed"), "{err}");
    assert_eq!(files.text("/srv/f"), "old");
    assert_eq!(files.names(), ["/srv/f"]);
    assert_eq!(files.requests("rename"), 0);
}

/// Any rename in the folder fails, as on a full disk. The status is the one a
/// file in the way gets.
#[tokio::test]
async fn a_rename_that_fails_for_another_reason_deletes_nothing() {
    for code in [StatusCode::Failure, StatusCode::PermissionDenied] {
        for files in both_kinds() {
            files.file("/srv/f", 0o600, ME, "old");
            files.on_request(move |request, _| {
                (request.starts_with("rename ") || request.starts_with("posix-rename "))
                    .then_some(Answer::Refuse(code))
            });
            let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
            assert!(err.contains("rename failed"), "{err}");
            assert_eq!(files.text("/srv/f"), "old");
            assert_eq!(files.names(), ["/srv/f"]);
            assert!(!files.tree().requests.contains(&"remove /srv/f".to_string()));
        }
    }
}

#[tokio::test]
async fn a_file_that_cannot_be_deleted_stays_and_the_upload_goes() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    files.on_request(|request, _| {
        (request == "remove /srv/f").then_some(Answer::Refuse(StatusCode::PermissionDenied))
    });
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("could not be replaced"), "{err}");
    assert_eq!(files.text("/srv/f"), "old");
    assert_eq!(files.names(), ["/srv/f"]);
}

/// What was in the way is no longer the file that was to be replaced.
#[tokio::test]
async fn something_else_in_the_way_is_not_deleted() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    files.on_request(|request, tree| {
        if request.starts_with("rename ") && request.ends_with(" /srv/f") {
            tree.unlink("/srv/f");
            tree.add_link("/srv/f", "elsewhere");
        }
        None
    });
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("rename failed"), "{err}");
    assert_eq!(files.text("/srv/f"), "elsewhere");
    assert_eq!(files.names(), ["/srv/f"]);
}

/// The temporary file is one this upload made. One that is there already is
/// somebody else's, who could read what is written to it.
#[tokio::test]
async fn an_upload_is_not_written_into_a_file_already_there() {
    for files in both_kinds() {
        files.file("/srv/f", 0o600, ME, "old");
        files.on_request(|request, tree| {
            if let Some(temp) = request.strip_prefix("open ") {
                tree.add_file(temp, 0o600, ALICE, "");
            }
            None
        });
        let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
        assert!(err.contains("open remote temp"), "{err}");
        assert_eq!(files.text("/srv/f"), "old");
        assert!(temps_with_contents(&files).is_empty());
    }
}

/// The path an error gives for the upload it left on the server.
fn kept_upload(err: &str) -> String {
    let (_, path) = err.rsplit_once(" as ").expect("the error names a path");
    path.to_string()
}

#[tokio::test]
async fn an_upload_that_is_the_only_copy_is_kept_and_named() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    let mut deleted = false;
    files.on_request(move |request, _| {
        deleted |= request == "remove /srv/f";
        (deleted && request.starts_with("rename ")).then_some(Answer::Refuse(StatusCode::Failure))
    });
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("/srv/f was deleted"), "{err}");
    let kept = kept_upload(&err);
    assert_eq!(files.names(), [kept.as_str()]);
    assert_eq!(files.text(&kept), "new");
    assert_eq!(files.mode(&kept), 0o600);
}

/// The rename may have been done and only its answer lost.
#[tokio::test]
async fn a_last_rename_that_is_never_answered_names_both_places() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    let mut deleted = false;
    files.on_request(move |request, _| {
        deleted |= request == "remove /srv/f";
        (deleted && request.starts_with("rename ")).then_some(Answer::Silence)
    });
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("did not say whether"), "{err}");
    let kept = kept_upload(&err);
    assert_eq!(files.text(&kept), "new");
    assert!(err.contains(&format!("as /srv/f or as {kept}")), "{err}");
}

/// Reported as cancelled, nobody would be told where the only copy is.
#[tokio::test]
async fn a_cancel_does_not_hide_where_the_only_copy_is() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("local");
    std::fs::write(&local, "new").unwrap();
    let (sftp, _sshd) = session(&files).await;
    let spec = SftpTransferSpec {
        pane_id: 1,
        kind: SftpTransferKind::Upload,
        local,
        remote: "/srv/f".to_string(),
        recursive: false,
        keep_existing: false,
    };
    let transfer = transfer(sftp, &spec);
    let job = Arc::clone(&transfer.job);
    let cancelled = Arc::clone(&job);
    let mut deleted = false;
    files.on_request(move |request, _| {
        if request == "remove /srv/f" {
            deleted = true;
            cancelled.cancel();
        }
        (deleted && request.starts_with("rename ")).then_some(Answer::Refuse(StatusCode::Failure))
    });
    run_transfer(transfer, spec).await;
    let end = job.snapshot();
    assert_eq!(end.state, SftpJobState::Error);
    assert_eq!(files.text(&kept_upload(&end.error.unwrap())), "new");
}

/// The link goes down with the delete on its way: whether the file is gone is
/// not known, so the upload is not called spare.
#[tokio::test]
async fn a_delete_that_is_never_answered_names_the_upload_too() {
    let files = RemoteFiles::new();
    files.tree().posix_rename = false;
    files.file("/srv/f", 0o600, ME, "old");
    files.on_request(|request, _| (request == "remove /srv/f").then_some(Answer::Silence));
    let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert!(err.contains("did not say whether"), "{err}");
    assert_eq!(files.text(&kept_upload(&err)), "new");
}

#[tokio::test]
async fn a_new_file_is_made_the_way_the_server_makes_them() {
    for files in both_kinds() {
        upload_text(&files, "/srv/new", "text").await.unwrap();
        assert_eq!(files.text("/srv/new"), "text");
        assert_eq!(files.mode("/srv/new"), 0o644);
        assert_eq!(files.names(), ["/srv/new"]);
        assert_eq!(files.requests("setstat"), 0);
    }
}

#[tokio::test]
async fn a_file_that_turns_up_during_the_upload_is_left_alone() {
    for files in both_kinds() {
        files.on_request(|request, tree| {
            if request.starts_with("write ") {
                tree.add_file("/srv/new", 0o600, ALICE, "theirs");
            }
            None
        });
        let err = upload_text(&files, "/srv/new", "mine").await.unwrap_err();
        assert!(err.contains("appeared during the upload"), "{err}");
        assert_eq!(files.text("/srv/new"), "theirs");
        assert_eq!(files.names(), ["/srv/new"]);
    }
}

#[tokio::test]
async fn a_file_that_goes_away_during_the_upload_is_written_with_its_mode() {
    for files in both_kinds() {
        files.file("/srv/f", 0o600, ME, "old");
        files.on_request(|request, tree| {
            if request.starts_with("write ") {
                tree.unlink("/srv/f");
            }
            None
        });
        upload_text(&files, "/srv/f", "new").await.unwrap();
        assert_eq!(files.text("/srv/f"), "new");
        assert_eq!(files.mode("/srv/f"), 0o600);
        assert_eq!(files.names(), ["/srv/f"]);
    }
}

#[tokio::test]
async fn a_file_that_becomes_a_link_during_the_upload_is_left_alone() {
    for files in both_kinds() {
        files.file("/srv/f", 0o600, ME, "old");
        files.on_request(|request, tree| {
            if request.starts_with("write ") {
                tree.unlink("/srv/f");
                tree.add_link("/srv/f", "elsewhere");
            }
            None
        });
        let err = upload_text(&files, "/srv/f", "new").await.unwrap_err();
        assert!(err.contains("no longer a regular file"), "{err}");
        assert_eq!(files.text("/srv/f"), "elsewhere");
        assert_eq!(files.names(), ["/srv/f"]);
    }
}

#[tokio::test]
async fn a_file_does_not_replace_a_folder() {
    for files in both_kinds() {
        files.dir("/srv/dir");
        let err = upload_text(&files, "/srv/dir", "new").await.unwrap_err();
        assert!(err.contains("/srv/dir is a folder"), "{err}");
        assert_eq!(files.names(), ["/srv/dir"]);
        assert_eq!(files.requests("open"), 0, "nothing was sent");
    }
}

/// A pipe or a device would be gone, and a plain file in its place.
#[tokio::test]
async fn a_file_does_not_replace_something_that_is_no_file() {
    for files in both_kinds() {
        files.pipe("/srv/pipe");
        let err = upload_text(&files, "/srv/pipe", "new").await.unwrap_err();
        assert!(err.contains("/srv/pipe is not a regular file"), "{err}");
        assert_eq!(files.names(), ["/srv/pipe"]);
    }
}

/// A folder of one file, `inner/f`, and an empty one.
fn local_folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("up/inner")).unwrap();
    std::fs::write(dir.path().join("up/inner/f"), "new").unwrap();
    std::fs::create_dir_all(dir.path().join("empty")).unwrap();
    dir
}

#[tokio::test]
async fn a_folder_is_merged_into_the_one_there() {
    for files in both_kinds() {
        files.dir("/srv/up");
        files.dir("/srv/up/inner");
        files.file("/srv/up/inner/f", 0o600, ME, "old");
        files.file("/srv/up/inner/other", 0o644, ME, "stays");
        let local = local_folder();
        upload_path(&files, &local.path().join("up"), "/srv/up")
            .await
            .unwrap();
        assert_eq!(files.text("/srv/up/inner/f"), "new");
        assert_eq!(files.mode("/srv/up/inner/f"), 0o600);
        assert_eq!(files.text("/srv/up/inner/other"), "stays");
        assert_eq!(files.names().len(), 4, "{:?}", files.names());
    }
}

/// Nothing says that what is there is a folder, nor that it is not.
#[tokio::test]
async fn a_folder_is_merged_where_the_server_tells_no_types() {
    for files in both_kinds() {
        files.tree().tells_modes = false;
        files.dir("/srv/up");
        files.file("/srv/up/other", 0o644, ME, "stays");
        let local = local_folder();
        upload_path(&files, &local.path().join("up"), "/srv/up")
            .await
            .unwrap();
        assert_eq!(files.text("/srv/up/inner/f"), "new");
        assert_eq!(files.text("/srv/up/other"), "stays");
    }
}

/// An empty folder had nothing in it to fail on, and was reported as uploaded.
#[tokio::test]
async fn a_folder_does_not_replace_a_file() {
    for files in both_kinds() {
        files.file("/srv/f", 0o600, ME, "old");
        let local = local_folder();
        for folder in ["up", "empty"] {
            let err = upload_path(&files, &local.path().join(folder), "/srv/f")
                .await
                .unwrap_err();
            assert!(err.contains("/srv/f is not a folder"), "{err}");
        }
        assert_eq!(files.text("/srv/f"), "old");
    }
}

#[tokio::test]
async fn a_cancelled_upload_leaves_the_file_and_nothing_beside_it() {
    for files in both_kinds() {
        files.file("/srv/f", 0o600, ME, "old");
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        // More than the library sends before it waits for an answer, so the
        // cancel at the first write is seen with some of it still to go.
        std::fs::write(&local, vec![b'x'; CHUNK * 8]).unwrap();
        let (sftp, _sshd) = session(&files).await;
        let spec = SftpTransferSpec {
            pane_id: 1,
            kind: SftpTransferKind::Upload,
            local,
            remote: "/srv/f".to_string(),
            recursive: false,
            keep_existing: false,
        };
        let transfer = transfer(sftp, &spec);
        let job = Arc::clone(&transfer.job);
        let cancelled = Arc::clone(&job);
        files.on_request(move |request, _| {
            if request.starts_with("write ") {
                cancelled.cancel();
            }
            None
        });
        run_transfer(transfer, spec).await;
        assert_eq!(job.snapshot().state, SftpJobState::Cancelled);
        assert_eq!(files.text("/srv/f"), "old");
        assert_eq!(files.names(), ["/srv/f"]);
    }
}

/// Windows will not delete a read-only file, and an upload is one once it has
/// the mode of the file it was to replace.
#[tokio::test]
async fn a_read_only_upload_is_cleaned_up_where_that_takes_a_chmod() {
    let files = RemoteFiles::new();
    files.file("/srv/f", 0o444, ME, "old");
    files.on_request(|request, tree| {
        let read_only = tree.temps.last().is_some_and(|temp| temp.mode & 0o200 == 0);
        let refused =
            request.starts_with("posix-rename ") || (request.starts_with("remove ") && read_only);
        refused.then_some(Answer::Refuse(StatusCode::PermissionDenied))
    });
    upload_text(&files, "/srv/f", "new").await.unwrap_err();
    assert_eq!(files.names(), ["/srv/f"]);
    assert_eq!(files.text("/srv/f"), "old");
}

/// Takes a byte or a few at a time, as a channel with a small window does.
struct Trickle {
    out: Vec<u8>,
    at_once: usize,
}

impl tokio::io::AsyncWrite for Trickle {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let n = data.len().min(self.at_once);
        self.out.extend_from_slice(&data[..n]);
        std::task::Poll::Ready(Ok(n))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

fn packet(kind: u8, id: u32, strings: &[&str], tail: &[u8]) -> Vec<u8> {
    let mut body = vec![kind];
    body.extend_from_slice(&id.to_be_bytes());
    for s in strings {
        body.extend_from_slice(&(s.len() as u32).to_be_bytes());
        body.extend_from_slice(s.as_bytes());
    }
    body.extend_from_slice(tail);
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.append(&mut body);
    out
}

#[tokio::test]
async fn only_a_marked_rename_goes_out_as_something_else() {
    let marked_to = format!("{POSIX_RENAME_MARK}/b");
    let marked = packet(SSH_FXP_RENAME, 7, &["/a", &marked_to], b"");
    let plain = packet(SSH_FXP_RENAME, 8, &["/a", "/b"], b"");
    // A write whose contents are a marked rename, however it is cut up.
    let write = packet(6, 9, &["handle"], &marked);
    let posix = packet(SSH_FXP_EXTENDED, 7, &[POSIX_RENAME, "/a", "/b"], b"");

    for at_once in [1, 5, write.len() - marked.len(), usize::MAX] {
        let mut wire = PosixRenameRequests::new(Trickle {
            out: Vec::new(),
            at_once,
        });
        for sent in [&write, &marked, &plain, &marked] {
            wire.write_all(sent).await.unwrap();
        }
        let expected = [&write[..], &posix, &plain, &posix].concat();
        assert_eq!(wire.inner.out, expected, "{at_once} at a time");
    }
}

#[tokio::test]
async fn the_version_reply_says_whether_posix_rename_is_there() {
    let reply = |pairs: &[(&str, &str)]| {
        let strings: Vec<&str> = pairs.iter().flat_map(|(n, v)| [*n, *v]).collect();
        packet(SSH_FXP_VERSION, 3, &strings, b"")
    };
    for (pairs, declared) in [
        (&[][..], false),
        (&[("fstatvfs@openssh.com", "2")], false),
        (&[("a@b", "1"), (POSIX_RENAME, "1")], true),
        (&[(POSIX_RENAME, "1"), ("a@b", "1")], true),
        (&[(POSIX_RENAME, "2")], false),
    ] {
        // The rest of the reply can come after its first bytes, and what
        // follows the reply is passed on with it.
        let (near, mut far) = tokio::io::duplex(1024);
        let (verdict, _rejected) = tokio::sync::oneshot::channel();
        let mut probe = FirstPacketProbe::new(near, verdict);
        let sent = [&reply(pairs)[..], b"after"].concat();
        let writer = async {
            for part in sent.chunks(6) {
                far.write_all(part).await.unwrap();
                tokio::task::yield_now().await;
            }
        };
        let mut got = vec![0u8; sent.len()];
        let (_, read) = tokio::join!(writer, probe.read_exact(&mut got));
        read.unwrap();
        assert_eq!(got, sent);
        assert_eq!(
            probe.posix_rename.load(Ordering::SeqCst),
            declared,
            "{pairs:?}"
        );
    }
}
