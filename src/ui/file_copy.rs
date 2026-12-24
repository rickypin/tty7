//! Copying dropped files into a directory of the Files panel's tree.
//!
//! The panel has always been a drag *source* — a row can be dragged into a
//! terminal to insert its path. This is the other direction: whatever the
//! desktop (or another row) drops on the tree gets copied into the directory
//! under the cursor.
//!
//! Everything here runs on a `HostOps` worker thread, never on the UI thread,
//! and the destination is reached through the [`Host`] the tree is listing —
//! which is this machine for a local workspace and the far end of a control
//! connection for a remote one. The *sources* are always local paths: a file
//! drop from the desktop can only name files on the desktop's own machine.

use std::io;
use std::path::{Path, PathBuf};

use crate::core::regular_file;
use crate::ui::host_ops::{Host, explain_io};
use crate::ui::i18n::{L10nKey, t, t_fmt};
use tty7_core::daemon::control::Unanswered;

/// How deep a dropped folder is followed before the copy gives up.
///
/// `metadata` follows symlinks, which is what makes a dropped alias copy the
/// thing it points at rather than a broken link — and what makes a link back
/// up its own tree an infinite walk. This is the floor that walk stops on.
const MAX_DEPTH: usize = 64;

/// Ceiling on one file copied to a host that is not this machine.
///
/// `write_file` puts the whole file in a single control frame, alongside the
/// JSON naming the path, and the frame as a whole has to fit in `MAX_FRAME`.
/// The megabyte of slack is for that JSON and the framing around it.
pub(crate) const REMOTE_FILE_MAX: u64 = (crate::daemon::protocol::MAX_FRAME - 1024 * 1024) as u64;

/// How many working names beside a destination are tried before a replacement
/// gives up.
///
/// The first choice is normally free. It is not free when a copy was killed
/// outright and left its half-written tree behind, and — the reason these are
/// probed rather than cleared out of the way — it is not free when the name
/// happens to belong to a file of somebody's own.
const WORKING_NAME_TRIES: usize = 16;

/// What one drop did, in the terms the panel has to answer in: rows to
/// refresh, names to ask about, failures to report.
#[derive(Default)]
pub(crate) struct DropReport {
    pub copied: Vec<String>,
    /// Names that already exist in the destination. Non-empty only when nobody
    /// has been asked about any yet, and then nothing at all was written —
    /// the answer to "replace?" governs every name in the drop, so a half-done
    /// copy would have to be undone to honour a "no".
    pub conflicts: Vec<String>,
    pub errors: Vec<(String, io::Error)>,
    /// Copies nobody can say were made or not, with what there is to say: the
    /// machine was asked for them and gave no answer.
    pub unknown: Vec<(String, String)>,
    /// A sentence for each name in the directory that something may be left
    /// under which nobody would know to look for.
    pub left: Vec<String>,
}

impl DropReport {
    /// What there is to say when `first` is said of one of the copies: that,
    /// and what the others may have left behind.
    pub(crate) fn told(&self, first: String) -> String {
        let mut told = vec![first];
        for left in &self.left {
            if !told.contains(left) {
                told.push(left.clone());
            }
        }
        told.join("\n")
    }

    /// Whether the directory can look other than it did.
    pub(crate) fn may_have_written(&self) -> bool {
        !(self.copied.is_empty() && self.errors.is_empty() && self.unknown.is_empty())
    }

    fn fail(&mut self, name: &str, message: String) {
        self.errors
            .push((name.to_string(), io::Error::other(message)));
    }
}

/// Why a copy is not known to be in place.
enum Failure {
    /// It is not.
    NotDone(io::Error),
    /// It may be. This is what there is to say about it.
    NotKnown(String),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::NotDone(e)
    }
}

/// The error of a copy that stopped at a step, with `more` to come after it or
/// not. If there was more, it does not matter whether that step was made: not
/// all of the copy is there.
fn stopped(e: io::Error, more: bool) -> io::Error {
    match more && Unanswered::is(&e) {
        true => e.kind().into(),
        false => e,
    }
}

/// For a copy that was not made because of `e`: with no answer to whether its
/// name is taken, there may be something to ask about.
fn not_looked(e: &io::Error) -> io::Error {
    io::Error::other(t_fmt(
        L10nKey::FileDropNotLooked,
        &[("why", &explain_io(e))],
    ))
}

