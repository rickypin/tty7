//! Everything tty7 knows about git, split by question:
//!
//! - this file — how a `git` process is *run* (and its output re-assembled)
//! - [`status`] — what the working tree looks like right now
//! - [`diff`] — what a particular patch looks like
//! - [`log`] — what the history looks like, and how to lay it out in lanes
//! - [`ops`] — how to *change* the repository
//! - [`unasked`] — what a read must not run when nobody asked for it
//!
//! Nothing here depends on gpui: the headless `tty7-server` answers the same
//! questions for a remote workspace that `LocalHost` answers for this machine,
//! and the conformance suite holds the two to the same behaviour.
pub mod diff;
pub mod head;
pub mod log;
pub mod ops;
pub mod status;
pub mod unasked;

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::host::{Host, Output};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GitStatus {
    pub branch: String,
    pub added: u32,
    pub removed: u32,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RepoSnapshot {
    pub root: PathBuf,
    pub home: PathBuf,
    pub branch: String,
    pub counts: Option<(u32, u32)>,
}

/// What asking a directory "which repository are you in" came back with.
///
/// Two ways of not getting a snapshot, and they must not be confused. "Not a
/// repository" is an answer about the directory and holds until it moves; a
/// probe that *failed* — `git` would not start, the Xcode shim behind
/// `/usr/bin/git` had no developer directory to hand off to, a remote link
/// dropped mid-call — says nothing about it at all. Filing the second as the
/// first is what used to pull a tab sitting in a perfectly good repository out
/// of its sidebar group, for good: an idle pane never asks again.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RepoProbe {
    Repo(RepoSnapshot),
    /// Inside a git directory, of the repository with this home. That says
    /// which project the directory belongs to and nothing more: `git` refuses
    /// to diff or to add from there, so there is no root and no status.
    GitDir(PathBuf),
    NotARepo,
    Failed,
}

/// Exit status of a `git` that ran and refused: `fatal: not a git repository`,
/// and the handful of other fatals (a `safe.directory` refusal among them)
/// that mean this directory is not one git will work in.
const GIT_FATAL: i32 = 128;

pub fn probe_repo(host: &dyn Host, cwd: &Path) -> RepoProbe {
    probe_repo_asked(host, cwd, &|_| false)
}

/// [`probe_repo`], where `asked` says of the repository it finds whether the
/// user asked to see what changed in it. Its own programs then have a part in
/// the counts; see [`unasked`].
pub fn probe_repo_asked(host: &dyn Host, cwd: &Path, asked: &dyn Fn(&Path) -> bool) -> RepoProbe {
    let head::RepoHead { root, home, branch } = match find(host, cwd) {
        Ok(head) => head,
        Err(RepoProbe::NotARepo) if in_git_dir(cwd) => {
            return home_of_git_dir(host, cwd).map_or_else(|outcome| outcome, RepoProbe::GitDir);
        }
        Err(outcome) => return outcome,
    };
    // A branch the files could not spell plainly — a detached HEAD above all —
    // is `git`'s to name, so it matches what the diff views print for it.
    // `rev-parse` has already said this is a repository, so a branch that
    // cannot be read is the probe failing, not the directory changing its mind.
    let Some(branch) = branch.or_else(|| branch_name(host, cwd)) else {
        return RepoProbe::Failed;
    };
    let counts = diff_numstat(host, cwd, asked(&root));
    RepoProbe::Repo(RepoSnapshot {
        home,
        root,
        branch,
        counts,
    })
}

/// The repository whose working tree `cwd` is in, or why there is none to name.
fn find(host: &dyn Host, cwd: &Path) -> Result<head::RepoHead, RepoProbe> {
    match host.repo_head(cwd) {
        Some(Some(head)) => Ok(head::RepoHead {
            root: crate::core::path_spelling::spelling_on_buf(host.id(), &head.root),
            home: crate::core::path_spelling::spelling_on_buf(host.id(), &head.home),
            branch: head.branch,
        }),
        // Except in a `.git`: a submodule's git directory is in the one of the
        // repository around it, and names its own working tree in its
        // configuration, which is `git`'s to read.
        Some(None) if !in_git_dir(cwd) => Err(RepoProbe::NotARepo),
        _ => locate(host, cwd).map(|(root, home)| head::RepoHead {
            root,
            home,
            branch: None,
        }),
    }
}

/// The home of the repository `cwd` belongs to, from its working tree or from
/// inside its git directory.
fn find_home(host: &dyn Host, cwd: &Path) -> Result<PathBuf, RepoProbe> {
    match find(host, cwd) {
        Err(RepoProbe::NotARepo) if in_git_dir(cwd) => home_of_git_dir(host, cwd),
        found => found.map(|head| head.home),
    }
}

