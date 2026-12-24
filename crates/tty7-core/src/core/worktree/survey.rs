//! What deleting a checkout would lose, asked before anything is deleted.
//!
//! Git answers "is this clean" by the user's settings and by marks in the
//! index, and has nothing to say about a repository inside the checkout beyond
//! its name. A deletion cannot be decided on that, so this asks in full:
//!
//! - changes a snapshot can hold, new files included ([`Survey::dirty`]);
//! - work it cannot hold, which has to stop the removal ([`Survey::blocked`]):
//!   a repository of its own, and a submodule, whose repository goes with the
//!   worktree's, holding anything that is nowhere else;
//! - files git ignores, which go without a snapshot ([`Survey::ignored`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::include::join_rel;
use super::{exists, git, list};
use crate::core::git::diff::unquote_path;
use crate::core::git::unasked::asked_if;
use crate::host::Host;

/// Settings that would change what a deletion is decided on, for each git
/// command that takes part in one:
///
/// - `status.showUntrackedFiles=no` hides new files. `git worktree remove`
///   makes a check of its own by this setting, and has no option for it.
/// - `core.fsmonitor` has a program say which files changed.
/// - `core.quotePath` changes how paths are printed.
/// - `sparse.expectFilesOutsideOfPatterns` hides what changed in the files a
///   sparse checkout leaves out, when they are there after all.
pub(super) const PINNED: [&str; 8] = [
    "-c",
    "status.showUntrackedFiles=all",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotePath=false",
    "-c",
    "sparse.expectFilesOutsideOfPatterns=false",
];

/// Lists print this many names and count the rest.
const NAMED: usize = 3;

/// How many directories to look for a `.git` in on a remote host, where each
/// one is a round trip. A repository past that is missed.
const REMOTE_PROBES: usize = 64;

/// The ignored files of a checkout, a directory git ignores counting as one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ignored {
    /// The first few. Files come first: a directory (`target/`) can usually be
    /// built again, a `.env` cannot.
    pub named: Vec<String>,
    pub total: usize,
}

impl std::fmt::Display for Ignored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_few(f, self.named.iter(), self.total)
    }
}

/// Work a snapshot cannot hold, and so a reason not to delete the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocker {
    /// Relative to the checkout, `/`-separated.
    pub path: String,
    pub why: &'static str,
}

impl std::fmt::Display for Blocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.path, self.why)
    }
}

/// [`Blocker`]s in one line.
pub struct Blockers<'a>(pub &'a [Blocker]);

impl std::fmt::Display for Blockers<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write_few(f, self.0.iter(), self.0.len())
    }
}

fn write_few<T: std::fmt::Display>(
    f: &mut std::fmt::Formatter<'_>,
    names: impl Iterator<Item = T>,
    total: usize,
) -> std::fmt::Result {
    let mut shown = 0;
    for name in names.take(NAMED) {
        // The CLI prints this, and a file can have an escape sequence for a
        // name.
        let name = name.to_string().replace(char::is_control, "?");
        write!(f, "{}{name}", if shown == 0 { "" } else { ", " })?;
        shown += 1;
    }
    match total.saturating_sub(shown) {
        0 => Ok(()),
        more => write!(f, " (+{more})"),
    }
}

#[derive(Debug, Default)]
pub(super) struct Survey {
    pub dirty: bool,
    pub ignored: Ignored,
    pub blocked: Vec<Blocker>,
    /// Submodules of the checkout itself that are checked out.
    pub submodules: Vec<String>,
    /// `git worktree lock` keeps it.
    pub locked: bool,
}

/// Look `root` over. With `reveal`, changes the index was told to hide are
/// brought to light first. That writes the index, so it is for a checkout
/// about to be deleted and not for one only being asked about. `asked` is
/// whether the user asked at all, see [`crate::core::git::unasked`].
pub(super) fn survey(
    host: &dyn Host,
    root: &Path,
    asked: bool,
    reveal: bool,
) -> Result<Survey, String> {
    let mut look = Look {
        host,
        root,
        asked,
        reveal,
        probes: REMOTE_PROBES,
        files: Vec::new(),
        dirs: Vec::new(),
        ignored: 0,
        blocked: BTreeMap::new(),
        submodules: Vec::new(),
    };
    let dirty = look.checkout(root, "")?;
    // A worktree of this same repo is found even inside an ignored directory.
    let mut locked = false;
    for other in list(host, root)? {
        if other.path == root {
            locked = other.locked;
        } else if let Ok(rel) = other.path.strip_prefix(root) {
            let rel: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
            let rel = rel.join("/");
            for path in meant(host, root, &rel) {
                if exists(host, &path)? {
                    look.blocked.entry(rel).or_insert("a worktree");
                    break;
                }
            }
        }
    }
    let mut named = look.files;
    named.append(&mut look.dirs);
    named.truncate(NAMED);
    Ok(Survey {
        dirty,
        ignored: Ignored {
            named,
            total: look.ignored,
        },
        blocked: look
            .blocked
            .into_iter()
            .map(|(path, why)| Blocker { path, why })
            .collect(),
        submodules: look.submodules,
        locked,
    })
}