/// Copy `sources` into `dir` on `host`.
///
/// Two passes: name and vet every source first, then write. That is what lets
/// the panel ask about name collisions before anything has been overwritten.
///
/// `agreed` is what came of that: the names that are to be replaced, or `None`
/// when nobody has been asked. Nothing else that is there is replaced, whether
/// it has come since or could not be found out about the first time.
pub(crate) fn copy_into_dir(
    host: &dyn Host,
    sources: &[PathBuf],
    dir: &Path,
    agreed: Option<&[String]>,
) -> DropReport {
    let mut report = DropReport::default();
    let mut planned: Vec<(PathBuf, PathBuf, String)> = Vec::new();

    for src in sources {
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().to_string()) else {
            // A root directory, or a path ending in `..`: nothing to name the
            // copy after.
            continue;
        };
        // A row dropped back where it already is: on the folder holding it, or
        // — since every row is both a drag source and a drop target — on
        // itself, which is where an abandoned drag lands. Both are misses, and
        // a miss is not worth a notification.
        if src.parent() == Some(dir) || dir == src {
            continue;
        }
        if dir.starts_with(src) {
            report.fail(&name, t(L10nKey::FileDropIntoItself).to_string());
            continue;
        }
        // The drag carries whatever `on_drag` put in it, and a row of a remote
        // tree carries a path on the *far* machine. Reading it here would
        // either fail or, worse, find a local file of the same name.
        if !src.exists() {
            report.fail(&name, t(L10nKey::FileDropNotHere).to_string());
            continue;
        }
        let dest = host.join(dir, &name);
        // Two sources of one drop can carry the same name: `~/a/notes.md` and
        // `~/b/notes.md` dragged in together. Nothing in the destination
        // objects to either of them, so neither is a conflict — they collide
        // with each other, and the second would be written straight over the
        // first with the panel reporting both as copied. One name is one file:
        // the first claim on it stands, and the rest are refused out loud
        // rather than allowed to eat it.
        if planned.iter().any(|(_, taken, _)| *taken == dest) {
            report.fail(&name, t(L10nKey::FileDropNameTaken).to_string());
            continue;
        }
        // Only ever on the pass that asks. `conflicts` is what re-opens the
        // "replace?" dialog, so filling it on the pass that carries the answer
        // asks the same question a second time — and because the panel reports
        // conflicts *or* errors and never both, it also swallows every error
        // that pass produced, including a replacement that failed.
        if agreed.is_none() {
            match host.exists(&dest) {
                Ok(true) => report.conflicts.push(name.clone()),
                Ok(false) => {}
                Err(e) => {
                    report.errors.push((name, not_looked(&e)));
                    continue;
                }
            }
        }
        planned.push((src.clone(), dest, name));
    }

    if !report.conflicts.is_empty() {
        return report;
    }

    for (src, dest, name) in planned {
        // Replace rather than merge: a folder dropped onto a folder of the
        // same name should end up as what was dropped, not as the union of the
        // two, which is what writing into it one file at a time would leave.
        //
        // What is already there is not cleared away to make room, though. A
        // copy can fail halfway — a full disk, a control connection that drops
        // mid-tree — and clearing the way first is what turns that into a
        // destination holding neither the old thing nor a whole new one. The
        // copy lands beside it instead, and only takes its place once it is
        // whole.
        let agreed = agreed.is_some_and(|names| names.contains(&name));
        let left = &mut report.left;
        let done = match host.exists(&dest) {
            Ok(true) if agreed => copy_over(host, &src, dir, &dest, &name, true, left),
            Ok(true) => Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            // A file can be on its way to another machine for minutes. What has
            // come to be there by then is not replaced by a rename, but is by
            // the file itself.
            Ok(false) if !host.id().is_local() && matches!(file_len(&src), Ok(Some(_))) => {
                copy_over(host, &src, dir, &dest, &name, false, left)
            }
            Ok(false) => copy_tree(host, &src, &dest, 0).map_err(|e| match Unanswered::is(&e) {
                true => Failure::NotKnown(t(L10nKey::ChangeUnknownBody).to_string()),
                false => Failure::NotDone(e),
            }),
            Err(e) => Err(not_looked(&e).into()),
        };
        match done {
            Ok(()) => report.copied.push(name),
            Err(Failure::NotDone(e)) if e.kind() == io::ErrorKind::AlreadyExists && !agreed => {
                report.fail(&name, t(L10nKey::FileDropTaken).to_string());
            }
            Err(Failure::NotDone(e)) => report.errors.push((name, e)),
            Err(Failure::NotKnown(what)) => report.unknown.push((name, what)),
        }
    }
    report
}

/// Copy `src` to `dest` by way of a name beside it: onto the `old` that is
/// already there, without `dest` ever being the thing that is missing, or where
/// there is nothing, without replacing what comes to be there meanwhile.
///
/// Three steps, the second only for an `old`, and what was there survives all
/// of them: the copy lands on a working name beside it, the old thing is moved
/// aside rather than removed, and a rename — one metadata operation, not a tree
/// walk — puts the new copy in its place. A failure anywhere puts the old thing
/// back, and in the one case where even that fails it is still on disk under the
/// name it was moved to — which the panel is told, so it is a name somebody can
/// find rather than one they have to go looking for.
///
/// A rename that gets no answer may still happen, after anything that is done
/// about it here. So nothing is, and the panel is told the names.
///
/// What may be left beside `dest` when this is over goes into `left`.
fn copy_over(
    host: &dyn Host,
    src: &Path,
    dir: &Path,
    dest: &Path,
    name: &str,
    old: bool,
    left: &mut Vec<String>,
) -> Result<(), Failure> {
    // A name of its own each time. What was sent to one can still be written
    // there after the copy was given up, and would then be in the next one.
    let id = uuid::Uuid::new_v4().simple().to_string();
    let tag = format!("partial-{}", &id[..8]);
    let (staged, staged_name) = free_name_beside(host, dir, &tag, name)?;
    let maybe_left = |name: &str| t_fmt(L10nKey::FileDropMaybeLeft, &[("name", name)]);
    // `late` if it can still be written after it was cleared away.
    let clear_staged = |left: &mut Vec<String>, late: bool| {
        let gone = match host.remove(&staged, true) {
            Ok(()) => true,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        if late || !gone {
            left.push(maybe_left(&staged_name));
        }
    };
    if let Err(e) = copy_tree(host, src, &staged, 0) {
        // By its kind, since `stopped` takes the mark away.
        let late = matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset
        );
        clear_staged(left, late);
        return Err(stopped(e, true).into());
    }
    if !old {
        return host.rename(&staged, dest).map_err(|e| {
            if Unanswered::is(&e) {
                left.push(maybe_left(&staged_name));
                return Failure::NotKnown(t(L10nKey::ChangeUnknownBody).to_string());
            }
            clear_staged(left, false);
            e.into()
        });
    }
    let (aside, aside_name) = match free_name_beside(host, dir, "replaced", name) {
        Ok(aside) => aside,
        Err(e) => {
            clear_staged(left, false);
            return Err(e.into());
        }
    };
    let maybe_aside = |left: &mut Vec<String>| {
        let what = t_fmt(L10nKey::FileDropMaybeAside, &[("name", &aside_name)]);
        left.push(what.clone());
        Failure::NotDone(io::Error::other(what))
    };
    if let Err(e) = host.rename(dest, &aside) {
        clear_staged(left, false);
        return Err(match Unanswered::is(&e) {
            true => maybe_aside(left),
            false => e.into(),
        });
    }
    if let Err(e) = host.rename(&staged, dest) {
        if Unanswered::is(&e) {
            let what = t_fmt(
                L10nKey::FileDropUnknownAside,
                &[("name", &aside_name), ("staged", &staged_name)],
            );
            left.push(what.clone());
            return Err(Failure::NotKnown(what));
        }
        clear_staged(left, false);
        if let Err(back) = host.rename(&aside, dest) {
            // Both renames are one control round trip each on a remote host, so
            // a link that drops between them lands here. Nothing is lost, but
            // it is under a name nobody chose — which is only better than lost
            // if the panel says so rather than the log.
            log::warn!(
                "{} could not be put back after a failed replacement and is at {}: {back}",
                dest.display(),
                aside.display()
            );
            if Unanswered::is(&back) {
                return Err(maybe_aside(left));
            }
            let what = t_fmt(L10nKey::FileDropLeftAside, &[("name", &aside_name)]);
            left.push(what.clone());
            return Err(io::Error::other(what).into());
        }
        return Err(e.into());
    }
    if let Err(e) = host.remove(&aside, true) {
        // The copy is in place and the drop succeeded; all that is left is the
        // old thing under a name nobody asked for.
        log::warn!(
            "{} outlived the copy that replaced it: {e}",
            aside.display()
        );
        left.push(maybe_left(&aside_name));
    }
    Ok(())
}