/// The home of the repository whose git directory `cwd` is in, once [`find`]
/// has no working tree for it.
///
/// `git` says whose it is, and not the path: a `.git` can hold a repository of
/// its own, a bare one or a submodule that is damaged, which would pass for the
/// repository around it.
fn home_of_git_dir(host: &dyn Host, cwd: &Path) -> Result<PathBuf, RepoProbe> {
    // What git keeps in there comes and goes, the notes of a rebase say.
    if is_gone(host, cwd) {
        return find_home(host, cwd.parent().ok_or(RepoProbe::NotARepo)?);
    }
    let printed = rev_parse(host, cwd, &["--path-format=absolute", "--git-common-dir"])?;
    let common = only_path(host.id(), &printed).ok_or(RepoProbe::Failed)?;
    match common.parent() {
        Some(beside) if common.file_name().is_some_and(|name| name == ".git") => {
            find(host, beside).map(|head| head.home)
        }
        _ => Err(RepoProbe::NotARepo),
    }
}

/// Whether `cwd` may be in a git directory, by its name. Not every one that is
/// has that name, but asking `git` about every plain directory costs a process.
fn in_git_dir(cwd: &Path) -> bool {
    cwd.components().any(|part| part.as_os_str() == ".git")
}

fn is_gone(host: &dyn Host, cwd: &Path) -> bool {
    host.stat(cwd)
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// Root and home of `cwd`'s repository, asked of `git` — for a host that
/// cannot read them in-process ([`Host::repo_head`]).
fn locate(host: &dyn Host, cwd: &Path) -> Result<(PathBuf, PathBuf), RepoProbe> {
    let paths = rev_parse(
        host,
        cwd,
        &[
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
    )?;
    let Some(root) = root_of(host, cwd, &paths) else {
        return Err(RepoProbe::Failed);
    };
    let mut lines = paths.lines().skip(1);
    let home = repo_home(host, &root, lines.next(), lines.next());
    Ok((root, home))
}

/// What `git rev-parse` prints in `cwd`, or what it says about `cwd` that it
/// prints nothing.
fn rev_parse(host: &dyn Host, cwd: &Path, what: &[&str]) -> Result<String, RepoProbe> {
    let out = match host.git(cwd, &[&["rev-parse"][..], what].concat()) {
        Ok(out) => out,
        // A directory that is gone — a worktree removed under a pane still
        // sitting in it — is not a repository, and never will be again.
        Err(_) if is_gone(host, cwd) => return Err(RepoProbe::NotARepo),
        Err(_) => return Err(RepoProbe::Failed),
    };
    match out.status {
        _ if out.success() => String::from_utf8(out.stdout).map_err(|_| RepoProbe::Failed),
        Some(GIT_FATAL) => Err(RepoProbe::NotARepo),
        _ => Err(RepoProbe::Failed),
    }
}

/// The root of `cwd`'s repository, which is the first of the three paths
/// `rev-parse` has `printed`.
///
/// Not the first line, whatever there is: the name of a directory can hold a
/// line end, and what stands before it is then the path of another repository,
/// one the user may have asked about. So with other than three lines it is
/// asked for by itself. A git older than 2.31 has four, as it prints the
/// `--path-format` it does not know.
pub(crate) fn root_of(host: &dyn Host, cwd: &Path, printed: &str) -> Option<PathBuf> {
    match printed.split('\n').collect::<Vec<_>>()[..] {
        [root, _, _, ""] => Some(git_path(host, root)),
        _ => only_path(
            host.id(),
            &git(host, cwd, &["rev-parse", "--show-toplevel"])?,
        ),
    }
}

/// The path that is all git `printed`, for a repository on `host`.
pub fn only_path(host: crate::host::HostId, printed: &str) -> Option<PathBuf> {
    let path = printed.strip_suffix('\n').filter(|path| !path.is_empty())?;
    Some(crate::core::path_spelling::spelling_on_buf(host, path))
}

/// [`probe_repo`] for a caller that only wants the snapshot.
pub fn probe(host: &dyn Host, cwd: &Path) -> Option<RepoSnapshot> {
    match probe_repo(host, cwd) {
        RepoProbe::Repo(snap) => Some(snap),
        RepoProbe::GitDir(_) | RepoProbe::NotARepo | RepoProbe::Failed => None,
    }
}

/// Where the repository `cwd` belongs to lives, for a caller with no use for
/// its branch or for what changed in it: finding those out runs `git`, over the
/// whole working tree for the second.
pub fn probe_home(host: &dyn Host, cwd: &Path) -> Option<PathBuf> {
    find_home(host, cwd).ok()
}

/// A path `git` just printed, in the spelling the rest of tty7 keys by.
///
/// Git for Windows is MSYS2 and answers `rev-parse` with `C:/Users/…` whatever
/// shell asked it. `Path` forgives that much on its own, but the same root also
/// has to compare equal to one that came past `fs::canonicalize` — which spells
/// it `\\?\C:\Users\…`, a different prefix component and so a different key.
/// One spelling at the boundary, rather than a normalisation remembered at each
/// of the places these roots are later compared. See
/// [`crate::core::path_spelling`].
///
/// Asked of `host`, not of `cfg!(windows)`: the same probes run against a
/// remote box, whose `/home/u/src` is native over there and goes straight
/// back over the wire as the cwd of the next `git`. A Windows client
/// re-spelling it would ask a Linux server about `\home\u\src`.
pub(crate) fn git_path(host: &dyn Host, printed: &str) -> PathBuf {
    crate::core::path_spelling::spelling_on_buf(host.id(), printed)
}

pub(crate) fn repo_home(
    host: &dyn Host,
    root: &Path,
    git_dir: Option<&str>,
    common_dir: Option<&str>,
) -> PathBuf {
    let (Some(git_dir), Some(common)) = (git_dir, common_dir) else {
        return root.to_path_buf();
    };
    if git_dir == common {
        return root.to_path_buf();
    }
    let common = git_path(host, common);
    if common.file_name().is_some_and(|name| name == ".git")
        && let Some(parent) = common.parent()
    {
        return parent.to_path_buf();
    }
    common
}

pub fn branch_name(host: &dyn Host, cwd: &Path) -> Option<String> {
    if let Some(out) = git(host, cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        let name = out.trim();
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    let sha = git(host, cwd, &["rev-parse", "--short", "HEAD"])?;
    let sha = sha.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

fn diff_numstat(host: &dyn Host, cwd: &Path, asked: bool) -> Option<(u32, u32)> {
    let args = unasked::asked_if(asked, &["diff", "--numstat", "HEAD"]);
    let out = git(host, cwd, &args)?;
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in out.lines() {
        let mut fields = line.split('\t');
        if let Some(n) = fields.next().and_then(|s| s.parse::<u32>().ok()) {
            added += n;
        }
        if let Some(n) = fields.next().and_then(|s| s.parse::<u32>().ok()) {
            removed += n;
        }
    }
    Some((added, removed))
}

pub fn git(host: &dyn Host, cwd: &Path, args: &[&str]) -> Option<String> {
    let out = host.git(cwd, args).ok()?;
    if !out.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

pub fn git_output(cwd: &Path, args: &[&str]) -> io::Result<Output> {
    git_output_with_env(cwd, args, &[])
}

/// `git_output` plus extra environment.
///
/// What `LocalHost` passes is the no-prompt set: git and ssh have to fail
/// rather than block on a credential prompt nobody is watching. It goes on
/// every call, not just `fetch`/`pull`/`push` — a read path never prompts, so
/// carrying it there costs nothing, and a remote workspace only inherits it
/// because the far side's `LocalHost` applies the same rule to a request that
/// arrived over the wire with no "this one is a network op" bit on it.
///
/// A `None` value removes the variable instead of setting it.
pub fn git_output_with_env(
    cwd: &Path,
    args: &[&str],
    env: &[(&str, Option<&str>)],
) -> io::Result<Output> {
    if !cwd.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("git cwd does not exist: {}", cwd.display()),
        ));
    }
    let guarded = unasked::guard(cwd, args)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(&guarded.args)
        .envs(guarded.env.iter().copied())
        // Keeps `git status` from refreshing and writing back `.git/index`.
        // Beyond the obvious (never dirty a repo just by looking at it), this is
        // what stops the SCM panel's own probes from waking the `.git` watcher
        // that schedules them — the read path is provably write-free. Do not
        // drop it.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    let out = crate::core::proc::hide_console(&mut cmd).output()?;
    Ok(Output {
        status: out.status.code(),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

pub fn git_stream(
    cwd: &Path,
    args: &[&str],
    mut on_chunk: impl FnMut(&[u8]) -> bool,
) -> io::Result<Option<i32>> {
    if !cwd.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("git cwd does not exist: {}", cwd.display()),
        ));
    }
    let guarded = unasked::guard(cwd, args)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(cwd)
        .args(&guarded.args)
        .envs(guarded.env.iter().copied())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::core::proc::hide_console(&mut cmd).spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("git stdout was not piped"))?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut read_err = None;
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !on_chunk(&buf[..n]) {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                read_err = Some(e);
                break;
            }
        }
    }
    drop(stdout);
    let status = child.wait()?;
    match read_err {
        Some(e) => Err(e),
        None => Ok(status.code()),
    }
}