struct Look<'a> {
    host: &'a dyn Host,
    root: &'a Path,
    asked: bool,
    reveal: bool,
    probes: usize,
    files: Vec<String>,
    dirs: Vec<String>,
    ignored: usize,
    blocked: BTreeMap<String, &'static str>,
    submodules: Vec<String>,
}

impl Look<'_> {
    /// One checkout, and through its index the submodules in it. `rel` is
    /// where it sits in the one asked about. Says whether it has changes.
    fn checkout(&mut self, dir: &Path, rel: &str) -> Result<bool, String> {
        let host = self.host;
        let within = |path: &str| match rel {
            "" => path.to_string(),
            _ => format!("{rel}/{path}"),
        };
        let index = Index::read(host, dir)?;
        if self.reveal {
            index.reveal(host, dir)?;
        }

        let mut changed = false;
        let mut nested = Vec::new();
        let mut ignored_dirs = Vec::new();
        lines(
            host,
            dir,
            &asked_if(
                self.asked,
                &[
                    "status",
                    "--porcelain",
                    // Every new file by name, which leaves a `/` at the end for
                    // one thing only: a repository, which git does not enter.
                    "--untracked-files=all",
                    // A directory that matches a pattern is not entered either.
                    "--ignored=matching",
                    "--ignore-submodules=none",
                ],
            ),
            &mut |line| {
                let (Some(code), Some(path)) = (line.get(..2), line.get(3..)) else {
                    return;
                };
                let path = unquote_path(path);
                let as_dir = path.strip_suffix('/');
                if code != "!!" {
                    changed = true;
                    nested.extend(as_dir.filter(|_| code == "??").map(str::to_string));
                    return;
                }
                self.ignored += 1;
                let few = match as_dir {
                    Some(_) => &mut self.dirs,
                    None => &mut self.files,
                };
                if few.len() < NAMED {
                    few.push(within(&path));
                }
                ignored_dirs.extend(as_dir.map(str::to_string));
            },
        )?;

        // Git passes over a `.git` in a directory it ignores or has files of
        // its own in, so those are looked at one by one.
        for d in ignored_dirs.into_iter().chain(index.dirs) {
            for dir in meant(host, dir, &d) {
                if self.has_git(&dir)? {
                    nested.push(d);
                    break;
                }
            }
        }
        for d in nested {
            self.blocked
                .entry(within(&d))
                .or_insert("a git repository of its own");
        }

        for link in index.links {
            let path = join_rel(host, dir, &link);
            let name = within(&link);
            match host.stat(&path) {
                Ok(meta) if meta.is_dir && !meta.is_symlink => {}
                // Gone, or something else now: an ordinary change.
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if not_utf8(&link) {
                        self.blocked
                            .insert(name, "a submodule whose name is not UTF-8");
                    }
                    continue;
                }
                Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
            }
            let held = host
                .read_dir(&path, None)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let why = if held.is_empty() {
                continue;
            } else if !held.iter().any(|e| e.name == ".git") {
                // Git does not look into the directory of a submodule that is
                // not checked out, and takes nothing in it for a change.
                "a submodule that is not checked out, with files in it"
            } else if self.checkout(&path, &name)? {
                "a submodule with uncommitted changes"
            } else if unpushed(host, &path)? {
                "a submodule with commits that no remote branch has"
            } else {
                if rel.is_empty() {
                    self.submodules.push(link);
                }
                continue;
            };
            self.blocked.insert(name, why);
        }
        Ok(changed)
    }

    fn has_git(&mut self, dir: &Path) -> Result<bool, String> {
        if !self.host.id().is_local() {
            if self.probes == 0 {
                return Ok(false);
            }
            self.probes -= 1;
        }
        Ok(exists(self.host, &self.host.join(dir, ".git"))?
            // Behind a link to somewhere else it is not deleted.
            && !self
                .host
                .canonicalize(dir)
                .is_ok_and(|real| !real.starts_with(self.root)))
    }
}

/// What the index of a checkout says that its status does not.
#[derive(Default)]
struct Index {
    /// Submodules, and repositories added like one.
    links: BTreeSet<String>,
    /// Every directory with tracked files in it, the top one left out.
    dirs: BTreeSet<String>,
    /// Files marked skip-worktree.
    skipped: Vec<String>,
    /// Some files are marked assume-unchanged.
    assumed: bool,
}