/// A name in `dir` that nothing is using yet, for a copy to land on before it
/// takes the destination's place. Returned with the bare name as well as the
/// path, because the one message that has to name it is a sentence in the
/// panel, where a whole path — on a remote host, someone else's whole path —
/// is not what the sentence wants.
///
/// The leading dot keeps the working copy out of the way of a tree that hides
/// dotfiles, and the tag says what it is to anyone who finds one that outlived
/// the copy that made it.
fn free_name_beside(
    host: &dyn Host,
    dir: &Path,
    tag: &str,
    name: &str,
) -> io::Result<(PathBuf, String)> {
    // Few file systems take a name of more than 255 bytes, and it can have that
    // many by itself.
    let name = &name[..name.floor_char_boundary(200)];
    for n in 0..WORKING_NAME_TRIES {
        let candidate = match n {
            0 => format!(".tty7-{tag}-{name}"),
            n => format!(".tty7-{tag}-{n}-{name}"),
        };
        let path = host.join(dir, &candidate);
        if !host.exists(&path)? {
            return Ok((path, candidate));
        }
    }
    Err(io::Error::other(
        t(L10nKey::FileDropNoWorkingName).to_string(),
    ))
}

/// The length of a file to copy, and `None` for a folder.
fn file_len(src: &Path) -> io::Result<Option<u64>> {
    let meta = std::fs::metadata(src)?;
    if meta.is_dir() {
        return Ok(None);
    }
    regular_file::refuse_special(src, &meta)?;
    Ok(Some(meta.len()))
}

fn copy_tree(host: &dyn Host, src: &Path, dest: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(io::Error::other(t_fmt(
            L10nKey::FileDropTooDeep,
            &[("n", &MAX_DEPTH.to_string())],
        )));
    }
    if let Some(len) = file_len(src)? {
        return copy_file(host, src, dest, len);
    }
    // One that is there already is somebody else's, and not to be added to.
    let made = host.create_dir(dest, depth > 0);
    let left = std::fs::read_dir(src).map(Iterator::peekable);
    if let Err(e) = made {
        // One that cannot be read has something in it, for all that is known.
        let more = left.map_or(true, |mut left| left.peek().is_some());
        return Err(stopped(e, more));
    }
    let mut left = left?;
    while let Some(entry) = left.next() {
        let entry = entry?;
        let name = entry.file_name();
        // `Host::join` builds paths out of `&str`, so a name that is not UTF-8
        // would land under a lossy spelling of itself. Locally there is no
        // reason to go through it at all; over the wire the path is a String
        // either way, and lossy is the best that can be done.
        let child = match host.id().is_local() {
            true => dest.join(&name),
            false => host.join(dest, &name.to_string_lossy()),
        };
        copy_tree(host, &entry.path(), &child, depth + 1)
            .map_err(|e| stopped(e, left.peek().is_some()))?;
    }
    Ok(())
}

fn copy_file(host: &dyn Host, src: &Path, dest: &Path, len: u64) -> io::Result<()> {
    // One syscall path locally, and the one that keeps the mode bits:
    // `write_file` would drop the executable bit off every script copied in.
    if host.id().is_local() {
        // Except onto a WSL share: `fs::copy` is `CopyFileEx` on Windows, which
        // brings a downloaded file's `Zone.Identifier` stream along, and the
        // share keeps that as a second file beside the first (#942). The
        // distro has no use for the mark, and Linux mode bits are the share's
        // to pick anyway, so only the contents go.
        if tty7_core::host::local::is_wsl_share(dest) {
            let mut from = std::fs::File::open(src)?;
            let mut to = std::fs::File::create(dest)?;
            io::copy(&mut from, &mut to)?;
            return Ok(());
        }
        std::fs::copy(src, dest)?;
        return Ok(());
    }
    let too_large = || {
        io::Error::other(t_fmt(
            L10nKey::FileDropTooLarge,
            &[("limit", &(REMOTE_FILE_MAX / (1024 * 1024)).to_string())],
        ))
    };
    if len > REMOTE_FILE_MAX {
        return Err(too_large());
    }
    // `len` is from before: the file may have grown since, or be one of those
    // under `/proc` that never say how long they are.
    let bytes = regular_file::read(src, REMOTE_FILE_MAX).map_err(|e| match e.kind() {
        io::ErrorKind::FileTooLarge => too_large(),
        _ => e,
    })?;
    host.write_file(dest, &bytes)?;
    Ok(())
}