#[derive(Default)]
pub struct LineSplitter {
    tail: Vec<u8>,
    dropped: usize,
}

pub const MAX_LINE: usize = 1024 * 1024;

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8], mut on_line: impl FnMut(&str)) {
        let mut rest = chunk;
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
            let (line, after) = rest.split_at(nl);
            if self.tail.is_empty() && self.dropped == 0 && line.len() <= MAX_LINE {
                on_line(&trim_cr(line));
            } else {
                self.keep(line);
                let joined = std::mem::take(&mut self.tail);
                let dropped = std::mem::take(&mut self.dropped);
                emit(&joined, dropped, &mut on_line);
            }
            rest = &after[1..];
        }
        self.keep(rest);
    }

    pub fn finish(self, mut on_line: impl FnMut(&str)) {
        if !self.tail.is_empty() || self.dropped > 0 {
            emit(&self.tail, self.dropped, &mut on_line);
        }
    }

    fn keep(&mut self, bytes: &[u8]) {
        let room = MAX_LINE.saturating_sub(self.tail.len());
        let take = room.min(bytes.len());
        self.tail.extend_from_slice(&bytes[..take]);
        self.dropped += bytes.len() - take;
    }
}

/// Splits a byte stream on an arbitrary separator, handing out whole records.
///
/// [`LineSplitter`]'s sibling, for the two git formats that are *not* newline
/// delimited: `--porcelain=v2 -z` (NUL) and `log --pretty` with an ASCII record
/// separator. Records come out as `&[u8]` rather than `&str` because a path in
/// a `-z` status is raw bytes and need not be UTF-8 at all — deciding what to
/// do about that belongs to the parser, not to the splitter.
pub struct RecordSplitter {
    sep: u8,
    tail: Vec<u8>,
    /// The record being assembled overran [`MAX_RECORD`] and is now being
    /// discarded up to its separator.
    discarding: bool,
    dropped: usize,
}