impl Index {
    fn read(host: &dyn Host, dir: &Path) -> Result<Index, String> {
        let mut index = Index::default();
        let mut past = false;
        // `<tag> <mode> <object> <stage>\t<path>`
        lines(host, dir, &["ls-files", "-v", "--stage"], &mut |line| {
            let Some((entry, path)) = line.split_once('\t') else {
                return;
            };
            let path = unquote_path(path);
            // `dir` itself, as a submodule: git went past a `.git` it can do
            // nothing with, and answers for the checkout around it.
            past |= path == "./";
            let mut inner = path.as_str();
            while let Some((parent, _)) = inner.rsplit_once('/') {
                if !index.dirs.insert(parent.to_string()) {
                    break;
                }
                inner = parent;
            }
            index.assumed |= entry.starts_with(|c: char| c.is_ascii_lowercase());
            if entry.get(2..).is_some_and(|e| e.starts_with("160000 ")) {
                index.links.insert(path);
            } else if entry.starts_with(['S', 's']) {
                index.skipped.push(path);
            }
        })?;
        match past {
            true => Err(format!("git cannot read {}", dir.display())),
            false => Ok(index),
        }
    }

    /// Take the marks off that keep git from looking at a file, so that its
    /// status shows what changed and `git add` takes it. `core.ignoreStat`
    /// puts one on every file git writes.
    fn reveal(&self, host: &dyn Host, dir: &Path) -> Result<(), String> {
        // A sparse checkout marks the files it leaves out, and git itself takes
        // the mark off one that is there after all.
        let sparse = || {
            git(host, dir, &["config", "--type=bool", "core.sparseCheckout"])
                .is_ok_and(|v| v == "true")
        };
        if !self.skipped.is_empty() && !sparse() {
            let mut there: Vec<&str> = Vec::new();
            for path in &self.skipped {
                if is_there(host, &join_rel(host, dir, path))? {
                    there.push(path);
                } else if not_utf8(path) {
                    return Err(format!(
                        "git is told to skip {path}, and its name is not UTF-8"
                    ));
                }
            }
            for some in there.chunks(100) {
                let mut args = vec!["update-index", "--no-skip-worktree", "--"];
                args.extend(some);
                git(host, dir, &args)?;
            }
        }
        if self.assumed {
            // Takes the mark off the files that did change.
            let args = ["update-index", "-q", "--unmerged", "--really-refresh"];
            git(host, dir, &args)?;
        }
        Ok(())
    }
}

/// Whether there is anything at `path`, a link to nothing included.
fn is_there(host: &dyn Host, path: &Path) -> Result<bool, String> {
    if host.stat(path).is_ok() {
        return Ok(true);
    }
    // A stat goes through links, and fails for other reasons too. The
    // directory says what is in it.
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(false);
    };
    match host.read_dir(dir, None) {
        Ok(held) => Ok(held.iter().any(|e| e.name.as_str() == name)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(e) => Err(format!("cannot read {}: {e}", dir.display())),
    }
}

/// Whether `path` can be the text of a name that is not UTF-8. That text is
/// all there is of such a name here, and leads nowhere on disk.
fn not_utf8(path: &str) -> bool {
    path.contains(char::REPLACEMENT_CHARACTER)
}

/// What `rel`, a path git printed, can stand for in `dir`: itself, and on this
/// machine each name that is not UTF-8 and reads like it. A remote host only
/// gives the text of a name.
fn meant(host: &dyn Host, dir: &Path, rel: &str) -> Vec<PathBuf> {
    if !not_utf8(rel) || !host.id().is_local() {
        return vec![join_rel(host, dir, rel)];
    }
    let mut found = vec![dir.to_path_buf()];
    for part in rel.split('/') {
        if !not_utf8(part) {
            found.iter_mut().for_each(|path| path.push(part));
            continue;
        }
        found = found
            .iter()
            .filter_map(|path| std::fs::read_dir(path).ok())
            .flat_map(|held| held.flatten())
            .filter(|e| e.file_name().to_string_lossy() == part)
            .map(|e| e.path())
            .collect();
    }
    found
}

/// Whether a branch, the stash or a detached HEAD has a commit that no
/// remote-tracking branch does. A tag is no proof that a commit is pushed.
fn unpushed(host: &dyn Host, dir: &Path) -> Result<bool, String> {
    let ours = |more: &[&str]| {
        let mut args = vec!["rev-list", "--max-count=1", "--ignore-missing"];
        args.extend(more);
        args.extend(["HEAD", "refs/stash", "--branches", "--not", "--remotes"]);
        git(host, dir, &args).map(|out| !out.is_empty())
    };
    if !ours(&[])? {
        return Ok(false);
    }
    // `git submodule update --depth 1` fetches the one commit it needs by its
    // id, and no branch has it. The commit has no parent here; one made on top
    // of it does.
    if git(host, dir, &["rev-parse", "--is-shallow-repository"])? == "true" {
        return ours(&["--min-parents=1"]);
    }
    Ok(true)
}

fn lines(
    host: &dyn Host,
    dir: &Path,
    args: &[&str],
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let pinned: Vec<&str> = PINNED.iter().chain(args).copied().collect();
    match host.git_lines(dir, &pinned, on_line) {
        Ok(Some(0)) => Ok(()),
        // A stream has no stderr. Ask again for what was wrong.
        Ok(_) => Err(git(host, dir, &pinned)
            .err()
            .unwrap_or_else(|| format!("git {} failed in {}", args.join(" "), dir.display()))),
        Err(e) => Err(format!("failed to run git: {e}")),
    }
}