/// Fetch `src` from `host` into a new file in the local directory `dir`.
///
/// The counterpart of a drop, for the direction a drop cannot go: the tree's
/// rows name files on the host, and this is how one comes back to this
/// machine. Named the way the SFTP panel's Download names things — the remote
/// name, numbered rather than written over when it is taken.
///
/// `max` is the ceiling on the file; over it, nothing is transferred. For a
/// remote host that is [`REMOTE_FILE_MAX`], since `read_file` answers in a
/// single control frame just as `write_file` asks in one.
pub(crate) fn download_file(
    host: &dyn Host,
    src: &Path,
    dir: &Path,
    max: u64,
) -> io::Result<PathBuf> {
    use std::io::Write as _;

    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    // A remote name is whatever the far side's filesystem allows, which can be
    // a path on this one.
    if !crate::daemon::ssh::sftp::safe_local_name(&name) {
        return Err(io::Error::other(t_fmt(
            L10nKey::SftpErrorUnsafeRemoteName,
            &[("name", &format!("{name:?}"))],
        )));
    }
    let meta = host.stat(src)?;
    if meta.is_dir {
        return Err(io::Error::from(io::ErrorKind::IsADirectory));
    }
    // Asked up front so the answer is the limit, not whatever the far end
    // says when `read_file` refuses — and so nothing crosses the wire first.
    if meta.len > max {
        return Err(io::Error::other(t_fmt(
            L10nKey::FileTreeDownloadTooLarge,
            &[("limit", &(max / (1024 * 1024)).to_string())],
        )));
    }
    let bytes = host.read_file(src, max)?;
    std::fs::create_dir_all(dir)?;
    // The name is chosen only once the bytes are here, and taken with
    // `create_new`: two downloads of the same file racing each other each get
    // their own number instead of one landing on the other.
    for _ in 0..WORKING_NAME_TRIES {
        let Some(dest) = crate::ui::sftp::free_local_path(dir, &name, &Default::default()) else {
            break;
        };
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = file.write_all(&bytes) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err(e);
        }
        return Ok(dest);
    }
    Err(io::Error::other(t_fmt(
        L10nKey::SftpErrorNoFreeLocalName,
        &[("name", &name)],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tty7_core::host::local::LocalHost;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tty7-drop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    /// The working files a replacement makes, and is supposed to take away
    /// again whichever way it ends.
    fn leavings(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with(".tty7-"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_dropped_file_lands_in_the_directory_it_was_dropped_on() {
        let root = scratch("one-file");
        let src = root.join("from/note.txt");
        write(&src, "hello");
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let report = copy_into_dir(&*LocalHost::shared(), &[src], &dest_dir, None);

        assert_eq!(report.copied, vec!["note.txt".to_string()]);
        assert!(report.errors.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("note.txt")).unwrap(),
            "hello"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_pipe_is_an_error_and_not_a_wait() {
        let root = scratch("pipe");
        let src = root.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&src).status();
        assert!(made.unwrap().success());
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(copy_into_dir(
                &*LocalHost::shared(),
                &[src],
                &dest_dir,
                None,
            ))
        });
        let report = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the copy waited for somebody to write to the pipe");

        assert!(report.copied.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].1.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_dropped_folder_brings_everything_under_it() {
        let root = scratch("folder");
        write(&root.join("from/pkg/a.txt"), "a");
        write(&root.join("from/pkg/deep/b.txt"), "b");
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[root.join("from/pkg")],
            &dest_dir,
            None,
        );

        assert_eq!(report.copied, vec!["pkg".to_string()]);
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("pkg/deep/b.txt")).unwrap(),
            "b"
        );
    }

    #[test]
    fn an_executable_stays_executable() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let root = scratch("mode");
            let src = root.join("from/run.sh");
            write(&src, "#!/bin/sh\n");
            std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
            let dest_dir = root.join("into");
            std::fs::create_dir_all(&dest_dir).unwrap();

            copy_into_dir(&*LocalHost::shared(), &[src], &dest_dir, None);

            let mode = std::fs::metadata(dest_dir.join("run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "the executable bit did not survive");
        }
    }

    #[test]
    fn a_name_already_there_is_reported_and_nothing_is_written() {
        let root = scratch("conflict");
        let src = root.join("from/note.txt");
        write(&src, "new");
        let dest_dir = root.join("into");
        write(&dest_dir.join("note.txt"), "old");
        let other = root.join("from/fresh.txt");
        write(&other, "fresh");

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[src.clone(), other],
            &dest_dir,
            None,
        );

        assert_eq!(report.conflicts, vec!["note.txt".to_string()]);
        assert!(
            report.copied.is_empty(),
            "the answer governs the whole drop"
        );
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("note.txt")).unwrap(),
            "old"
        );
        assert!(!dest_dir.join("fresh.txt").exists());
    }

    #[test]
    fn replacing_a_folder_leaves_what_was_dropped_and_not_the_union() {
        let root = scratch("replace");
        write(&root.join("from/pkg/new.txt"), "new");
        let dest_dir = root.join("into");
        write(&dest_dir.join("pkg/stale.txt"), "stale");

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[root.join("from/pkg")],
            &dest_dir,
            Some(&["pkg".to_string()]),
        );

        assert_eq!(report.copied, vec!["pkg".to_string()]);
        assert!(dest_dir.join("pkg/new.txt").exists());
        assert!(
            !dest_dir.join("pkg/stale.txt").exists(),
            "replacing a folder must not merge into it"
        );
    }

    #[test]
    fn two_dropped_items_of_the_same_name_do_not_land_on_top_of_each_other() {
        let root = scratch("same-name");
        let first = root.join("from/a/notes.md");
        let second = root.join("from/b/notes.md");
        write(&first, "first");
        write(&second, "second");
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let report = copy_into_dir(&*LocalHost::shared(), &[first, second], &dest_dir, None);

        assert_eq!(report.copied, vec!["notes.md".to_string()]);
        assert_eq!(
            report.errors.len(),
            1,
            "the one that could not be written has to be said out loud"
        );
        assert_eq!(report.errors[0].0, "notes.md");
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("notes.md")).unwrap(),
            "first",
            "the first claim on the name stands"
        );
    }

    #[test]
    fn the_pass_that_carries_the_answer_does_not_ask_again() {
        let root = scratch("no-re-ask");
        let src = root.join("from/note.txt");
        write(&src, "new");
        let dest_dir = root.join("into");
        write(&dest_dir.join("note.txt"), "old");

        let asked = copy_into_dir(&*LocalHost::shared(), &[src.clone()], &dest_dir, None);
        assert_eq!(asked.conflicts, vec!["note.txt".to_string()]);

        let answered = copy_into_dir(
            &*LocalHost::shared(),
            &[src],
            &dest_dir,
            Some(&asked.conflicts),
        );

        assert_eq!(answered.copied, vec!["note.txt".to_string()]);
        assert!(
            answered.conflicts.is_empty(),
            "the question was already answered: asking it again re-opens the dialog, \
             and the panel reports conflicts instead of errors, so it also hides \
             whatever went wrong on this pass"
        );
    }

    #[test]
    fn a_finished_replacement_leaves_no_working_files_behind() {
        let root = scratch("replace-clean");
        let src = root.join("from/note.txt");
        write(&src, "new");
        let dest_dir = root.join("into");
        write(&dest_dir.join("note.txt"), "old");

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[src],
            &dest_dir,
            Some(&["note.txt".to_string()]),
        );

        assert_eq!(report.copied, vec!["note.txt".to_string()]);
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("note.txt")).unwrap(),
            "new"
        );
        assert!(
            leavings(&dest_dir).is_empty(),
            "the replacement left its working files behind: {:?}",
            leavings(&dest_dir)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_replacement_that_fails_partway_leaves_what_was_there() {
        let root = scratch("replace-fails");
        // A walk that cannot finish: the copy gets deep enough to have written
        // part of itself before it gives up, which is the shape of the full
        // disk and the dropped connection this path exists for.
        let src = root.join("from/pkg");
        write(&src.join("a.txt"), "a");
        std::os::unix::fs::symlink(&src, src.join("loop")).unwrap();
        let dest_dir = root.join("into");
        write(&dest_dir.join("pkg/keep.txt"), "keep");

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[src],
            &dest_dir,
            Some(&["pkg".to_string()]),
        );

        assert_eq!(report.errors.len(), 1);
        assert!(report.copied.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest_dir.join("pkg/keep.txt")).unwrap(),
            "keep",
            "a copy that failed took the destination down with it"
        );
        assert!(
            leavings(&dest_dir).is_empty(),
            "the failed copy was left behind: {:?}",
            leavings(&dest_dir)
        );
    }

    #[test]
    fn a_row_dropped_back_on_its_own_folder_does_nothing() {
        let root = scratch("same-dir");
        let src = root.join("here/note.txt");
        write(&src, "hello");

        let report = copy_into_dir(&*LocalHost::shared(), &[src], &root.join("here"), None);

        assert!(report.copied.is_empty());
        assert!(report.errors.is_empty(), "a miss is not an error");
        assert!(report.conflicts.is_empty());
    }

    #[test]
    fn a_drag_abandoned_on_the_folder_it_started_from_says_nothing() {
        let root = scratch("abandoned");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();

        let report = copy_into_dir(&*LocalHost::shared(), &[pkg.clone()], &pkg, None);

        assert!(report.copied.is_empty());
        assert!(
            report.errors.is_empty(),
            "letting go where you picked it up is not an error"
        );
    }

    #[test]
    fn a_folder_cannot_be_copied_into_itself() {
        let root = scratch("into-itself");
        write(&root.join("pkg/deep/a.txt"), "a");

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[root.join("pkg")],
            &root.join("pkg/deep"),
            None,
        );

        assert_eq!(report.errors.len(), 1);
        assert!(report.copied.is_empty());
    }

    #[test]
    fn a_path_that_is_not_on_this_machine_is_refused_rather_than_guessed_at() {
        let root = scratch("elsewhere");
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let report = copy_into_dir(
            &*LocalHost::shared(),
            &[PathBuf::from("/srv/on-the-far-end/note.txt")],
            &dest_dir,
            None,
        );

        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].0, "note.txt");
        assert!(report.copied.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cycle_cannot_make_the_copy_walk_forever() {
        let root = scratch("cycle");
        let src = root.join("from/pkg");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(&src, src.join("loop")).unwrap();
        let dest_dir = root.join("into");
        std::fs::create_dir_all(&dest_dir).unwrap();

        let report = copy_into_dir(&*LocalHost::shared(), &[src], &dest_dir, None);

        assert_eq!(report.errors.len(), 1, "the walk has to stop and say so");
        assert!(report.copied.is_empty());
    }

    #[test]
    fn a_download_lands_under_its_name_and_numbers_a_second_copy() {
        let root = scratch("download");
        let src = root.join("far/report.log");
        write(&src, "hello");
        let into = root.join("Downloads");

        let first = download_file(&*LocalHost::shared(), &src, &into, 1024).unwrap();
        let second = download_file(&*LocalHost::shared(), &src, &into, 1024).unwrap();

        assert_eq!(first, into.join("report.log"));
        assert_eq!(second, into.join("report (2).log"));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "hello");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "hello");
    }

    #[test]
    fn a_download_over_the_limit_says_so_and_writes_nothing() {
        let root = scratch("download-big");
        let src = root.join("far/big.bin");
        write(&src, &"x".repeat(4096));
        let into = root.join("Downloads");

        let err = download_file(&*LocalHost::shared(), &src, &into, 1024).unwrap_err();

        assert_eq!(
            err.to_string(),
            t_fmt(L10nKey::FileTreeDownloadTooLarge, &[("limit", "0")])
        );
        assert!(!into.join("big.bin").exists());
    }

    #[test]
    fn a_folder_is_not_downloaded_as_a_file() {
        let root = scratch("download-dir");
        let src = root.join("far/pkg");
        std::fs::create_dir_all(&src).unwrap();
        let into = root.join("Downloads");

        assert!(download_file(&*LocalHost::shared(), &src, &into, 1024).is_err());
        assert!(!into.join("pkg").exists());
    }
}