pub const MAX_RECORD: usize = 1024 * 1024;

impl RecordSplitter {
    pub fn new(sep: u8) -> RecordSplitter {
        RecordSplitter {
            sep,
            tail: Vec::new(),
            discarding: false,
            dropped: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8], mut on_record: impl FnMut(&[u8])) {
        let mut rest = chunk;
        while let Some(at) = rest.iter().position(|b| *b == self.sep) {
            let (record, after) = rest.split_at(at);
            // An overlong record is dropped whole, never delivered cut short:
            // a truncated record still parses — a commit body cut mid-way
            // reads as the real message — and a wrong record is worse than a
            // missing one the caller is told about.
            if self.discarding {
                self.discarding = false;
                self.dropped += 1;
            } else if self.tail.is_empty() {
                // The common case — a whole record inside one chunk — is
                // borrowed straight from the input, no copy.
                if record.len() <= MAX_RECORD {
                    on_record(record);
                } else {
                    self.dropped += 1;
                }
            } else {
                self.keep(record);
                if self.discarding {
                    self.discarding = false;
                    self.dropped += 1;
                } else {
                    let joined = std::mem::take(&mut self.tail);
                    on_record(&joined);
                }
            }
            rest = &after[1..];
        }
        self.keep(rest);
    }

    /// Emits a trailing record only if one was actually started — unlike
    /// lines, well-formed `-z` output ends *with* a separator, so the common
    /// case here is emitting nothing. Returns how many records were dropped
    /// whole for overrunning [`MAX_RECORD`]; non-zero means the parse is
    /// incomplete and the caller must not present it as the full answer.
    #[must_use]
    pub fn finish(mut self, mut on_record: impl FnMut(&[u8])) -> usize {
        if self.discarding {
            self.dropped += 1;
        } else if !self.tail.is_empty() {
            let joined = std::mem::take(&mut self.tail);
            on_record(&joined);
        }
        self.dropped
    }

    fn keep(&mut self, bytes: &[u8]) {
        if self.discarding {
            return;
        }
        if self.tail.len() + bytes.len() > MAX_RECORD {
            // Free what was buffered too — nobody will ever see this record.
            self.tail.clear();
            self.discarding = true;
            return;
        }
        self.tail.extend_from_slice(bytes);
    }
}

fn emit(line: &[u8], dropped: usize, on_line: &mut impl FnMut(&str)) {
    if dropped == 0 {
        on_line(&trim_cr(line));
        return;
    }
    let mut text = String::from_utf8_lossy(line).into_owned();
    text.push_str(&format!(
        " …[{dropped} more bytes on this line dropped: past tty7's {MAX_LINE}-byte line cap]"
    ));
    on_line(&text);
}

fn trim_cr(line: &[u8]) -> std::borrow::Cow<'_, str> {
    let line = match line.last() {
        Some(b'\r') => &line[..line.len() - 1],
        _ => line,
    };
    String::from_utf8_lossy(line)
}