/// `text` with the temporary names in it as they would be without what tells
/// one copy's from another's.
#[cfg(test)]
pub(crate) fn without_id(text: &str) -> String {
    let mut parts = text.split(".tty7-partial-");
    let mut plain = parts.next().unwrap().to_string();
    for part in parts {
        let (id, name) = part.split_once('-').unwrap();
        assert!(id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit()));
        plain += &format!(".tty7-partial-{name}");
    }
    plain
}

/// What a drop says of a change the machine did not answer.
#[cfg(test)]
mod unanswered_tests {
    use super::*;
    use crate::ui::mute_host::{MuteHost, Silent};
    use std::sync::Arc;
    use tty7_core::host::HostId;

    /// `note.txt` holding "new", to be dropped into a folder on a machine
    /// where there may be one holding "old".
    struct Drop {
        machine: Arc<MuteHost>,
        from: tempfile::TempDir,
        into: tempfile::TempDir,
    }

    impl Drop {
        fn new(old: bool) -> Self {
            let (from, into) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            std::fs::write(from.path().join("note.txt"), "new").unwrap();
            if old {
                std::fs::write(into.path().join("note.txt"), "old").unwrap();
            }
            Drop {
                machine: MuteHost::new(HostId::from_connection_key("mute")),
                from,
                into,
            }
        }

        fn copy(&self, name: &str) -> DropReport {
            let report = self.copy_all(&[name], Some(&[name.to_string()]));
            assert!(report.may_have_written());
            report
        }

        fn copy_all(&self, names: &[&str], agreed: Option<&[String]>) -> DropReport {
            let mut report = self.copy_as_told(names, agreed);
            for left in &mut report.left {
                *left = without_id(left);
            }
            for (_, what) in &mut report.unknown {
                *what = without_id(what);
            }
            report
        }

        fn copy_as_told(&self, names: &[&str], agreed: Option<&[String]>) -> DropReport {
            let sources: Vec<_> = names.iter().map(|n| self.from.path().join(n)).collect();
            copy_into_dir(&*self.machine, &sources, self.into.path(), agreed)
        }

        /// Another one to drop, `other.txt`, that is there as well.
        fn another(&self) {
            std::fs::write(self.from.path().join("other.txt"), "new").unwrap();
            std::fs::write(self.into.path().join("other.txt"), "old").unwrap();
        }

        /// What is in the folder, each as `name=contents`.
        fn there(&self) -> Vec<String> {
            let mut there: Vec<String> = std::fs::read_dir(self.into.path())
                .unwrap()
                .map(|entry| entry.unwrap())
                .map(|entry| {
                    let held = std::fs::read_to_string(entry.path()).unwrap();
                    without_id(&format!("{}={held}", entry.file_name().display()))
                })
                .collect();
            there.sort();
            there
        }
    }

    #[test]
    fn a_file_that_got_no_answer_is_not_said_to_have_failed() {
        for silent in [Silent::Made, Silent::NotMade] {
            let drop = Drop::new(false);
            drop.machine.stay_silent("rename", 0, silent);
            let report = drop.copy("note.txt");
            assert!(report.copied.is_empty() && report.errors.is_empty());
            let body = t(L10nKey::ChangeUnknownBody).to_string();
            assert_eq!(report.unknown, [("note.txt".to_string(), body)]);
            assert_eq!(report.left, [maybe_left(".tty7-partial-note.txt")]);
        }
    }

    /// It is not given its name after that, so it is known not to be there.
    #[test]
    fn a_file_that_was_not_sent_whole_was_not_copied() {
        for silent in [Silent::Made, Silent::NotMade] {
            let drop = Drop::new(false);
            drop.machine.stay_silent("write", 0, silent);
            let report = drop.copy("note.txt");
            assert!(report.copied.is_empty() && report.unknown.is_empty());
            let [(name, e)] = &report.errors[..] else {
                panic!("one file, one error")
            };
            assert_eq!(
                (name.as_str(), e.kind()),
                ("note.txt", io::ErrorKind::TimedOut)
            );
            assert_eq!(report.left, [maybe_left(".tty7-partial-note.txt")]);
            assert_eq!(drop.there(), Vec::<String>::new());
        }
    }

    /// A write that was given up can still be made, and the file was changed and
    /// dropped again by then.
    #[test]
    fn what_was_sent_before_does_not_end_up_in_the_next_copy() {
        for old in [false, true] {
            let drop = Drop::new(old);
            let agreed = ["note.txt".to_string()];
            drop.machine.stay_silent("write", 0, Silent::NotMade);
            let before = drop.copy_as_told(&["note.txt"], Some(&agreed));
            let named = before.left[0].split('"').nth(1).unwrap();
            assert!(named.starts_with(".tty7-partial-"), "{named}");

            std::fs::write(drop.from.path().join("note.txt"), "newer").unwrap();
            let late = drop.into.path().join(named);
            let come = move || std::fs::write(late, "new").unwrap();
            drop.machine.meanwhile("rename", 0, come);
            let report = drop.copy("note.txt");
            assert_eq!(report.copied, ["note.txt"]);
            let there = [".tty7-partial-note.txt=new", "note.txt=newer"];
            assert_eq!(drop.there(), there);
        }
    }