/// What [`status`], [`diff`], [`log`] and [`ops`] all need to drive a scratch
/// repository the same way. One copy here rather than four that drift.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;

    /// The `-c` overrides a test's own git invocations carry.
    ///
    /// `user.name`/`user.email` because a CI runner has neither and git refuses
    /// to commit without them, and `commit.gpgsign` because a developer may
    /// have signing on globally. The two line-ending settings are here for the
    /// same reason: Git for Windows ships `core.autocrlf=true` in its *system*
    /// config, so a fixture built with LF and read back is a fixture whose
    /// bytes depend on which machine ran the test. A developer's
    /// `status.showUntrackedFiles=no` would hide the files a test just wrote.
    /// Code that has to see them all the same is tested with it set to `no`,
    /// as in `core::worktree`: under these it would pass by luck.
    pub(crate) const PINS: [&str; 12] = [
        "-c",
        "user.name=tty7 test",
        "-c",
        "user.email=test@tty7.invalid",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.eol=lf",
        "-c",
        "status.showUntrackedFiles=normal",
    ];

    /// The same settings, written into `<repo>/.git/config`.
    ///
    /// [`PINS`] only reaches the commands the *test* runs. The code under test
    /// runs its own git — `run_op`'s `checkout --`, `probe_status`,
    /// `probe_diff` — with no overrides at all, and rightly so: it must obey
    /// the repository the user actually has. So the line-ending rules have to
    /// live in the repository, where every git that opens it will read them,
    /// and repository config outranks the system config that put
    /// `core.autocrlf=true` there.
    ///
    /// Call this straight after `git init`, before anything is written or
    /// checked out, so no blob is ever created under the other rules.
    pub(crate) fn pin_repo_config(repo: &Path) -> bool {
        PINS.chunks(2).all(|pair| {
            let Some((key, value)) = pair[1].split_once('=') else {
                return false;
            };
            super::git_output(repo, &["config", key, value]).is_ok_and(|out| out.success())
        })
    }

    /// A path in the one spelling two halves of an assertion can agree on.
    ///
    /// They do not naturally agree. Anything that came out of `git rev-parse`
    /// is in git's dialect — forward slashes, no extended-length prefix, even
    /// on Windows — while the expected side is usually built from
    /// `fs::canonicalize`, which on Windows answers `\\?\C:\…`. Both name the
    /// same directory and the Win32 file APIs take either, so the code under
    /// test is right to pass git's answer straight through; it is only the
    /// comparison that has to pick a spelling. On unix this is the identity.
    ///
    /// Note this normalises the *spelling*, not the path: equality stays exact.
    pub(crate) fn one_spelling(p: &Path) -> String {
        let slashed = p.to_string_lossy().replace('\\', "/");
        match slashed.strip_prefix("//?/") {
            Some(bare) => bare.to_string(),
            None => slashed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::one_spelling;
    use super::*;

    fn h() -> crate::host::SharedHost {
        crate::host::local::LocalHost::new()
    }

    /// The mapping [`test_support::one_spelling`] promises, proven on literals
    /// rather than on whatever this machine's temp directory happens to be —
    /// a developer on unix never sees either of the Windows shapes, which is
    /// exactly how a comparison against `fs::canonicalize` reached Windows CI
    /// unnoticed in the first place.
    #[test]
    fn one_spelling_folds_the_two_ways_windows_writes_a_path() {
        assert_eq!(
            one_spelling(Path::new(r"\\?\C:\Users\x\repo\.git")),
            "C:/Users/x/repo/.git",
            "the extended-length prefix goes, and the separators match git's"
        );
        assert_eq!(
            one_spelling(Path::new(r"C:\Users\x\repo\.git")),
            "C:/Users/x/repo/.git",
            "a plain Windows path lands on the same spelling"
        );
        assert_eq!(
            one_spelling(Path::new("C:/Users/x/repo/.git")),
            "C:/Users/x/repo/.git",
            "what git itself answers is already in that spelling"
        );
        assert_eq!(
            one_spelling(Path::new("/private/var/t/repo/.git")),
            "/private/var/t/repo/.git",
            "on unix it is the identity, which is why this never fired locally"
        );
    }

    #[test]
    fn a_plain_or_vanished_directory_is_not_a_repo() {
        let host = h();
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        // A temp directory can sit under a repository of its own on some
        // machine; git has nothing to say about this test's premise there.
        if host
            .git(&plain, &["rev-parse", "--git-dir"])
            .is_ok_and(|o| o.success())
        {
            return;
        }
        assert_eq!(probe_repo(&*host, &plain), RepoProbe::NotARepo);
        assert_eq!(
            probe_repo(&*host, &dir.path().join("gone")),
            RepoProbe::NotARepo,
            "a removed worktree is not a failed probe"
        );
    }

    /// An agent that has gone into `.git` to look at something is still at work
    /// on that repository, whichever way the host finds out where it is.
    #[test]
    fn a_git_directory_belongs_to_its_repository() {
        use super::test_support::PINS;
        let dir = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(dir.path()).unwrap();
        // Not by `git_output`, which has a command it does not know clone nothing.
        let git = |cwd: &Path, args: &[&str]| {
            let mut git = Command::new("git");
            git.args(PINS).args(["-c", "protocol.file.allow=always"]);
            git.args(args).current_dir(cwd).stdin(Stdio::null());
            git.output().is_ok_and(|out| out.status.success())
        };
        let [main, lib] = ["main", "lib"].map(|name| top.join(name));
        for repo in [&main, &lib] {
            std::fs::create_dir(repo).unwrap();
            if !git(repo, &["init", "--quiet"]) {
                return; // no git on this machine
            }
            assert!(git(
                repo,
                &["commit", "--quiet", "--allow-empty", "-m", "one"]
            ));
        }
        for args in [
            &["worktree", "add", "--quiet", "--detach", "../linked"][..],
            &["worktree", "add", "--quiet", "--detach", ".git/kept/inner"],
            &["submodule", "--quiet", "add", "../lib", "mod"],
            &["submodule", "--quiet", "add", "../lib", "bad"],
            &["clone", "--quiet", "--bare", "../lib", "../bare.git"],
            &["clone", "--quiet", "--bare", "../lib", ".git/bare.git"],
        ] {
            assert!(git(&main, args), "{args:?}");
        }
        std::fs::create_dir_all(main.join(".git/rr-cache/abc")).unwrap();
        std::fs::create_dir_all(top.join("plain/.git/empty")).unwrap();
        std::fs::write(main.join(".git/modules/bad/config"), "[bad").unwrap();

        let look = |host: &dyn Host| {
            let at = |path: &str| {
                let cwd = top.join(path);
                let found = probe_repo(host, &cwd);
                let home = match &found {
                    RepoProbe::Repo(repo) => Some(repo.home.clone()),
                    RepoProbe::GitDir(home) => Some(home.clone()),
                    RepoProbe::NotARepo | RepoProbe::Failed => None,
                };
                assert_eq!(probe_home(host, &cwd), home, "home of {path}");
                (found, home.map(|home| one_spelling(&home)))
            };
            let spelled = |path: &Path| Some(one_spelling(path));
            for inside in [
                "main/.git",
                "main/.git/rr-cache/abc",
                "main/.git/modules",
                "main/.git/worktrees/linked",
                // What git keeps in there comes and goes, a rebase's notes say.
                "main/.git/rebase-merge",
            ] {
                let (found, home) = at(inside);
                assert!(matches!(found, RepoProbe::GitDir(_)), "{inside}: {found:?}");
                assert_eq!(home, spelled(&main), "{inside}");
            }
            // These two have a working tree git can name.
            for (inside, root, home) in [
                ("main/.git/modules/mod/refs", "main/mod", "main/mod"),
                ("main/.git/kept/inner", "main/.git/kept/inner", "main"),
            ] {
                let (found, found_home) = at(inside);
                let RepoProbe::Repo(repo) = found else {
                    panic!("{inside}: {found:?}");
                };
                assert_eq!(spelled(&repo.root), spelled(&top.join(root)), "{inside}");
                assert_eq!(found_home, spelled(&top.join(home)), "{inside}");
            }
            assert_eq!(
                at("main/.git/modules/mod/rebase-merge").1,
                spelled(&main.join("mod")),
                "what is gone was the submodule's"
            );
            for outside in [
                "bare.git",
                "bare.git/refs",
                // In there, and all the same not of the repository around them.
                "main/.git/bare.git/refs",
                "main/.git/modules/bad",
            ] {
                assert_eq!(at(outside).0, RepoProbe::NotARepo, "{outside}");
            }
            // A temp directory can be in a repository on somebody's machine.
            if at("plain").0 == RepoProbe::NotARepo {
                assert_eq!(at("plain/.git/empty").0, RepoProbe::NotARepo);
            }
        };
        look(&*h());
        #[cfg(unix)]
        {
            use crate::host::{local::LocalHost, remote::RemoteHost, server::serve};
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            std::thread::spawn(move || serve(server, LocalHost::new()));
            let hello = crate::daemon::control::ControlHello::host_rpc("t", "h");
            look(&*RemoteHost::over_unix(client, "test:git-dir", &hello).unwrap());
        }
    }

    #[test]
    fn line_splitter_rejoins_across_chunks() {
        let mut split = LineSplitter::default();
        let mut got = Vec::new();
        split.push(b"alpha\nbe", |l| got.push(l.to_string()));
        assert_eq!(got, ["alpha"], "only the complete line so far");
        split.push(b"ta\ngamma\n", |l| got.push(l.to_string()));
        split.finish(|l| got.push(l.to_string()));
        assert_eq!(got, ["alpha", "beta", "gamma"]);
    }

    #[test]
    fn line_splitter_handles_crlf_and_a_missing_final_newline() {
        let mut split = LineSplitter::default();
        let mut got = Vec::new();
        split.push(b"one\r\ntwo\r\nthree", |l| got.push(l.to_string()));
        split.finish(|l| got.push(l.to_string()));
        assert_eq!(got, ["one", "two", "three"]);
    }

    #[test]
    fn line_splitter_replaces_invalid_utf8() {
        let mut split = LineSplitter::default();
        let mut got = Vec::new();
        split.push(b"caf\xe9\n", |l| got.push(l.to_string()));
        split.finish(|l| got.push(l.to_string()));
        assert_eq!(got.len(), 1);
        assert!(got[0].starts_with("caf"), "{:?}", got[0]);
    }

    #[test]
    fn record_splitter_rejoins_across_chunks_and_emits_a_trailing_record() {
        let mut split = RecordSplitter::new(0);
        let mut got = Vec::new();
        split.push(b"alpha\0be", |r| got.push(r.to_vec()));
        assert_eq!(got, [b"alpha".to_vec()], "only the complete record so far");
        split.push(b"ta\0gamma", |r| got.push(r.to_vec()));
        // Well-formed `-z` output ends with a separator; a trailing record
        // without one still comes out at `finish`.
        assert_eq!(split.finish(|r| got.push(r.to_vec())), 0);
        assert_eq!(
            got,
            [b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]
        );
    }

    /// An overlong record is dropped whole and *counted* — delivered cut
    /// short it would still parse, and a commit body cut mid-way reads as the
    /// real message.
    #[test]
    fn record_splitter_drops_an_absurd_record_whole_and_says_so() {
        let mut split = RecordSplitter::new(0);
        let mut got = Vec::new();
        let huge = vec![b'x'; MAX_RECORD + 5_000];
        split.push(b"before\0", |r| got.push(r.to_vec()));
        for piece in huge.chunks(64 * 1024) {
            split.push(piece, |r| got.push(r.to_vec()));
        }
        split.push(b"\0after\0", |r| got.push(r.to_vec()));
        let dropped = split.finish(|r| got.push(r.to_vec()));

        assert_eq!(dropped, 1);
        assert_eq!(
            got,
            [b"before".to_vec(), b"after".to_vec()],
            "no truncated ghost between the two, and the next record survives"
        );

        // A single-chunk oversized record takes the borrow fast path and must
        // be counted the same way.
        let mut split = RecordSplitter::new(0);
        let mut got: Vec<Vec<u8>> = Vec::new();
        let mut one = vec![b'y'; MAX_RECORD + 1];
        one.push(0);
        one.extend_from_slice(b"tail\0");
        split.push(&one, |r| got.push(r.to_vec()));
        assert_eq!(split.finish(|r| got.push(r.to_vec())), 1);
        assert_eq!(got, [b"tail".to_vec()]);
    }

    /// A stream that *ends* mid-way through an oversized record still reports
    /// the drop.
    #[test]
    fn record_splitter_counts_a_truncated_trailing_record() {
        let mut split = RecordSplitter::new(0);
        let mut got: Vec<Vec<u8>> = Vec::new();
        split.push(&vec![b'z'; MAX_RECORD + 1], |r| got.push(r.to_vec()));
        assert_eq!(split.finish(|r| got.push(r.to_vec())), 1);
        assert!(got.is_empty());
    }

    #[test]
    fn line_splitter_caps_one_absurd_line() {
        let mut split = LineSplitter::default();
        let mut got = Vec::new();
        let huge = vec![b'x'; MAX_LINE + 5_000];
        split.push(b"before\n", |l| got.push(l.to_string()));
        for piece in huge.chunks(64 * 1024) {
            split.push(piece, |l| got.push(l.to_string()));
        }
        split.push(b"\nafter\n", |l| got.push(l.to_string()));
        split.finish(|l| got.push(l.to_string()));

        assert_eq!(
            got.len(),
            3,
            "{:?}",
            got.iter().map(|l| l.len()).collect::<Vec<_>>()
        );
        assert_eq!(got[0], "before");
        assert_eq!(got[2], "after", "the next line is unaffected");
        assert!(
            got[1].starts_with(&"x".repeat(1000)),
            "the kept prefix is the real content"
        );
        assert!(
            got[1].contains("5000 more bytes"),
            "the cut says how much went: {}",
            &got[1][got[1].len() - 80..]
        );
        assert!(
            got[1].len() < MAX_LINE + 200,
            "nothing past the cap was retained"
        );
    }

    #[test]
    fn line_splitter_caps_a_final_unterminated_line() {
        let mut split = LineSplitter::default();
        let mut got = Vec::new();
        split.push(&vec![b'y'; MAX_LINE + 7], |l| got.push(l.to_string()));
        split.finish(|l| got.push(l.to_string()));
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("7 more bytes"), "{}", got[0]);
    }

    #[test]
    fn streaming_and_buffered_reads_agree() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let args = ["log", "--oneline", "-n", "40"];
        let Ok(code) = git_stream(here, &args, |_| true) else {
            return;
        };
        if code != Some(0) {
            return;
        }
        let mut streamed = Vec::new();
        let mut split = LineSplitter::default();
        git_stream(here, &args, |chunk| {
            split.push(chunk, |l| streamed.push(l.to_string()));
            true
        })
        .unwrap();
        split.finish(|l| streamed.push(l.to_string()));

        let buffered = git_output(here, &args).unwrap();
        let expected: Vec<String> = String::from_utf8_lossy(&buffered.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(streamed, expected);
        assert!(!streamed.is_empty(), "this repo has commits");
    }

    #[test]
    fn non_repo_is_none() {
        let dir = std::env::temp_dir().join("tty7-git-status-not-a-repo-xyz");
        let _ = std::fs::create_dir_all(&dir);
        assert_eq!(probe(&*h(), &dir), None);
    }

    #[test]
    fn missing_path_is_none() {
        assert_eq!(probe(&*h(), Path::new("/no/such/tty7/path/here")), None);
    }

    #[test]
    fn own_repo_has_a_branch_and_root() {
        let here = env!("CARGO_MANIFEST_DIR");
        if let Some(snap) = probe(&*h(), Path::new(here)) {
            assert!(!snap.branch.is_empty());
            assert!(Path::new(here).starts_with(&snap.root));
        }
    }
    #[test]
    fn repo_home_resolves_worktree_layouts() {
        let host = h();
        let host = &*host;
        let root = Path::new("/repo/.wt/feat");

        assert_eq!(
            repo_home(
                host,
                Path::new("/repo"),
                Some("/repo/.git"),
                Some("/repo/.git")
            ),
            PathBuf::from("/repo")
        );
        assert_eq!(
            repo_home(
                host,
                root,
                Some("/repo/.git/worktrees/feat"),
                Some("/repo/.git")
            ),
            PathBuf::from("/repo")
        );
        assert_eq!(
            repo_home(
                host,
                root,
                Some("/bare.git/worktrees/feat"),
                Some("/bare.git")
            ),
            PathBuf::from("/bare.git")
        );
        assert_eq!(
            repo_home(host, root, Some("/repo/.git"), None),
            root.to_path_buf()
        );
        assert_eq!(repo_home(host, root, None, None), root.to_path_buf());
    }

    /// The root every git probe answers with is the directory the *OS* names,
    /// compared as a plain `PathBuf` — which is how every consumer compares
    /// it.
    ///
    /// Not gated to any platform, deliberately. Git for Windows is MSYS2 and
    /// prints `C:/Users/…`; `Host::canonicalize` used to answer `\\?\C:\Users\
    /// …`; those are different `Prefix` components, so the two never matched
    /// and every SCM cache keyed by one missed the other. Nothing compared
    /// them on Windows, which is exactly why nobody noticed — a `#[cfg(unix)]`
    /// on this would put it straight back.
    #[test]
    fn a_probed_root_is_the_same_path_the_host_canonicalizes_to() {
        let host = h();
        let dir = std::env::temp_dir().join(format!("tty7-root-spelling-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let made = git(&*host, &dir, &["init", "--quiet"]).is_some();
        if !made {
            let _ = std::fs::remove_dir_all(&dir);
            return; // no git on this machine
        }
        assert!(super::test_support::pin_repo_config(&dir));
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let mut commit = super::test_support::PINS.to_vec();
        commit.extend_from_slice(&["commit", "--quiet", "-m", "base"]);
        assert!(git(&*host, &dir, &["add", "-A"]).is_some());
        assert!(git(&*host, &dir, &commit).is_some());

        // The one directory, under the two names this process can learn it by:
        // what the OS handed back, and what resolving it answers.
        let canonical = host.canonicalize(&dir).expect("the scratch dir resolves");

        let snap = probe(&*host, &dir).expect("a repository was just created here");
        assert_eq!(
            snap.root, canonical,
            "the probed root and the resolved directory are one key"
        );
        assert_eq!(snap.home, canonical, "and so is a non-worktree's home");

        // Asking from the resolved spelling has to reach the same answer, or
        // a pane whose cwd arrived that way lands in a second repository.
        let from_canonical =
            probe(&*host, &canonical).expect("the same repository, asked from its other name");
        assert_eq!(from_canonical.root, snap.root);

        // The other two probes answer the same question and must not disagree
        // with it: `probe_status` keys `ScmData`, `probe_diff` keys the diff
        // overlay, and a disagreement between any two of them is a re-probe
        // that never settles.
        let status = match super::status::probe_status(&*host, &dir) {
            super::status::StatusProbe::Status(status) => *status,
            other => panic!("expected a repository, got {other:?}"),
        };
        assert_eq!(status.root, snap.root, "probe_status agrees with probe");
        assert_eq!(status.home, snap.home);

        let diff = super::diff::probe_diff(&*host, &dir, &Default::default())
            .expect("an empty repository still has a diff");
        assert_eq!(diff.root, snap.root, "probe_diff agrees with probe");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