    /// What a folder is dropped from: `files` by their paths in it, and the
    /// folders those are in.
    fn folder(drop: &Drop, files: &[&str]) {
        let folder = drop.from.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        for file in files {
            let file = folder.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "").unwrap();
        }
    }

    /// The rest of the folder was not sent, so all of it is not there. In which
    /// order a folder is read is not known, and does not matter to these.
    #[test]
    fn a_folder_that_got_no_answer_half_way_was_not_copied() {
        for (files, change, nth) in [
            (&["a", "b"][..], "create_dir", 0),
            (&["a", "b"], "write", 0),
            // The last of its own folder, but not of all.
            (&["sub/a", "other/b"], "write", 0),
            (&["sub/a", "sub/b"], "create_dir", 1),
        ] {
            let drop = Drop::new(false);
            folder(&drop, files);
            drop.machine.stay_silent(change, nth, Silent::Made);
            let report = drop.copy("folder");
            assert!(report.copied.is_empty() && report.unknown.is_empty());
            let [(name, e)] = &report.errors[..] else {
                panic!("one folder, one error")
            };
            assert_eq!(name, "folder");
            assert_eq!(e.kind(), io::ErrorKind::TimedOut);
            assert!(!Unanswered::is(e));
        }
    }

    #[test]
    fn a_folder_whose_last_step_got_no_answer_may_have_been_copied() {
        for (files, change, nth) in [
            (&[][..], "create_dir", 0),
            (&["a"], "write", 0),
            (&["a", "b"], "write", 1),
            (&["sub/a", "sub/b"], "write", 1),
            (&["sub/a", "other/b", "c"], "write", 2),
        ] {
            for silent in [Silent::Made, Silent::NotMade] {
                let drop = Drop::new(false);
                folder(&drop, files);
                drop.machine.stay_silent(change, nth, silent);
                let report = drop.copy("folder");
                assert!(report.copied.is_empty() && report.errors.is_empty());
                let body = t(L10nKey::ChangeUnknownBody).to_string();
                assert_eq!(report.unknown, [("folder".to_string(), body)], "{files:?}");
            }
        }
    }

    /// The copy beside it is not whole, and what was there has not been
    /// touched.
    #[test]
    fn a_replacement_that_was_not_sent_whole_leaves_the_old_file() {
        let drop = Drop::new(true);
        drop.machine.stay_silent("write", 0, Silent::Made);
        let report = drop.copy("note.txt");
        assert!(report.unknown.is_empty());
        assert!(!Unanswered::is(&report.errors[0].1));
        assert_eq!(drop.there(), ["note.txt=old"]);
        // It can still be written, after it was cleared away.
        assert_eq!(report.left, [maybe_left(".tty7-partial-note.txt")]);

        let drop = Drop::new(true);
        folder(&drop, &["a", "b"]);
        std::fs::create_dir(drop.into.path().join("folder")).unwrap();
        drop.machine.stay_silent("write", 0, Silent::Made);
        let report = drop.copy("folder");
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.left, [maybe_left(".tty7-partial-folder")]);
    }

    /// That a folder cannot be read is not what went wrong first.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_got_no_answer_and_cannot_be_read_may_have_left_something() {
        use std::os::unix::fs::PermissionsExt as _;
        let drop = Drop::new(true);
        folder(&drop, &["a"]);
        std::fs::create_dir(drop.into.path().join("folder")).unwrap();
        let from = drop.from.path().join("folder");
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&from, mode).unwrap();
        };
        allow(0o311);
        drop.machine.stay_silent("create_dir", 0, Silent::Made);
        let report = drop.copy("folder");
        allow(0o755);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.left, [maybe_left(".tty7-partial-folder")]);
    }

    fn maybe_left(name: &str) -> String {
        t_fmt(L10nKey::FileDropMaybeLeft, &[("name", name)])
    }

    #[test]
    fn what_could_not_be_cleared_away_is_named() {
        let partial = maybe_left(".tty7-partial-note.txt");
        for (change, remove, left) in [
            // It was never made, so there is nothing to clear away.
            ("write", None, vec![]),
            ("write", Some(Silent::NotMade), vec![partial.clone()]),
            ("rename", None, vec![]),
            ("rename", Some(Silent::Refused), vec![partial]),
        ] {
            let drop = Drop::new(true);
            drop.machine.stay_silent(change, 0, Silent::Refused);
            if let Some(silent) = remove {
                drop.machine.stay_silent("remove", 0, silent);
            }
            let report = drop.copy("note.txt");
            assert_eq!(
                report.errors[0].1.kind(),
                io::ErrorKind::PermissionDenied,
                "{change}"
            );
            assert_eq!(report.left, left, "{change}");
        }
        let drop = Drop::new(true);
        drop.machine.stay_silent("remove", 0, Silent::Refused);
        let report = drop.copy("note.txt");
        assert_eq!(report.copied, ["note.txt"]);
        assert_eq!(report.left, [maybe_left(".tty7-replaced-note.txt")]);
    }

    #[test]
    fn a_file_that_may_have_been_moved_aside_is_named() {
        for (silent, there) in [
            (Silent::Made, ".tty7-replaced-note.txt=old"),
            (Silent::NotMade, "note.txt=old"),
        ] {
            let drop = Drop::new(true);
            drop.machine.stay_silent("rename", 0, silent);
            let report = drop.copy("note.txt");
            assert!(report.copied.is_empty() && report.unknown.is_empty());
            let named = [("name", ".tty7-replaced-note.txt")];
            assert_eq!(
                report.errors[0].1.to_string(),
                t_fmt(L10nKey::FileDropMaybeAside, &named)
            );
            assert_eq!(report.left, [report.errors[0].1.to_string()]);
            assert_eq!(drop.there(), [there]);
        }
    }

    /// The rename can still happen, so what it would replace must not be put
    /// back in its way, nor what it moves be taken away.
    #[test]
    fn nothing_more_is_done_about_a_copy_that_may_have_taken_its_place() {
        for (silent, there) in [
            (Silent::Made, "note.txt=new"),
            (Silent::NotMade, ".tty7-partial-note.txt=new"),
        ] {
            let drop = Drop::new(true);
            drop.machine.stay_silent("rename", 1, silent);
            let report = drop.copy("note.txt");
            assert!(report.copied.is_empty() && report.errors.is_empty());
            let named = [
                ("name", ".tty7-replaced-note.txt"),
                ("staged", ".tty7-partial-note.txt"),
            ];
            let what = t_fmt(L10nKey::FileDropUnknownAside, &named);
            assert_eq!(report.left, [what.clone()]);
            assert_eq!(report.unknown, [("note.txt".to_string(), what)]);
            assert_eq!(drop.machine.asked(), ["write", "rename", "rename"]);
            assert_eq!(
                drop.there()
                    .iter()
                    .filter(|held| !held.starts_with(".tty7-replaced-"))
                    .collect::<Vec<_>>(),
                [there]
            );
            assert!(
                drop.there()
                    .contains(&".tty7-replaced-note.txt=old".to_string())
            );
        }
    }

    #[test]
    fn a_file_that_may_have_been_put_back_is_named() {
        for (silent, what, there) in [
            (Silent::Made, L10nKey::FileDropMaybeAside, "note.txt=old"),
            (
                Silent::Refused,
                L10nKey::FileDropLeftAside,
                ".tty7-replaced-note.txt=old",
            ),
        ] {
            let drop = Drop::new(true);
            drop.machine.stay_silent("rename", 1, Silent::Refused);
            drop.machine.stay_silent("rename", 2, silent);
            let report = drop.copy("note.txt");
            assert!(report.unknown.is_empty());
            let what = t_fmt(what, &[("name", ".tty7-replaced-note.txt")]);
            assert_eq!(report.errors[0].1.to_string(), what);
            assert_eq!(report.left, [what]);
            assert_eq!(drop.there(), [there]);
        }
    }

    fn not_looked_at(name: &str) -> (String, String) {
        let why = t(L10nKey::IoTimedOut);
        (
            name.to_string(),
            t_fmt(L10nKey::FileDropNotLooked, &[("why", why)]),
        )
    }

    fn taken(name: &str) -> (String, String) {
        (name.to_string(), t(L10nKey::FileDropTaken).to_string())
    }

    fn errors(report: &DropReport) -> Vec<(String, String)> {
        let said = |(name, e): &(String, io::Error)| (name.clone(), e.to_string());
        report.errors.iter().map(said).collect()
    }

    #[test]
    fn nothing_is_written_where_there_may_be_something() {
        // Looked at before anybody is asked, and again before it is written.
        for (old, look) in [(true, 0), (false, 0), (false, 1)] {
            let drop = Drop::new(old);
            let there = drop.there();
            drop.machine.stay_silent("stat", look, Silent::NotMade);
            let report = drop.copy_all(&["note.txt"], None);
            assert!(report.copied.is_empty() && report.conflicts.is_empty());
            assert_eq!(errors(&report), [not_looked_at("note.txt")]);
            assert!(drop.machine.asked().is_empty(), "{old} {look}");
            assert_eq!(drop.there(), there);
        }
    }

    #[test]
    fn one_that_was_not_looked_at_does_not_keep_the_others_back() {
        let drop = Drop::new(true);
        std::fs::write(drop.from.path().join("other.txt"), "new").unwrap();
        drop.machine.stay_silent("stat", 0, Silent::NotMade);
        let report = drop.copy_all(&["note.txt", "other.txt"], None);
        assert_eq!(errors(&report), [not_looked_at("note.txt")]);
        assert_eq!(report.copied, ["other.txt"]);
        assert_eq!(drop.there(), ["note.txt=old", "other.txt=new"]);
    }

    /// The answer was about the other one.
    #[test]
    fn only_what_was_asked_about_is_replaced() {
        let drop = Drop::new(true);
        drop.another();
        drop.machine.stay_silent("stat", 1, Silent::NotMade);
        let names = ["note.txt", "other.txt"];
        let asked = drop.copy_all(&names, None);
        assert_eq!(asked.conflicts, ["note.txt"]);
        assert!(drop.machine.asked().is_empty());
        let report = drop.copy_all(&names, Some(&asked.conflicts));
        assert_eq!(report.copied, ["note.txt"]);
        assert_eq!(errors(&report), [taken("other.txt")]);
        assert_eq!(drop.there(), ["note.txt=new", "other.txt=old"]);
    }

    #[test]
    fn a_replacement_that_cannot_look_first_changes_nothing() {
        let drop = Drop::new(true);
        drop.machine.stay_silent("stat", 0, Silent::NotMade);
        let report = drop.copy("note.txt");
        assert_eq!(errors(&report), [not_looked_at("note.txt")]);
        assert!(drop.machine.asked().is_empty());
        assert_eq!(drop.there(), ["note.txt=old"]);
    }

    /// A working name can be that of somebody's own file.
    #[test]
    fn a_working_name_that_may_be_taken_is_not_used() {
        for (nth, asked) in [(1, &[][..]), (2, &["write", "remove"])] {
            let drop = Drop::new(true);
            let theirs = ".tty7-replaced-note.txt";
            std::fs::write(drop.into.path().join(theirs), "theirs").unwrap();
            drop.machine.stay_silent("stat", nth, Silent::NotMade);
            let report = drop.copy("note.txt");
            assert_eq!(report.errors[0].1.kind(), io::ErrorKind::TimedOut);
            assert_eq!(drop.machine.asked(), asked, "{nth}");
            let theirs = format!("{theirs}=theirs");
            assert_eq!(drop.there(), [theirs, "note.txt=old".to_string()]);
        }
    }

    #[test]
    fn what_came_to_be_there_meanwhile_is_not_replaced() {
        for (step, nth) in [("stat", 1), ("write", 0), ("rename", 0)] {
            let drop = Drop::new(false);
            let dest = drop.into.path().join("note.txt");
            let come = move || std::fs::write(dest, "theirs").unwrap();
            drop.machine.meanwhile(step, nth, come);
            let report = drop.copy_all(&["note.txt"], None);
            assert!(report.copied.is_empty() && report.unknown.is_empty());
            assert_eq!(errors(&report), [taken("note.txt")], "{step}");
            assert!(report.left.is_empty());
            assert_eq!(drop.there(), ["note.txt=theirs"], "{step}");
        }
    }

    #[test]
    fn a_folder_that_came_to_be_there_meanwhile_is_not_added_to() {
        let drop = Drop::new(false);
        folder(&drop, &["a"]);
        let dest = drop.into.path().join("folder");
        let theirs = dest.clone();
        let come = move || std::fs::create_dir(theirs).unwrap();
        drop.machine.meanwhile("create_dir", 0, come);
        let report = drop.copy_all(&["folder"], None);
        assert_eq!(errors(&report), [taken("folder")]);
        assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    }

    /// With what a working name puts before it, it would be longer than a name
    /// can be.
    #[test]
    fn a_file_with_a_long_name_is_copied() {
        let name = format!("{}.txt", "长".repeat(80));
        let drop = Drop::new(false);
        std::fs::write(drop.from.path().join(&name), "new").unwrap();
        // Once where there is nothing, and once over that.
        for _ in 0..2 {
            let report = drop.copy(&name);
            assert_eq!(report.copied, [name.as_str()], "{:?}", report.errors);
            assert_eq!(drop.there(), [format!("{name}=new")]);
        }
    }
}
