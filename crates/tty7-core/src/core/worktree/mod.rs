//! Worktrees tty7 makes: one per task, under `<repo>/.tty7/worktrees/<name>`.
//!
//! - **Create** starts from the remote's default branch, fetched first
//!   ([`defaults`]): a new task starts from what is merged, not from whatever
//!   the current checkout happens to be on. Then the `.worktreeinclude` files
//!   come over ([`include`]), and the first pane runs `.tty7/setup` before the
//!   agent ([`setup`]).
//! - **Remove** files a snapshot of the checkout, uncommitted work included,
//!   under `refs/tty7/trash/<name>` before deleting anything, so even "Discard
//!   Changes & Remove" can be undone with `git checkout refs/tty7/trash/<name>`.
//!   A name that was used before has a snapshot there already, which is never
//!   overwritten: the next ones are `<name>@2`, `<name>@3` ([`Removed`] says).
//!   Work a snapshot cannot hold stops the removal ([`survey`]), and so does a
//!   snapshot that fails, unless there is nothing in it that no ref has. Files
//!   git ignores do not: they go, and the user is told which.
//! - **Names** that tty7 picks are never reused: that snapshot ref retires the
//!   name. An agent keys its session history by directory, and a new worktree
//!   at an old path would open onto another task's conversations. A name that
//!   is typed in can be an old one.

pub mod include;
#[cfg(test)]
mod no_answer_tests;
pub mod setup;
mod survey;

use std::path::{Path, PathBuf};

use crate::core::codename::Names;
use crate::core::git::git_path;
use crate::daemon::protocol::PaneInfo;
use crate::host::Host;
use survey::Survey;
pub use survey::{Blocker, Blockers, Ignored};

/// Where the worktrees are, from the main checkout and as git spells it.
const MANAGED: &str = ".tty7/worktrees";

/// Where removed worktrees leave their last state.
const TRASH_REFS: &str = "refs/tty7/trash";

#[derive(Debug)]
pub struct NewWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub main_root: PathBuf,
    pub carried: include::Carried,
}

/// What [`remove`] did beyond deleting the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// The ref holding the checkout's last state.
    pub snapshot: Option<String>,
    /// `git branch -d` refused: the branch has commits nothing else has.
    pub branch_kept: bool,
    /// Files that went with the checkout and are not in the snapshot.
    pub ignored: Ignored,
}

#[derive(Debug, Clone)]
pub struct WorktreeRequest {
    pub name: String,
    pub branch: String,
    pub base: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeDefaults {
    pub name: String,
    pub base: String,
    pub dir: PathBuf,
    /// The repo has a `.tty7/setup`.
    pub has_setup: bool,
    /// Without one, the install its lockfile suggests.
    pub setup_hint: Option<&'static str>,
}

fn managed_root(host: &dyn Host, main_root: &Path) -> PathBuf {
    include::join_rel(host, main_root, MANAGED)
}

fn git(host: &dyn Host, dir: &Path, args: &[&str]) -> Result<String, String> {
    match host.git(dir, args) {
        Ok(out) if out.success() => Ok(out.stdout_trimmed()),
        Ok(out) => Err(out.stderr_trimmed()),
        Err(e) => Err(format!("failed to run git: {e}")),
    }
}

fn exists(host: &dyn Host, path: &Path) -> Result<bool, String> {
    host.exists(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn branch_exists(host: &dyn Host, repo_root: &Path, name: &str) -> bool {
    git(
        host,
        repo_root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
    .is_ok()
}

#[derive(Debug, Clone)]
pub struct ManagedWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub main_root: PathBuf,
    pub dirty: bool,
    /// Files git ignores, which a removal deletes for good.
    pub ignored: Ignored,
    /// What [`remove`] refuses over, `force` or not.
    pub blocked: Vec<Blocker>,
}

/// The tty7 worktree `cwd` is in, if it is in one. Nobody has to have asked
/// for it, see [`crate::core::git::unasked`].
pub fn managed(host: &dyn Host, cwd: &Path) -> Option<ManagedWorktree> {
    let (path, branch, main_root) = locate(host, cwd)?;
    looked_over(host, path, branch, main_root, false)
        .inspect_err(|e| log::warn!("{e}"))
        .ok()
}

fn looked_over(
    host: &dyn Host,
    path: PathBuf,
    branch: String,
    main_root: PathBuf,
    asked: bool,
) -> Result<ManagedWorktree, String> {
    let found = survey::survey(host, &path, asked, false)
        .map_err(|e| format!("cannot look {} over: {e}", path.display()))?;
    Ok(ManagedWorktree {
        path,
        branch,
        main_root,
        dirty: found.dirty,
        ignored: found.ignored,
        blocked: found.blocked,
    })
}

/// Its checkout, its branch and the main checkout.
fn locate(host: &dyn Host, cwd: &Path) -> Option<(PathBuf, String, PathBuf)> {
    let (cwd, true) = nearest(host, cwd).ok()?? else {
        return None;
    };
    let suffix = host.join(Path::new(".tty7"), "worktrees");
    if !cwd.ancestors().any(|a| a.ends_with(&suffix)) {
        return None;
    }
    let path = git_path(
        host,
        &git(host, &cwd, &["rev-parse", "--show-toplevel"]).ok()?,
    );
    let main_root = git(
        host,
        &path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .map(|d| git_path(host, &d))?
    .parent()?
    .to_path_buf();
    if !path.starts_with(managed_root(host, &main_root)) {
        return None;
    }
    let branch = git(host, &path, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    Some((path, branch, main_root))
}

/// The live panes of `panes` that work in the checkout at `path`, or in a
/// directory below it. A worktree with one in it is not to be removed, whoever
/// asks. `Err` is a host that does not say, and no reason to think it is free.
pub fn occupants(host: &dyn Host, path: &Path, panes: &[PaneInfo]) -> Result<Vec<u64>, String> {
    let live: Vec<_> = panes
        .iter()
        .filter(|p| p.alive)
        .filter_map(|p| Some((p.pane_id, p.cwd.as_deref()?)))
        .collect();
    inside(host, path, &live)
}

/// [`occupants`] for directories alone.
pub fn occupied(host: &dyn Host, path: &Path, cwds: &[PathBuf]) -> Result<bool, String> {
    let cwds: Vec<_> = cwds.iter().map(|c| ((), c.as_path())).collect();
    inside(host, path, &cwds).map(|found| !found.is_empty())
}

fn inside<T: Copy>(host: &dyn Host, path: &Path, cwds: &[(T, &Path)]) -> Result<Vec<T>, String> {
    let unknown = |at: &Path, e| format!("cannot tell where {} is: {e}", at.display());
    let real = host.canonicalize(path).map_err(|e| unknown(path, e))?;
    let mut found = Vec::new();
    for (who, cwd) in cwds {
        // By its name too: a shell stays in a directory that was deleted from
        // under it, and what is left to look up is only what was above that.
        if cwd.starts_with(path)
            || nearest(host, cwd)
                .map_err(|e| unknown(cwd, e))?
                .is_some_and(|(c, _)| c.starts_with(&real))
        {
            found.push(*who);
        }
    }
    Ok(found)
}

/// The deepest directory of `cwd` that is there, where it is on disk, and
/// whether that is as far as `cwd` tells. A pane tells its directory as text,
/// and a name that is not UTF-8 leaves U+FFFD in it, which finds nothing: such
/// a pane is still somewhere below. Any other directory that is not found was
/// deleted, perhaps from under the shell in it.
///
/// `Err` is a host that did not answer, `None` one that cannot look there.
fn nearest(host: &dyn Host, cwd: &Path) -> std::io::Result<Option<(PathBuf, bool)>> {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionReset, InvalidData, NotADirectory, NotConnected, NotFound, TimedOut,
        UnexpectedEof,
    };
    let garbled =
        |text: &std::ffi::OsStr| text.to_string_lossy().contains(char::REPLACEMENT_CHARACTER);
    let mut at = cwd;
    let mut told = true;
    loop {
        match host.canonicalize(at) {
            Ok(found) => return Ok(Some((found, told))),
            Err(e) => match e.kind() {
                NotFound | NotADirectory => {}
                BrokenPipe | ConnectionReset | InvalidData | NotConnected | TimedOut
                | UnexpectedEof => return Err(e),
                // Root's directories, say. `Other` as well: it can be the
                // host's own trouble, but a remote one also says it of a loop
                // of links, and one pane in such a place would keep every
                // worktree of the machine from being removed.
                _ if !garbled(at.as_os_str()) => return Ok(None),
                _ => {}
            },
        }
        told = at.file_name().is_some_and(garbled);
        let Some(parent) = at.parent() else {
            return Ok(None);
        };
        at = parent;
    }
}

/// Why [`remove`] would refuse over what the checkout holds, or over a lock,
/// if it would: for a caller with something to undo first. The snapshot or git
/// can still fail after this. Unlike [`find`] this sees a change the index was
/// told to hide, and takes the mark off, so it is for a checkout about to be
/// deleted.
pub fn check_removal(host: &dyn Host, wt: &ManagedWorktree, force: bool) -> Result<(), String> {
    last_look(host, wt, force).map(drop)
}

fn last_look(host: &dyn Host, wt: &ManagedWorktree, force: bool) -> Result<Survey, String> {
    let now = survey::survey(host, &wt.path, true, true)
        .map_err(|e| format!("could not look the worktree over, so nothing was removed: {e}"))?;
    if !now.blocked.is_empty() {
        return Err(format!(
            "{} has work in it that cannot be saved, so nothing was removed: {}",
            wt.path.display(),
            Blockers(&now.blocked)
        ));
    }
    if now.locked {
        return Err(format!(
            "{} is locked; `git worktree unlock` it first",
            wt.path.display()
        ));
    }
    if now.dirty && !force {
        return Err(format!("{} has uncommitted changes", wt.path.display()));
    }
    Ok(now)
}

pub fn remove(host: &dyn Host, wt: &ManagedWorktree, force: bool) -> Result<Removed, String> {
    let path = wt.path.to_str().ok_or("worktree path is not valid UTF-8")?;
    // `wt` is what the user was asked about, and the answer can take hours.
    let now = last_look(host, wt, force)?;
    // Uncommitted work is only thrown away once it is safe somewhere else.
    let snapshot = match snapshot(host, wt, &now) {
        Ok(r) => Some(r),
        Err(e) if now.dirty => {
            return Err(format!(
                "could not save the uncommitted changes, so nothing was removed: {e}"
            ));
        }
        Err(e) if !commit_has_a_ref(host, wt) => {
            return Err(format!(
                "could not save the commit it is on, and found no branch or other ref that has it, \
                 so nothing was removed: {e}"
            ));
        }
        Err(e) => {
            log::warn!("no snapshot of {}: {e}", wt.path.display());
            None
        }
    };
    let mut args = survey::PINNED.to_vec();
    args.extend(["worktree", "remove"]);
    if force {
        args.push("--force");
    }
    args.push(path);
    git(host, &wt.main_root, &args)?;
    let branch_kept =
        wt.branch != "HEAD" && git(host, &wt.main_root, &["branch", "-d", &wt.branch]).is_err();
    Ok(Removed {
        snapshot,
        branch_kept,
        ignored: now.ignored,
    })
}

/// Whether the commit the checkout is on outlasts it. On a detached HEAD it
/// may be in no ref, and HEAD and its log go with the checkout. So do refs of
/// the checkout's own, `refs/bisect/*` for one, hence the look from the main one.
fn commit_has_a_ref(host: &dyn Host, wt: &ManagedWorktree) -> bool {
    git(host, &wt.path, &["rev-parse", "HEAD"])
        .and_then(|commit| {
            let refs = ["for-each-ref", "--count=1", "--contains", &commit];
            git(host, &wt.main_root, &refs)
        })
        .is_ok_and(|found| !found.is_empty())
}

/// File the checkout's state under [`TRASH_REFS`]: its commit, or a
/// stash-shaped commit on top of it when there are changes, untracked files
/// included. Returns the ref.
fn snapshot(host: &dyn Host, wt: &ManagedWorktree, now: &Survey) -> Result<String, String> {
    let name = wt
        .path
        .file_name()
        .ok_or("worktree has no name")?
        .to_string_lossy()
        .into_owned();
    const MESSAGE: &str = "tty7: removed worktree";
    let head = || git(host, &wt.path, &["rev-parse", "HEAD"]);
    let run = |args: &[&str]| git(host, &wt.path, &[&survey::PINNED[..], args].concat());
    let commit = if now.dirty {
        // `add` can leave out a submodule that is set to be ignored.
        for some in now.submodules.chunks(100) {
            let mut args = vec!["update-index", "--"];
            args.extend(some.iter().map(String::as_str));
            run(&args)?;
        }
        // `stash create` only sees the index. The checkout is about to go, so
        // staging everything in it costs nothing.
        run(&["add", "-A"])?;
        let stash = run(&["stash", "create", MESSAGE]).unwrap_or_default();
        if !stash.is_empty() {
            stash
        } else {
            // `stash` has nothing to say of a submodule moved to another
            // commit, and fails over a directory that is a link now. The
            // index has both.
            let tree = run(&["write-tree"])?;
            if tree == run(&["rev-parse", "HEAD^{tree}"])? {
                head()?
            } else {
                run(&[
                    "-c",
                    "user.name=tty7",
                    "-c",
                    "user.email=tty7@localhost",
                    "commit-tree",
                    "-p",
                    "HEAD",
                    "-m",
                    MESSAGE,
                    &tree,
                ])?
            }
        }
    } else {
        head()?
    };
    let taken = retired(host, &wt.main_root);
    file(host, &wt.main_root, &name, &commit, &taken)
}

/// Point a new ref at `commit`: `<name>`, or `<name>@2` and so on where that
/// is one of `taken`. A ref that is there can be all that is left of somebody's
/// work, and `taken` is only what was there a moment ago, so git is told as
/// well that there must be none: that is what the empty old value says.
fn file(
    host: &dyn Host,
    main_root: &Path,
    name: &str,
    commit: &str,
    taken: &[String],
) -> Result<String, String> {
    let mut nth = 1;
    loop {
        let name = match nth {
            1 => name.to_string(),
            _ => format!("{name}@{nth}"),
        };
        nth += 1;
        if taken.contains(&name) {
            continue;
        }
        let refname = format!("{TRASH_REFS}/{name}");
        let Err(e) = git(host, main_root, &["update-ref", &refname, commit, ""]) else {
            return Ok(refname);
        };
        // Taken since, or by a name that differs in case alone where the file
        // system does not tell those apart.
        if git(
            host,
            main_root,
            &["rev-parse", "--verify", "--quiet", &refname],
        )
        .is_err()
        {
            return Err(e);
        }
    }
}

/// One checkout of a repo, as `git worktree list` knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub path: PathBuf,
    /// `None` on a detached HEAD.
    pub branch: Option<String>,
    /// The repo's main checkout.
    pub main: bool,
    /// Made by tty7, under `.tty7/worktrees/`.
    pub managed: bool,
    /// `git worktree lock` keeps it from being removed.
    pub locked: bool,
}

/// Every checkout of the repo `cwd` is in, the main one first.
pub fn list(host: &dyn Host, cwd: &Path) -> Result<Vec<Listed>, String> {
    let (_, dir) = repo_dir(host, cwd)?;
    let out = git(host, cwd, &["worktree", "list", "--porcelain"])?;
    let mut found: Vec<Listed> = Vec::new();
    for line in out.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            let path = git_path(host, path);
            found.push(Listed {
                managed: path.starts_with(&dir),
                main: found.is_empty(),
                path,
                branch: None,
                locked: false,
            });
        } else if line == "locked" || line.starts_with("locked ") {
            if let Some(last) = found.last_mut() {
                last.locked = true;
            }
        } else if let (Some(branch), Some(last)) = (line.strip_prefix("branch "), found.last_mut())
        {
            last.branch = Some(branch.trim_start_matches("refs/heads/").to_string());
        }
    }
    Ok(found)
}

/// The tty7 worktree `target` names: a path, or a name under the repo's
/// `.tty7/worktrees/`.
pub fn find(host: &dyn Host, cwd: &Path, target: &str) -> Result<ManagedWorktree, String> {
    let as_path = Path::new(target);
    let path = if host.is_absolute(as_path) || target.contains(['/', '\\']) {
        as_path.to_path_buf()
    } else {
        host.join(&repo_dir(host, cwd)?.1, target)
    };
    if !exists(host, &path)? {
        return Err(format!("no worktree at {}", path.display()));
    }
    let (path, branch, main_root) = locate(host, &path)
        .ok_or_else(|| format!("{} is not a worktree tty7 made", path.display()))?;
    looked_over(host, path, branch, main_root, true)
}

/// Names removed worktrees left behind.
fn retired(host: &dyn Host, repo_root: &Path) -> Vec<String> {
    git(
        host,
        repo_root,
        &["for-each-ref", "--format=%(refname:strip=3)", TRASH_REFS],
    )
    .map(|out| out.lines().map(str::to_string).collect())
    .unwrap_or_default()
}

fn repo_dir(host: &dyn Host, cwd: &Path) -> Result<(PathBuf, PathBuf), String> {
    let repo_root = git(host, cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|_| "not inside a git repository".to_string())?;
    let repo_root = git_path(host, &repo_root);
    let main_root = git(
        host,
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()
    .map(|d| git_path(host, &d))
    .and_then(|d| d.parent().map(Path::to_path_buf))
    .unwrap_or_else(|| repo_root.clone());
    let dir = managed_root(host, &main_root);
    Ok((repo_root, dir))
}

pub fn defaults(host: &dyn Host, cwd: &Path) -> Result<WorktreeDefaults, String> {
    let (repo_root, dir) = repo_dir(host, cwd)?;
    let retired = retired(host, &repo_root);
    let name = Names::new().unique(|name| {
        retired.iter().any(|r| r == name)
            || branch_exists(host, &repo_root, name)
            // Only a suggestion: `create` looks again.
            || host.exists(&host.join(&dir, name)).unwrap_or(false)
    });
    let has_setup = setup::find(host, &repo_root).is_some();
    Ok(WorktreeDefaults {
        name,
        base: default_base(host, &repo_root),
        dir,
        has_setup,
        setup_hint: (!has_setup)
            .then(|| setup::hint(host, &repo_root))
            .flatten(),
    })
}

/// The remote's default branch (`origin/main`), or the current branch when
/// there is no remote to start from.
fn default_base(host: &dyn Host, repo_root: &Path) -> String {
    let verify = |r: &str| git(host, repo_root, &["rev-parse", "--verify", "--quiet", r]).is_ok();
    git(
        host,
        repo_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .ok()
    .or_else(|| {
        ["main", "master"]
            .into_iter()
            .find(|b| verify(&format!("refs/remotes/origin/{b}")))
            .map(|b| format!("origin/{b}"))
    })
    .unwrap_or_else(|| {
        git(host, repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "HEAD".to_string())
    })
}

/// Bring `base` up to date when it is a remote-tracking branch. Best effort:
/// offline, the local copy of the ref is still a fine place to start.
fn refresh(host: &dyn Host, repo_root: &Path, base: &str) {
    let tracking = format!("refs/remotes/{base}");
    if git(
        host,
        repo_root,
        &["rev-parse", "--verify", "--quiet", &tracking],
    )
    .is_err()
    {
        return;
    }
    let Some((remote, branch)) = base.split_once('/') else {
        return;
    };
    let _ = host.git_with_deadline(
        repo_root,
        &["fetch", "--quiet", "--no-tags", remote, branch],
        std::time::Duration::from_secs(15),
    );
}

/// Keep `.tty7/worktrees/` out of `git status` without a file in the tree,
/// so the repo's `.tty7/setup` stays committable. Repos set up before this
/// carry a `.tty7/.gitignore` of `*`, which hid the setup script too.
///
/// The other rules in that file are the user's. If it cannot be read it stays as
/// it is, and all that costs is a directory `git status` calls untracked.
fn exclude(host: &dyn Host, main_root: &Path) -> Result<(), String> {
    let common = git(
        host,
        main_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let info = host.join(&git_path(host, &common), "info");
    let file = host.join(&info, "exclude");
    let failed = |e| format!("{}: {e}", file.display());
    if let Some(rules) = excluding(host.read_file(&file, 1 << 20)).map_err(failed)? {
        // Through a link the file is emptied before it is filled. What the link
        // leads to is replaced in one go, if a file can be made beside it. Not
        // by a name that did not survive the way from the host: that can be the
        // name of another file.
        let lossy = |p: &Path| p.to_string_lossy().contains(char::REPLACEMENT_CHARACTER);
        let real = match host.canonicalize(&file) {
            Ok(real) if !lossy(&real) => real,
            _ => file.clone(),
        };
        let _ = host.create_dir(&info, true);
        host.write_file(&real, &rules).map_err(failed)?;
    }
    // Only now, or a failure above would leave nothing that hides them.
    let legacy = host.join(&host.join(main_root, ".tty7"), ".gitignore");
    if host.read_file(&legacy, 64).is_ok_and(|b| b == b"*\n") {
        let _ = host.remove(&legacy, false);
    }
    Ok(())
}

/// What to write to the exclude file after `read`ing it: what it holds, and the
/// line for the worktrees after that. `None` if it has the line. In bytes, since
/// git does not ask for UTF-8.
///
/// Only a file that is not there counts as empty. Any other that cannot be read
/// may hold rules.
fn excluding(read: std::io::Result<Vec<u8>>) -> std::io::Result<Option<Vec<u8>>> {
    const LINE: &[u8] = b"/.tty7/worktrees/";
    let mut rules = match read {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        read => read?,
    };
    if rules
        .split(|b| *b == b'\n')
        .any(|l| l.trim_ascii_end() == LINE)
    {
        return Ok(None);
    }
    if rules.last().is_some_and(|b| *b != b'\n') {
        rules.push(b'\n');
    }
    rules.extend_from_slice(LINE);
    rules.push(b'\n');
    Ok(Some(rules))
}

pub fn create(host: &dyn Host, cwd: &Path, req: &WorktreeRequest) -> Result<NewWorktree, String> {
    if req.name.is_empty() || req.name == "." || req.name == ".." || req.name.contains(['/', '\\'])
    {
        return Err(format!("invalid worktree name \"{}\"", req.name));
    }
    let (repo_root, dir) = repo_dir(host, cwd)?;
    let main_root = dir
        .parent()
        .and_then(Path::parent)
        .expect(".tty7/worktrees sits two levels under the main checkout")
        .to_path_buf();
    let path = host.join(&dir, &req.name);
    // The first line of a worktree's tab is typed and opens with a `cd` here
    // (`setup::launch_line`).
    if path.to_string_lossy().contains(char::is_control) {
        return Err(format!("the path {path:?} has a control character"));
    }
    host.create_dir(&dir, true)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    if let Err(e) = exclude(host, &main_root) {
        log::warn!("could not have git ignore {}: {e}", dir.display());
    }

    if exists(host, &path)? {
        return Err(format!("{} already exists", path.display()));
    }
    refresh(host, &repo_root, &req.base);
    git(
        host,
        &repo_root,
        &[
            "worktree",
            "add",
            // Starting from `origin/main` must not make the branch track it:
            // its first push belongs on a branch of its own name.
            "--no-track",
            "-b",
            &req.branch,
            path.to_str().ok_or("worktree path is not valid UTF-8")?,
            &req.base,
        ],
    )?;
    let carried = include::carry(host, &main_root, &path);
    Ok(NewWorktree {
        path,
        branch: req.branch.clone(),
        main_root,
        carried,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tty7-wt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plain(p: &Path) -> PathBuf {
        let s = p.to_string_lossy();
        PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string())
    }

    fn sh(dir: &Path, args: &[&str]) {
        assert!(
            std::process::Command::new(args[0])
                .args(&args[1..])
                .current_dir(dir)
                .output()
                .unwrap()
                .status
                .success(),
            "command failed: {args:?}"
        );
    }

    fn temp_repo(name: &str) -> PathBuf {
        let dir = scratch(name);
        sh(&dir, &["git", "init", "-q"]);
        assert!(crate::core::git::test_support::pin_repo_config(&dir));
        // The setting that would make git call a checkout with new files in it
        // clean. Nothing here may go by it.
        sh(&dir, &["git", "config", "status.showUntrackedFiles", "no"]);
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        sh(&dir, &["git", "add", "."]);
        sh(&dir, &["git", "commit", "-q", "-m", "init"]);
        dir
    }

    /// The test's own look at a checkout, whatever the repo is set to.
    fn status(dir: &Path) -> String {
        git(
            &*h(),
            dir,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .unwrap()
    }

    /// A repository with a commit in it.
    fn init(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        sh(dir, &["git", "init", "-q"]);
        assert!(crate::core::git::test_support::pin_repo_config(dir));
        sh(dir, &["git", "commit", "-q", "--allow-empty", "-m", "own"]);
    }

    /// `repo` with a submodule at `lib`, and a worktree of it. The submodule
    /// is checked out there with `update` arguments, if any are given.
    fn with_submodule(name: &str, update: Option<&[&str]>) -> (PathBuf, PathBuf, PathBuf) {
        let lib = temp_repo(&format!("{name}-lib"));
        std::fs::write(lib.join("a.txt"), "newer").unwrap();
        sh(&lib, &["git", "commit", "-q", "-a", "-m", "newer"]);
        let repo = temp_repo(name);
        let path = lib.to_str().unwrap().replace('\\', "/");
        let url = format!("file:///{}", path.trim_start_matches('/'));
        const FILES: [&str; 3] = ["git", "-c", "protocol.file.allow=always"];
        let add = ["submodule", "add", "-q", &url, "lib"];
        sh(&repo, &[&FILES[..], &add].concat());
        // Not on the tip, so that there is something to move it to.
        sh(&repo.join("lib"), &["git", "checkout", "-q", "HEAD~1"]);
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "lib"]);
        let wt = create(&*h(), &repo, &req("sub-wt")).unwrap().path;
        if let Some(update) = update {
            let init = ["submodule", "update", "-q", "--init"];
            sh(&wt, &[&FILES[..], &init, update].concat());
            assert!(crate::core::git::test_support::pin_repo_config(
                &wt.join("lib")
            ));
        }
        (lib, repo, wt)
    }

    fn h() -> crate::host::SharedHost {
        crate::host::local::LocalHost::new()
    }

    /// This machine, and on Unix the same one as a remote host as well.
    fn hosts() -> Vec<crate::host::SharedHost> {
        #[allow(unused_mut)]
        let mut hosts = vec![h()];
        #[cfg(unix)]
        {
            let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            std::thread::spawn(move || crate::host::server::serve(server, h()));
            let hello = crate::daemon::control::ControlHello::host_rpc("tok", "test");
            let remote = crate::host::remote::RemoteHost::over_unix(client, "itself", &hello);
            hosts.push(remote.unwrap().into_shared());
        }
        hosts
    }

    fn req(name: &str) -> WorktreeRequest {
        WorktreeRequest {
            name: name.into(),
            branch: name.into(),
            base: "HEAD".into(),
        }
    }

    #[test]
    fn defaults_proposes_fresh_name_current_branch_and_target_dir() {
        let h = h();
        let repo = temp_repo("dflt");
        let d = defaults(&*h, &repo).unwrap();
        assert!(!branch_exists(&*h, &repo, &d.name));
        let head = git(&*h, &repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(d.base, head);
        let canon = plain(&std::fs::canonicalize(&repo).unwrap());
        assert_eq!(plain(&d.dir), canon.join(".tty7").join("worktrees"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_makes_worktree_on_new_branch_inside_the_repo() {
        let h = h();
        let repo = temp_repo("repo");
        let wt = create(&*h, &repo, &req("quiet-otter")).unwrap();
        assert!(wt.path.join("a.txt").exists());
        assert!(branch_exists(&*h, &repo, &wt.branch));
        let canon = plain(&std::fs::canonicalize(&repo).unwrap());
        assert_eq!(plain(&wt.path), canon.join(".tty7/worktrees/quiet-otter"));
        let head = git(&*h, &wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(head, wt.branch);
        assert!(!canon.join(".tty7/.gitignore").exists());
        let exclude = std::fs::read_to_string(canon.join(".git/info/exclude")).unwrap();
        assert_eq!(
            exclude
                .lines()
                .filter(|l| *l == "/.tty7/worktrees/")
                .count(),
            1
        );
        assert_eq!(status(&repo), "");
        assert!(
            create(&*h, &repo, &req("quiet-otter"))
                .unwrap_err()
                .contains("already exists")
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_honors_custom_branch_and_base() {
        let h = h();
        let repo = temp_repo("base");
        sh(&repo, &["git", "branch", "stable"]);
        std::fs::write(repo.join("b.txt"), "b").unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "second"]);
        let wt = create(
            &*h,
            &repo,
            &WorktreeRequest {
                name: "my-dir".into(),
                branch: "feat/my-branch".into(),
                base: "stable".into(),
            },
        )
        .unwrap();
        assert_eq!(wt.path.file_name().unwrap().to_str().unwrap(), "my-dir");
        let head = git(&*h, &wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(head, "feat/my-branch");
        assert!(wt.path.join("a.txt").exists());
        assert!(!wt.path.join("b.txt").exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_rejects_escaping_names() {
        let h = h();
        let repo = temp_repo("names");
        for bad in ["", ".", "..", "a/b", "a\\b"] {
            let mut r = req("x");
            r.name = bad.into();
            assert!(
                create(&*h, &repo, &r)
                    .unwrap_err()
                    .contains("invalid worktree name"),
                "{bad:?} should be rejected"
            );
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_refuses_a_path_that_cannot_be_typed() {
        let h = h();
        let repo = temp_repo("ctl");
        let mut r = req("fine");
        r.name = "a\tb".into();
        assert!(
            create(&*h, &repo, &r)
                .unwrap_err()
                .contains("control character")
        );
        assert!(!repo.join(".tty7").exists(), "nothing was made first");
        assert!(!branch_exists(&*h, &repo, "fine"));
        let _ = std::fs::remove_dir_all(&repo);

        // Windows has no such directory names.
        #[cfg(unix)]
        {
            let repo = temp_repo("ctl\u{3}repo");
            assert!(
                create(&*h, &repo, &req("fine"))
                    .unwrap_err()
                    .contains("control character")
            );
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    #[test]
    fn create_from_a_linked_worktree_lands_in_the_main_repo() {
        let h = h();
        let repo = temp_repo("nest");
        let first = create(&*h, &repo, &req("first-wt")).unwrap();
        let second = create(&*h, &first.path, &req("second-wt")).unwrap();
        assert_eq!(second.path.parent().unwrap(), first.path.parent().unwrap());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn managed_resolves_managed_checkouts_and_remove_cleans_up() {
        let h = h();
        let repo = temp_repo("mg");
        let wt = create(&*h, &repo, &req("mg-wt")).unwrap();
        assert!(managed(&*h, &repo).is_none());
        let own = scratch("mg-own");
        let _ = std::fs::remove_dir_all(&own);
        sh(
            &repo,
            &[
                "git",
                "worktree",
                "add",
                "-b",
                "own-branch",
                own.to_str().unwrap(),
            ],
        );
        assert!(managed(&*h, &own).is_none());
        let sub = wt.path.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let m = managed(&*h, &sub).unwrap();
        assert_eq!(m.branch, wt.branch);
        assert_eq!(m.path, wt.path);
        assert!(!m.dirty);
        std::fs::write(wt.path.join("b.txt"), "b").unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        assert!(m.dirty);
        assert!(remove(&*h, &m, false).is_err());
        remove(&*h, &m, true).unwrap();
        assert!(!wt.path.exists());
        assert!(!branch_exists(&*h, &repo, &wt.branch));
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&own);
    }

    #[test]
    fn writes_survive_the_optional_locks_invariant() {
        let h = h();
        let repo = temp_repo("locks");

        let wt = create(&*h, &repo, &req("lock-wt")).unwrap();
        assert!(wt.path.join("a.txt").exists());

        let list = git(&*h, &repo, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(
            list.lines()
                .any(|l| l.starts_with("branch ") && l.ends_with(&wt.branch)),
            "worktree list must show the new checkout: {list}"
        );

        std::fs::write(wt.path.join("c.txt"), "c").unwrap();
        git(&*h, &wt.path, &["add", "."]).unwrap();
        git(
            &*h,
            &wt.path,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "c",
            ],
        )
        .unwrap();
        assert_eq!(status(&wt.path), "");

        let m = managed(&*h, &wt.path).unwrap();
        remove(&*h, &m, false).unwrap();
        assert!(!wt.path.exists());
        assert!(branch_exists(&*h, &repo, &wt.branch));
        let plain_wt = create(&*h, &repo, &req("lock-wt2")).unwrap();
        let m = managed(&*h, &plain_wt.path).unwrap();
        remove(&*h, &m, false).unwrap();
        assert!(!branch_exists(&*h, &repo, &plain_wt.branch));

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn occupied_detects_live_cwds_inside_the_worktree() {
        let h = h();
        let repo = temp_repo("occ");
        let wt = create(&*h, &repo, &req("occ-wt")).unwrap();
        let inside = wt.path.join("deep");
        std::fs::create_dir_all(&inside).unwrap();
        let occupied = |cwds: &[PathBuf]| occupied(&*h, &wt.path, cwds).unwrap();
        assert!(occupied(&[repo.clone(), inside]));
        assert!(!occupied(std::slice::from_ref(&repo)));
        // Deleted from under the shell in it, which is there all the same.
        assert!(occupied(&[wt.path.join("gone")]));
        assert!(!occupied(&[repo.join("gone")]));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn occupants_are_the_live_panes_by_where_they_are_not_by_how_they_say_it() {
        let h = h();
        let repo = temp_repo("occupants");
        let wt = create(&*h, &repo, &req("busy-wt")).unwrap();
        let sibling = create(&*h, &repo, &req("busy-wt-2")).unwrap();
        std::fs::create_dir(wt.path.join("deep")).unwrap();
        let pane = |pane_id, cwd: Option<PathBuf>, alive| PaneInfo {
            pane_id,
            cwd,
            title: String::new(),
            osc_title: None,
            alive,
            owner: None,
        };
        let mut panes = vec![
            pane(1, Some(wt.path.clone()), true),
            pane(2, Some(wt.path.join("deep")), true),
            pane(3, Some(wt.path.clone()), false),
            pane(4, Some(sibling.path), true),
            pane(5, Some(repo.clone()), true),
            pane(6, None, true),
        ];
        let mut inside = vec![1, 2];
        if cfg!(unix) {
            let link = repo.join("link");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&wt.path, &link).unwrap();
            panes.push(pane(7, Some(link.join("deep")), true));
            inside.push(7);
        }
        assert_eq!(occupants(&*h, &wt.path, &panes).unwrap(), inside);
        assert!(occupants(&*h, &wt.path.join("gone"), &panes).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The shell is still in there, by whatever name it went in. What is left
    /// above another worktree that was removed is not this one.
    #[cfg(unix)]
    #[test]
    fn a_shell_in_a_deleted_directory_counts_where_that_was() {
        let h = h();
        let repo = temp_repo("deleted");
        let wt = create(&*h, &repo, &req("deleted-wt")).unwrap();
        let link = repo.join("link");
        std::os::unix::fs::symlink(&wt.path, &link).unwrap();
        let all = repo.join("all");
        std::os::unix::fs::symlink(wt.path.parent().unwrap(), &all).unwrap();
        let occupied = |cwd: PathBuf| occupied(&*h, &wt.path, &[cwd]).unwrap();
        assert!(occupied(link.join("gone")));
        assert!(occupied(all.join("deleted-wt/gone/deep")));
        assert!(!occupied(all.join("removed-wt/deep")));
        assert!(!occupied(wt.path.with_file_name("removed-wt").join("deep")));
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A machine that goes away half way through, or answers something else,
    /// has said nothing about the panes that were left. One that cannot look
    /// into a directory has: that is not the worktree, which it has just found.
    #[cfg(unix)]
    #[test]
    fn a_host_that_does_not_say_is_not_one_with_nobody_in() {
        use crate::daemon::control::{
            CONTROL_VERSION, ControlClientMsg, ControlHello, ControlHelloOk, ControlReply,
            ControlServerMsg, ReplyOk, WireError, WireErrorKind,
        };
        /// The worktree is found, and `then` is what is said of the pane.
        fn asked(then: Option<ControlReply>) -> Result<bool, String> {
            let (mut server, client) = std::os::unix::net::UnixStream::pair().unwrap();
            std::thread::spawn(move || {
                let _ = ControlClientMsg::read(&mut server);
                let _ = ControlServerMsg::HelloOk(ControlHelloOk {
                    control_version: CONTROL_VERSION,
                    protocol_version: crate::daemon::protocol::PROTOCOL_VERSION,
                    build: "fake-peer".into(),
                    separator: '/',
                    home: "/home/fake".into(),
                    features: Vec::new(),
                    instance: "fake-instance".into(),
                })
                .encode(&mut server);
                let found = ControlReply::Ok(ReplyOk::Path("/repo/wt".into()));
                for reply in [Some(found), then].into_iter().flatten() {
                    if let Ok(ControlClientMsg::Request { req_id, .. }) =
                        ControlClientMsg::read(&mut server)
                    {
                        let _ = ControlServerMsg::Response { req_id, reply }.encode(&mut server);
                    }
                }
            });
            let hello = ControlHello::host_rpc("tok", "test");
            let host = crate::host::remote::RemoteHost::over_unix(client, "gone", &hello).unwrap();
            occupied(
                &*host,
                Path::new("/repo/wt"),
                &[PathBuf::from("/link/to/wt")],
            )
        }
        assert!(asked(None).is_err());
        assert!(asked(Some(ControlReply::Ok(ReplyOk::Unit))).is_err());
        let failed = |kind| asked(Some(ControlReply::Err(WireError::new(kind, "no"))));
        assert!(failed(WireErrorKind::TimedOut).is_err());
        assert_eq!(failed(WireErrorKind::PermissionDenied), Ok(false));
        assert_eq!(failed(WireErrorKind::Other), Ok(false));
    }

    /// A pane in a directory whose name is not UTF-8 tells it with U+FFFD for
    /// what does not decode, and no such path exists.
    #[test]
    fn a_cwd_told_only_in_part_still_occupies_the_worktree() {
        let h = h();
        let repo = temp_repo("occ-lossy");
        let wt = create(&*h, &repo, &req("occ-lossy-wt")).unwrap();
        let occupied = |cwd: PathBuf| occupied(&*h, &wt.path, &[cwd]).unwrap();
        assert!(occupied(wt.path.join("sub\u{fffd}")));
        assert!(occupied(wt.path.join("sub\u{fffd}/deep")));
        assert!(!occupied(repo.join("sub\u{fffd}")));
        let found = managed(&*h, &wt.path.join("sub\u{fffd}/deep")).expect("the worktree");
        assert_eq!(found.path, wt.path);
        assert!(managed(&*h, &repo.join("sub\u{fffd}")).is_none());

        // A name can also have U+FFFD in it on disk. What is gone below it
        // is gone.
        let named = wt.path.join("named\u{fffd}");
        std::fs::create_dir(&named).unwrap();
        assert!(managed(&*h, &named).is_some());
        assert!(managed(&*h, &named.join("gone")).is_none());
        assert!(occupied(named));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_outside_a_repo_errors() {
        let h = h();
        let plain = scratch("plain");
        let err = create(&*h, &plain, &req("x")).unwrap_err();
        assert_eq!(err, "not inside a git repository");
        assert_eq!(
            defaults(&*h, &plain).unwrap_err(),
            "not inside a git repository"
        );
        let _ = std::fs::remove_dir_all(&plain);
    }

    #[test]
    fn create_carries_worktreeinclude_matches_that_git_ignores() {
        let h = h();
        let repo = temp_repo("incl");
        std::fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\nlocal/\n").unwrap();
        std::fs::write(
            repo.join(".worktreeinclude"),
            ".env\n.env.local\nnode_modules/\n/local/cfg/*.json\nloose.txt\n",
        )
        .unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "include"]);
        for (file, body) in [
            (".env", "A=1"),
            (".env.local", "B=2"),
            (".env.other", "C=3"),
            ("node_modules/x/y.js", "y"),
            ("local/cfg/a.json", "{}"),
            ("local/cfg/b.txt", "b"),
            ("loose.txt", "not ignored"),
        ] {
            let p = repo.join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("x/y.js", repo.join("node_modules/link.js")).unwrap();

        let wt = create(&*h, &repo, &req("incl-wt")).unwrap();
        let mut copied = wt.carried.copied.clone();
        copied.sort();
        assert_eq!(
            copied,
            [".env", ".env.local", "local/cfg/a.json", "node_modules"]
        );
        assert!(wt.carried.skipped.is_empty(), "{:?}", wt.carried.skipped);
        assert_eq!(
            std::fs::read_to_string(wt.path.join(".env")).unwrap(),
            "A=1"
        );
        assert!(wt.path.join("node_modules/x/y.js").exists());
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(wt.path.join("node_modules/link.js"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(wt.path.join("local/cfg/a.json").exists());
        assert!(!wt.path.join("local/cfg/b.txt").exists());
        assert!(!wt.path.join(".env.other").exists());
        assert!(!wt.path.join("loose.txt").exists());
        assert_eq!(status(&wt.path), "");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_snapshots_the_checkout_and_retires_its_name() {
        let h = h();
        let repo = temp_repo("snap");
        let wt = create(&*h, &repo, &req("snap-wt")).unwrap();
        std::fs::write(wt.path.join("a.txt"), "changed").unwrap();
        std::fs::write(wt.path.join("new.txt"), "untracked").unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        assert!(remove(&*h, &m, false).unwrap_err().contains("uncommitted"));
        assert!(retired(&*h, &repo).is_empty());

        let removed = remove(&*h, &m, true).unwrap();
        assert_eq!(removed.snapshot.as_deref(), Some("refs/tty7/trash/snap-wt"));
        assert!(!removed.branch_kept);
        assert!(!wt.path.exists());
        let show = |f: &str| {
            git(
                &*h,
                &repo,
                &["show", &format!("refs/tty7/trash/snap-wt:{f}")],
            )
        };
        assert_eq!(show("a.txt").unwrap(), "changed");
        assert_eq!(show("new.txt").unwrap(), "untracked");
        assert_eq!(retired(&*h, &repo), ["snap-wt"]);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_name_used_again_keeps_every_snapshot_it_left() {
        let h = h();
        let repo = temp_repo("again");
        let mut kept = Vec::new();
        for text in ["first", "second", "third"] {
            let wt = create(&*h, &repo, &req("again-wt")).unwrap();
            std::fs::write(wt.path.join("a.txt"), text).unwrap();
            let wt = managed(&*h, &wt.path).unwrap();
            kept.push((remove(&*h, &wt, true).unwrap().snapshot.unwrap(), text));
        }
        // One with nothing to save files its commit all the same.
        let wt = create(&*h, &repo, &req("again-wt")).unwrap();
        let wt = managed(&*h, &wt.path).unwrap();
        kept.push((remove(&*h, &wt, false).unwrap().snapshot.unwrap(), "a"));
        let refs: Vec<_> = kept.iter().map(|(at, _)| at.as_str()).collect();
        assert_eq!(
            refs,
            [
                "refs/tty7/trash/again-wt",
                "refs/tty7/trash/again-wt@2",
                "refs/tty7/trash/again-wt@3",
                "refs/tty7/trash/again-wt@4",
            ]
        );
        for (at, text) in kept {
            sh(&repo, &["git", "checkout", "-q", &at, "--", "."]);
            assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// As when two removals run at once: both looked before either filed.
    #[test]
    fn a_snapshot_filed_since_the_look_is_not_overwritten() {
        let h = h();
        let repo = temp_repo("race");
        let first = git(&*h, &repo, &["rev-parse", "HEAD"]).unwrap();
        sh(&repo, &["git", "commit", "-q", "--allow-empty", "-m", "2"]);
        let second = git(&*h, &repo, &["rev-parse", "HEAD"]).unwrap();
        for (commit, filed) in [(&first, "race-wt"), (&second, "race-wt@2")] {
            let at = file(&*h, &repo, "race-wt", commit, &[]).unwrap();
            assert_eq!(at, format!("refs/tty7/trash/{filed}"));
        }
        for (commit, filed) in [(first, "race-wt"), (second, "race-wt@2")] {
            let at = format!("refs/tty7/trash/{filed}");
            assert_eq!(git(&*h, &repo, &["rev-parse", &at]).unwrap(), commit);
        }
        // A name git takes for no ref has no next one either.
        assert!(file(&*h, &repo, "race..wt", "HEAD", &[]).is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// HEAD is all that has a commit made on a detached one, and it goes with
    /// the checkout. A name with two dots in it makes no ref.
    #[test]
    fn a_commit_no_ref_has_is_not_removed_unsaved() {
        let h = h();
        let repo = temp_repo("detached");
        let wt = create(
            &*h,
            &repo,
            &WorktreeRequest {
                name: "no..ref".into(),
                ..req("detached-wt")
            },
        )
        .unwrap();
        sh(&wt.path, &["git", "checkout", "-q", "--detach"]);
        sh(
            &wt.path,
            &["git", "commit", "-q", "--allow-empty", "-m", "c"],
        );
        // A ref of the checkout's own goes with it too.
        sh(&wt.path, &["git", "update-ref", "refs/bisect/bad", "HEAD"]);
        let m = managed(&*h, &wt.path).unwrap();
        assert!(!m.dirty);
        for force in [false, true] {
            let refused = remove(&*h, &m, force).unwrap_err();
            assert!(refused.contains("nothing was removed"), "{refused}");
        }
        assert!(wt.path.exists());

        sh(&wt.path, &["git", "branch", "saved"]);
        assert_eq!(remove(&*h, &m, false).unwrap().snapshot, None);
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_reports_a_branch_it_had_to_keep() {
        let h = h();
        let repo = temp_repo("kept");
        let wt = create(&*h, &repo, &req("kept-wt")).unwrap();
        std::fs::write(wt.path.join("c.txt"), "c").unwrap();
        sh(&wt.path, &["git", "add", "."]);
        sh(&wt.path, &["git", "commit", "-q", "-m", "c"]);
        let removed = remove(&*h, &managed(&*h, &wt.path).unwrap(), false).unwrap();
        assert!(removed.branch_kept);
        assert!(branch_exists(&*h, &repo, "kept-wt"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn defaults_start_from_the_remote_default_branch_and_create_fetches_it() {
        let h = h();
        let upstream = temp_repo("up");
        let clone = scratch("clone");
        sh(
            clone.parent().unwrap(),
            &[
                "git",
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let d = defaults(&*h, &clone).unwrap();
        let expected = git(
            &*h,
            &clone,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
        .unwrap();
        assert_eq!(d.base, expected);

        // Upstream moves on after the clone; the worktree still starts there.
        std::fs::write(upstream.join("later.txt"), "l").unwrap();
        sh(&upstream, &["git", "add", "."]);
        sh(&upstream, &["git", "commit", "-q", "-m", "later"]);
        let mut r = req("fresh-wt");
        r.base = d.base.clone();
        let wt = create(&*h, &clone, &r).unwrap();
        assert!(wt.path.join("later.txt").exists());
        assert!(git(&*h, &wt.path, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_err());
        let _ = std::fs::remove_dir_all(&upstream);
        let _ = std::fs::remove_dir_all(&clone);
    }

    #[test]
    fn list_and_find_see_the_managed_checkouts() {
        let h = h();
        let repo = temp_repo("list");
        let wt = create(&*h, &repo, &req("list-wt")).unwrap();
        let listed = list(&*h, &wt.path).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].main && !listed[0].managed);
        assert!(!listed[1].main && listed[1].managed);
        assert_eq!(listed[1].branch.as_deref(), Some("list-wt"));
        assert_eq!(plain(&listed[1].path), plain(&wt.path));

        assert_eq!(find(&*h, &repo, "list-wt").unwrap().branch, "list-wt");
        assert_eq!(
            find(&*h, &repo, wt.path.to_str().unwrap()).unwrap().branch,
            "list-wt"
        );
        assert!(
            find(&*h, &repo, "nope")
                .unwrap_err()
                .contains("no worktree")
        );
        let tmp = repo.to_str().unwrap();
        assert!(
            find(&*h, &repo, tmp)
                .unwrap_err()
                .contains("not a worktree tty7 made")
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn create_replaces_the_legacy_catch_all_gitignore() {
        let h = h();
        let repo = temp_repo("legacy");
        std::fs::create_dir_all(repo.join(".tty7")).unwrap();
        std::fs::write(repo.join(".tty7/.gitignore"), "*\n").unwrap();
        std::fs::write(repo.join(".tty7/setup"), "#!/bin/sh\n").unwrap();
        create(&*h, &repo, &req("legacy-wt")).unwrap();
        create(&*h, &repo, &req("legacy-wt2")).unwrap();
        assert!(!repo.join(".tty7/.gitignore").exists());
        assert_eq!(status(&repo), "?? .tty7/");
        let exclude = std::fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
        assert_eq!(
            exclude
                .lines()
                .filter(|l| *l == "/.tty7/worktrees/")
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    const EXCLUDED: &[u8] = b"/.tty7/worktrees/\n";

    #[test]
    fn the_exclude_file_keeps_every_byte_and_gets_one_line_more() {
        for h in hosts() {
            let repo = temp_repo("excl");
            let file = repo.join(".git/info/exclude");
            for (nth, (had, between)) in [
                (&b"*.o\n"[..], ""),
                (b"*.o\r\n", ""),
                (b"no line end", "\n"),
                (b"caf\xe9\n\xff\xfe*.log\n", ""),
                (b"", ""),
            ]
            .into_iter()
            .enumerate()
            {
                std::fs::write(&file, had).unwrap();
                create(&*h, &repo, &req(&format!("excl-{nth}"))).unwrap();
                let now = std::fs::read(&file).unwrap();
                let want = [had, between.as_bytes(), EXCLUDED].concat();
                assert_eq!(now, want, "{}", had.escape_ascii());
            }

            for has_it in [
                &b"/.tty7/worktrees/ \r\n*.o"[..],
                b"\xff\n/.tty7/worktrees/",
            ] {
                std::fs::write(&file, has_it).unwrap();
                exclude(&*h, &repo).unwrap();
                assert_eq!(std::fs::read(&file).unwrap(), has_it);
            }

            std::fs::remove_dir_all(repo.join(".git/info")).unwrap();
            exclude(&*h, &repo).unwrap();
            assert_eq!(std::fs::read(&file).unwrap(), EXCLUDED);
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// Rules nobody could read are still rules, and no reason to do without
    /// the worktree.
    #[test]
    fn an_exclude_file_that_cannot_be_read_stays_as_it_is() {
        for h in hosts() {
            let repo = temp_repo("excl-unread");
            let file = repo.join(".git/info/exclude");
            // What hid the worktrees before stays too, as long as nothing else
            // does.
            let legacy = repo.join(".tty7/.gitignore");
            std::fs::create_dir(repo.join(".tty7")).unwrap();
            std::fs::write(&legacy, "*\n").unwrap();

            let big = b"*.o\n".repeat((1 << 18) + 1);
            std::fs::write(&file, &big).unwrap();
            let wt = create(&*h, &repo, &req("excl-big")).unwrap();
            assert!(wt.path.join("a.txt").exists());
            assert!(std::fs::read(&file).unwrap() == big, "it was written to");
            assert!(legacy.exists());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |mode| {
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap()
                };
                std::fs::write(&file, "*.o\n").unwrap();
                // It can be written, and that is what must not be done.
                mode(0o200);
                // Root reads it all the same.
                if std::fs::read(&file).is_err() {
                    let wt = create(&*h, &repo, &req("excl-closed")).unwrap();
                    assert!(wt.path.join("a.txt").exists());
                    mode(0o600);
                    assert_eq!(std::fs::read(&file).unwrap(), b"*.o\n");
                    assert!(legacy.exists());
                }
                mode(0o600);
            }

            std::fs::write(&file, "*.o\n").unwrap();
            create(&*h, &repo, &req("excl-again")).unwrap();
            assert!(!legacy.exists());
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    #[test]
    fn only_an_exclude_file_that_is_not_there_has_no_rules() {
        use std::io::ErrorKind::*;
        assert_eq!(excluding(Err(NotFound.into())).unwrap().unwrap(), EXCLUDED);
        for kind in [
            TimedOut,
            ConnectionReset,
            NotConnected,
            PermissionDenied,
            FileTooLarge,
            InvalidInput,
            Other,
        ] {
            assert_eq!(excluding(Err(kind.into())).unwrap_err().kind(), kind);
        }
    }

    /// A write through a link empties the file first, and whatever stops it
    /// there leaves the user without rules. Here a file can be made beside the
    /// one it leads to, so that one is replaced instead.
    #[cfg(unix)]
    #[test]
    fn an_exclude_file_that_is_a_link_stays_one_and_is_not_emptied() {
        use std::os::unix::fs::MetadataExt;
        for h in hosts() {
            let repo = temp_repo("excl-link");
            let file = repo.join(".git/info/exclude");
            let real = repo.join(".git/rules");
            std::fs::write(&real, "*.o\n").unwrap();
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink("../rules", &file).unwrap();
            let was = std::fs::metadata(&real).unwrap().ino();
            create(&*h, &repo, &req("excl-link-wt")).unwrap();
            assert_eq!(
                std::fs::read_link(&file).unwrap(),
                Path::new("../rules"),
                "still a link"
            );
            let want = [b"*.o\n", EXCLUDED].concat();
            assert_eq!(std::fs::read(&real).unwrap(), want);
            let is = std::fs::metadata(&real).unwrap().ino();
            assert_ne!(is, was, "written in place");
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// A remote host tells the real path as text, and what is not UTF-8 in it
    /// comes out as the name of another file.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exclude_file_with_a_name_that_is_not_utf8_is_not_mistaken_for_another() {
        use std::os::unix::ffi::OsStrExt;
        for h in hosts() {
            let repo = temp_repo("excl-name");
            let file = repo.join(".git/info/exclude");
            let name = std::ffi::OsStr::from_bytes(b"rules-\xff");
            let real = repo.join(".git").join(name);
            let other = repo.join(".git/rules-\u{fffd}");
            std::fs::write(&real, "*.o\n").unwrap();
            std::fs::write(&other, "other").unwrap();
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(Path::new("..").join(name), &file).unwrap();
            create(&*h, &repo, &req("excl-name-wt")).unwrap();
            let want = [b"*.o\n", EXCLUDED].concat();
            assert_eq!(std::fs::read(&real).unwrap(), want);
            assert_eq!(std::fs::read(&other).unwrap(), b"other");
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// A name that keeps it short if a worktree is ever copied into itself
    /// again: that goes on until the path is too long.
    fn deep(name: &str) -> String {
        format!("{name}-{}", "x".repeat(60))
    }

    #[test]
    fn no_rule_brings_the_other_worktrees_or_the_new_one_along() {
        for h in hosts() {
            let repo = temp_repo("incl-self");
            let old = create(&*h, &repo, &req("old")).unwrap().path;
            std::fs::write(old.join("b.local"), "old").unwrap();
            for file in [".env", ".tty7/setup", ".tty7/cache/c.local"] {
                let file = repo.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "own").unwrap();
            }
            let env = &[".env"][..];
            let all = &[".env", ".tty7/cache", ".tty7/setup"][..];
            for (nth, (ignored, rules, want)) in [
                (".env\n", "*\n", env),
                (".env\n", "**\n", env),
                (".env\n", ".*\n", env),
                (".env\n", ".env\n.tty7/\n", env),
                (".env\n", ".env\n/.tty7/worktrees/\n", env),
                // Nothing under `.tty7/` is for the repo to keep here.
                (".env\n.tty7/\n", "*\n", all),
                (".env\n.tty7/\n", ".env\n.tty7/\n", all),
                (".env\n.tty7/\n", "/.tty7/setup\n", &[".tty7/setup"]),
                (
                    ".env\n.tty7/\n",
                    "/.tty7/**/*.local\n",
                    &[".tty7/cache/c.local"],
                ),
                (
                    ".env\n.tty7/\n",
                    "/.tty7/worktrees/old/b.local\n.env\n",
                    env,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                std::fs::write(repo.join(".gitignore"), ignored).unwrap();
                std::fs::write(repo.join(".worktreeinclude"), rules).unwrap();
                let wt = create(&*h, &repo, &req(&deep(&nth.to_string()))).unwrap();
                let mut copied = wt.carried.copied.clone();
                copied.sort();
                assert_eq!(copied, want, "{ignored:?} {rules:?}");
                assert_eq!(wt.carried.skipped, [], "{ignored:?} {rules:?}");
                for file in want {
                    assert!(wt.path.join(file).exists(), "{file}");
                }
                assert!(!wt.path.join(".tty7/worktrees").exists(), "{rules:?}");
            }
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// The directory the worktrees are in can be a link to one with a name a
    /// rule asks for.
    #[cfg(unix)]
    #[test]
    fn a_directory_with_the_new_worktree_in_it_is_not_copied() {
        for h in hosts() {
            let repo = temp_repo("incl-link");
            std::fs::write(repo.join(".gitignore"), ".env\n/store/\n").unwrap();
            std::fs::write(repo.join(".worktreeinclude"), "*\n").unwrap();
            std::fs::write(repo.join(".env"), "own").unwrap();
            std::fs::create_dir_all(repo.join("store/wts")).unwrap();
            std::fs::create_dir(repo.join(".tty7")).unwrap();
            std::os::unix::fs::symlink("../store/wts", repo.join(".tty7/worktrees")).unwrap();
            let wt = create(&*h, &repo, &req(&deep("link"))).unwrap();
            assert!(wt.path.join("a.txt").exists());
            assert_eq!(wt.carried.copied, [".env"]);
            let why = "the new worktree is inside it";
            assert_eq!(wt.carried.skipped, [("store".into(), why.into())]);
            assert!(!wt.path.join("store").exists());
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// The commit a worktree is made from can have a link where the main
    /// checkout has a directory or a file of its own.
    #[cfg(unix)]
    #[test]
    fn nothing_is_copied_through_a_link_out_of_the_new_worktree() {
        for h in hosts() {
            let repo = temp_repo("incl-out");
            let outside = scratch("incl-outside");
            let link = |to: &Path, at: &str| {
                std::os::unix::fs::symlink(to, repo.join(at)).unwrap();
            };
            sh(&repo, &["git", "checkout", "-q", "-b", "links"]);
            link(&outside, ".tty7");
            link(&outside, "conf");
            link(&outside.join("env"), ".env");
            // This one stays inside, and nothing is wrong with it.
            std::fs::create_dir(repo.join("kept")).unwrap();
            std::fs::write(repo.join("kept/b.txt"), "b").unwrap();
            link(Path::new("kept"), "within");
            sh(&repo, &["git", "add", "."]);
            sh(&repo, &["git", "commit", "-q", "-m", "links"]);
            sh(&repo, &["git", "checkout", "-q", "-"]);

            let own = [".env", ".tty7/setup", "conf/deep/c", "conf/c", "within/c"];
            for file in own {
                let file = repo.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "own").unwrap();
            }
            std::fs::write(repo.join(".gitignore"), ".env\n.tty7/\nc\n").unwrap();
            std::fs::write(repo.join(".worktreeinclude"), ".env\n.tty7/\nc\n").unwrap();
            let wt = create(
                &*h,
                &repo,
                &WorktreeRequest {
                    base: "links".into(),
                    ..req("incl-out-wt")
                },
            )
            .unwrap();
            let left: Vec<_> = std::fs::read_dir(&outside).unwrap().collect();
            assert!(left.is_empty(), "{left:?}");
            let out = "a link there leads out of the new worktree";
            let mut skipped = wt.carried.skipped.clone();
            skipped.sort();
            let want = [
                (".env", "there is a link there that leads nowhere"),
                (".tty7/setup", out),
                ("conf/c", out),
                ("conf/deep/c", out),
            ];
            assert_eq!(skipped, want.map(|(p, why)| (p.into(), why.into())));
            assert_eq!(wt.carried.copied, ["within/c"]);
            assert!(wt.path.join("kept/c").exists());
            let _ = std::fs::remove_dir_all(&repo);
            let _ = std::fs::remove_dir_all(&outside);
        }
    }

    /// This machine as a remote host that once does not say: the first time it
    /// is asked `what` about `about`, the answer is `says`.
    #[cfg(unix)]
    struct Stalls {
        machine: crate::host::SharedHost,
        what: &'static str,
        about: PathBuf,
        says: std::io::ErrorKind,
        done: std::sync::atomic::AtomicBool,
    }

    #[cfg(unix)]
    impl Stalls {
        fn answer<T>(
            &self,
            what: &str,
            p: &Path,
            answer: impl FnOnce() -> std::io::Result<T>,
        ) -> std::io::Result<T> {
            use std::sync::atomic::Ordering;
            if what == self.what && p == self.about && !self.done.swap(true, Ordering::SeqCst) {
                return Err(self.says.into());
            }
            answer()
        }
    }

    #[cfg(unix)]
    mod stalls {
        use super::Stalls;
        use crate::host::*;
        use std::io;
        use std::path::{Path, PathBuf};

        impl Host for Stalls {
            fn id(&self) -> HostId {
                HostId::from_connection_key("stalls")
            }
            fn separator(&self) -> char {
                self.machine.separator()
            }
            fn is_absolute(&self, p: &Path) -> bool {
                self.machine.is_absolute(p)
            }
            fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<Entry>> {
                self.answer("read_dir", dir, || self.machine.read_dir(dir, root))
            }
            fn stat(&self, p: &Path) -> io::Result<Meta> {
                self.answer("stat", p, || self.machine.stat(p))
            }
            fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
                self.answer("read_file", p, || self.machine.read_file(p, max_bytes))
            }
            fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
                self.answer("canonicalize", p, || self.machine.canonicalize(p))
            }
            fn search(
                &self,
                _: &[PathBuf],
                _: &str,
                _: usize,
                _: usize,
                _: bool,
            ) -> io::Result<Vec<SearchHit>> {
                unimplemented!()
            }
            fn search_content(
                &self,
                _: &[PathBuf],
                _: &ContentQuery,
                _: &ContentLimits,
            ) -> io::Result<ContentResults> {
                unimplemented!()
            }
            fn write_file(&self, p: &Path, bytes: &[u8]) -> io::Result<Meta> {
                self.machine.write_file(p, bytes)
            }
            fn create_file_new(&self, p: &Path) -> io::Result<()> {
                self.machine.create_file_new(p)
            }
            fn create_dir(&self, p: &Path, recursive: bool) -> io::Result<()> {
                self.machine.create_dir(p, recursive)
            }
            fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
                self.machine.rename(from, to)
            }
            fn remove(&self, p: &Path, recursive: bool) -> io::Result<()> {
                self.machine.remove(p, recursive)
            }
            fn repo_root(&self, p: &Path) -> io::Result<Option<PathBuf>> {
                self.machine.repo_root(p)
            }
            fn git(&self, cwd: &Path, args: &[&str]) -> io::Result<Output> {
                self.machine.git(cwd, args)
            }
            fn shells(&self) -> io::Result<ShellInventory> {
                unimplemented!()
            }
            fn watch(&self, _: &[PathBuf]) -> io::Result<WatchSub> {
                unimplemented!()
            }
        }
    }

    /// The next question it answers again, and the copy would go ahead.
    #[cfg(unix)]
    #[test]
    fn nothing_is_copied_while_the_host_does_not_say_where_it_would_go() {
        use std::io::ErrorKind::{PermissionDenied, TimedOut};
        // What is asked, about what in the main checkout or in the new
        // worktree, and what is not copied then.
        for (nth, (what, main, about, says, not_copied)) in [
            ("stat", true, "store", TimedOut, "store"),
            ("canonicalize", true, "store", TimedOut, "store"),
            ("stat", false, "store", TimedOut, "store"),
            ("canonicalize", false, "conf", TimedOut, "conf/c"),
            ("canonicalize", false, "conf", PermissionDenied, "conf/c"),
            ("read_dir", false, "conf", TimedOut, "conf/c"),
            ("stat", false, "conf/c", TimedOut, "conf/c"),
            ("canonicalize", false, "", TimedOut, "conf/c store"),
        ]
        .into_iter()
        .enumerate()
        {
            let repo = temp_repo(&format!("incl-stall-{nth}"));
            std::fs::create_dir(repo.join("conf")).unwrap();
            std::fs::write(repo.join("conf/b.txt"), "b").unwrap();
            std::fs::write(repo.join(".gitignore"), "c\n/store/\n").unwrap();
            sh(&repo, &["git", "add", "."]);
            sh(&repo, &["git", "commit", "-q", "-m", "conf"]);
            std::fs::write(repo.join("conf/c"), "own").unwrap();
            std::fs::write(repo.join(".worktreeinclude"), "c\n/store/\n").unwrap();
            std::fs::create_dir_all(repo.join("store/wts")).unwrap();
            std::fs::create_dir(repo.join(".tty7")).unwrap();
            std::os::unix::fs::symlink("../store/wts", repo.join(".tty7/worktrees")).unwrap();
            // As git spells it, and so the code that asks.
            let root = repo_dir(&*h(), &repo).unwrap().0;
            let name = deep("stall");
            let within = if main {
                root
            } else {
                managed_root(&*h(), &root).join(&name)
            };
            let host = Stalls {
                machine: h(),
                what,
                about: match about {
                    "" => within,
                    _ => within.join(about),
                },
                says,
                done: Default::default(),
            };
            let wt = create(&host, &repo, &req(&name)).unwrap();
            assert!(host.done.into_inner(), "{what} {about}: never asked");
            for rel in ["conf/c", "store"] {
                let said = wt.carried.skipped.iter().find(|(p, _)| p == rel);
                let said = said.map_or("", |(_, why)| why.as_str());
                let want = if not_copied.split(' ').any(|p| p == rel) {
                    match says {
                        TimedOut => "timed out",
                        // It is not said why, only what could not be looked up.
                        _ => "/conf",
                    }
                } else if rel == "store" {
                    "the new worktree is inside it"
                } else {
                    ""
                };
                assert!(said.ends_with(want), "{what} {about}: {rel}: {said}");
                assert_eq!(said.is_empty(), want.is_empty(), "{what} {about}: {rel}");
                let there = wt.path.join(rel).exists();
                assert_eq!(there, want.is_empty(), "{what} {about}: {rel}");
            }
            let _ = std::fs::remove_dir_all(&repo);
        }
    }

    /// Nothing is copied into anything where `.tty7` itself is a link.
    #[cfg(unix)]
    #[test]
    fn a_link_to_where_the_worktrees_are_is_carried_as_the_link() {
        let repo = temp_repo("incl-tty7-link");
        std::fs::write(repo.join(".gitignore"), "/.tty7\n/store/\n/gone\n").unwrap();
        std::fs::write(repo.join(".worktreeinclude"), ".tty7\ngone\n").unwrap();
        // Where it leads has nothing to do with it.
        std::os::unix::fs::symlink("not/there", repo.join("gone")).unwrap();
        std::fs::create_dir_all(repo.join("store/setup")).unwrap();
        let store = repo.join("store");
        std::os::unix::fs::symlink(&store, repo.join(".tty7")).unwrap();
        let wt = create(&*h(), &repo, &req(&deep("link"))).unwrap();
        assert_eq!(wt.carried.copied, [".tty7", "gone"]);
        assert_eq!(wt.carried.skipped, []);
        let gone = std::fs::read_link(wt.path.join("gone")).unwrap();
        assert_eq!(gone, Path::new("not/there"));
        assert_eq!(std::fs::read_link(wt.path.join(".tty7")).unwrap(), store);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_new_file_is_seen_and_saved_when_git_is_set_to_hide_it() {
        let h = h();
        let repo = temp_repo("hidden");
        let wt = create(&*h, &repo, &req("hidden-wt")).unwrap();
        std::fs::write(wt.path.join("new.txt"), "new").unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        assert!(m.dirty);
        assert!(remove(&*h, &m, false).unwrap_err().contains("uncommitted"));
        assert!(wt.path.join("new.txt").exists());
        remove(&*h, &m, true).unwrap();
        assert_eq!(
            git(&*h, &repo, &["show", "refs/tty7/trash/hidden-wt:new.txt"]).unwrap(),
            "new"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// The prompt shows what was there when the tab closed, and may be
    /// answered much later.
    #[test]
    fn what_changed_after_the_checkout_was_looked_at_is_not_lost() {
        let h = h();
        let repo = temp_repo("later");
        let wt = create(&*h, &repo, &req("later-wt")).unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        assert!(!m.dirty);
        std::fs::write(wt.path.join("late.txt"), "late").unwrap();
        assert!(remove(&*h, &m, false).is_err());
        assert!(wt.path.join("late.txt").exists());
        remove(&*h, &m, true).unwrap();
        assert_eq!(
            git(&*h, &repo, &["show", "refs/tty7/trash/later-wt:late.txt"]).unwrap(),
            "late"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Between the look and the deletion there is only git's own check.
    #[cfg(unix)]
    #[test]
    fn a_file_written_during_a_removal_stops_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let h = h();
        let repo = temp_repo("during");
        let wt = create(&*h, &repo, &req("during-wt")).unwrap();
        let late = wt.path.join("late.txt");
        // Runs when the snapshot is filed, which is after the look.
        let hooks = repo.join(".git/own-hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        // Hooks are looked for where the user's settings say.
        let set = ["git", "config", "core.hooksPath", hooks.to_str().unwrap()];
        sh(&repo, &set);
        let hook = hooks.join("reference-transaction");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho late > '{}'\n", late.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        assert!(!m.dirty && !late.exists());
        assert!(remove(&*h, &m, false).is_err());
        assert!(late.exists(), "the hook ran, and what it left is there");
        assert!(wt.path.join("a.txt").exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_refuses_while_a_repository_of_its_own_is_inside() {
        let h = h();
        let repo = temp_repo("inner");
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        std::fs::write(repo.join("src/deep/lib.rs"), "").unwrap();
        std::fs::write(repo.join(".gitignore"), "/scratch/\n").unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "src"]);
        let wt = create(&*h, &repo, &req("inner-wt")).unwrap();
        // New; in a new directory; ignored; around tracked files.
        for inside in ["own", "notes/own", "scratch", "src/deep"] {
            let own = wt.path.join(inside);
            init(&own);
            let m = managed(&*h, &wt.path).unwrap();
            for force in [false, true] {
                let e = remove(&*h, &m, force).unwrap_err();
                assert!(
                    e.contains(&format!("{inside} (a git repository of its own)")),
                    "{inside}: {e}"
                );
            }
            assert!(own.join(".git").exists(), "{inside}");
            if inside == "src/deep" {
                std::fs::remove_dir_all(own.join(".git")).unwrap();
            } else {
                std::fs::remove_dir_all(&own).unwrap();
            }
        }

        // A link to one takes nothing with it.
        #[cfg(unix)]
        {
            let away = scratch("inner-away");
            init(&away);
            std::fs::remove_dir_all(wt.path.join("src/deep")).unwrap();
            std::os::unix::fs::symlink(&away, wt.path.join("src/deep")).unwrap();
            assert_eq!(managed(&*h, &wt.path).unwrap().blocked, []);
            let _ = std::fs::remove_dir_all(&away);
        }

        // A worktree of the same repo, out of git's sight.
        let other = wt.path.join("scratch/trees/other");
        let add = ["git", "worktree", "add", "-q", "-b", "other"];
        sh(&wt.path, &[&add[..], &[other.to_str().unwrap()]].concat());
        let m = managed(&*h, &wt.path).unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("scratch/trees/other (a worktree)"), "{e}");
        sh(
            &repo,
            &["git", "worktree", "remove", other.to_str().unwrap()],
        );

        remove(&*h, &m, true).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A tab that closes has its worktree looked over, a removal is asked for.
    #[test]
    fn a_filter_of_the_repository_only_runs_for_a_removal() {
        let repo = temp_repo("filter");
        let wt = create(&*h(), &repo, &req("filter-wt")).unwrap().path;
        let mark = repo.join(".git/ran");
        let filter = format!("echo x >'{}'; cat", plain(&mark).display()).replace('\\', "/");
        sh(&repo, &["git", "config", "filter.f.clean", &filter]);
        std::fs::write(repo.join(".git/info/attributes"), "* filter=f\n").unwrap();
        std::fs::write(wt.join("a.txt"), "b").unwrap();
        let ran = || std::fs::remove_file(&mark).is_ok();

        assert!(managed(&*h(), &wt).unwrap().dirty);
        assert!(!ran(), "nobody asked");
        let found = find(&*h(), &repo, wt.to_str().unwrap()).unwrap();
        assert!(ran(), "looked for by name");
        check_removal(&*h(), &found, true).unwrap();
        assert!(ran(), "about to be removed");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn remove_refuses_over_files_in_a_submodule_that_is_not_checked_out() {
        let h = h();
        let (lib, repo, wt) = with_submodule("sub-empty", None);
        let m = managed(&*h, &wt).unwrap();
        std::fs::write(wt.join("lib/notes.txt"), "notes").unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(
            e.contains("lib (a submodule that is not checked out"),
            "{e}"
        );
        // One that git cannot read stops it as well.
        std::fs::create_dir(wt.join("lib/.git")).unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(
            e.contains("nothing was removed") && e.contains("lib/.git"),
            "{e}"
        );
        sh(&wt, &["git", "update-index", "--skip-worktree", "lib"]);
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("git cannot read"), "{e}");
        sh(&wt, &["git", "update-index", "--no-skip-worktree", "lib"]);
        std::fs::remove_dir(wt.join("lib/.git")).unwrap();
        std::fs::remove_file(wt.join("lib/notes.txt")).unwrap();
        remove(&*h, &m, false).unwrap();
        assert!(!wt.exists());
        for dir in [lib, repo] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn remove_refuses_over_work_that_only_a_submodule_has() {
        let h = h();
        let (lib, repo, wt) = with_submodule("sub-work", Some(&[]));
        let sub = wt.join("lib");
        let refused = |why: &str| {
            let m = managed(&*h, &wt).unwrap();
            let e = remove(&*h, &m, true).unwrap_err();
            assert!(e.contains(&format!("lib ({why})")), "{e}");
            assert!(sub.join("a.txt").exists());
        };
        let uncommitted = "a submodule with uncommitted changes";
        let unpushed = "a submodule with commits that no remote branch has";

        // Both the repo and the submodule are set to say nothing about it.
        sh(&wt, &["git", "config", "submodule.lib.ignore", "all"]);
        sh(&sub, &["git", "config", "status.showUntrackedFiles", "no"]);
        std::fs::write(sub.join("new.txt"), "new").unwrap();
        refused(uncommitted);
        std::fs::remove_file(sub.join("new.txt")).unwrap();
        std::fs::write(sub.join("a.txt"), "changed").unwrap();
        refused(uncommitted);
        sh(&sub, &["git", "stash", "-q"]);
        refused(unpushed);
        sh(&sub, &["git", "stash", "drop", "-q"]);

        // On a branch that is not checked out, and tagged but not pushed.
        sh(&sub, &["git", "checkout", "-q", "-b", "mine"]);
        sh(
            &sub,
            &["git", "commit", "-q", "--allow-empty", "-m", "mine"],
        );
        sh(&sub, &["git", "tag", "v1"]);
        sh(&sub, &["git", "checkout", "-q", "--detach", "origin/HEAD"]);
        refused(unpushed);
        sh(&sub, &["git", "push", "-q", "origin", "mine"]);

        // All of it is somewhere else now. The commit it was moved to is what
        // is left to save, and `git stash` does not see that one.
        let m = managed(&*h, &wt).unwrap();
        remove(&*h, &m, true).unwrap();
        assert!(!wt.exists());
        assert_eq!(
            git(&*h, &repo, &["rev-parse", "refs/tty7/trash/sub-wt:lib"]).unwrap(),
            git(&*h, &lib, &["rev-parse", "HEAD"]).unwrap()
        );
        for dir in [lib, repo] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_commit_a_shallow_submodule_was_cloned_at_is_not_taken_for_new_work() {
        let h = h();
        let (lib, repo, wt) = with_submodule("sub-shallow", Some(&["--depth", "1"]));
        let sub = wt.join("lib");
        assert!(sub.join("a.txt").exists());
        let m = managed(&*h, &wt).unwrap();
        sh(
            &sub,
            &["git", "commit", "-q", "--allow-empty", "-m", "mine"],
        );
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("commits that no remote branch has"), "{e}");
        sh(&sub, &["git", "reset", "-q", "--hard", "HEAD~1"]);
        remove(&*h, &m, true).unwrap();
        assert!(!wt.exists());
        for dir in [lib, repo] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_change_the_index_was_told_to_hide_is_saved() {
        let h = h();
        let repo = temp_repo("marks");
        for (name, prepare) in [
            ("skip", &["update-index", "--skip-worktree", "a.txt"][..]),
            ("assume", &["update-index", "--assume-unchanged", "a.txt"]),
            // Marks every file git writes, `reset --hard` rewriting the lot.
            ("stat", &["config", "core.ignoreStat", "true"]),
        ] {
            let wt = create(&*h, &repo, &req(name)).unwrap();
            git(&*h, &wt.path, prepare).unwrap();
            if name == "stat" {
                std::fs::write(wt.path.join("a.txt"), "x").unwrap();
                sh(&wt.path, &["git", "reset", "-q", "--hard"]);
            }
            std::fs::write(wt.path.join("a.txt"), name).unwrap();
            assert_eq!(status(&wt.path), "", "git does not see the change");
            let m = managed(&*h, &wt.path).unwrap();
            let e = remove(&*h, &m, false).unwrap_err();
            assert!(e.contains("uncommitted"), "{name}: {e}");
            remove(&*h, &m, true).unwrap();
            assert_eq!(
                git(
                    &*h,
                    &repo,
                    &["show", &format!("refs/tty7/trash/{name}:a.txt")]
                )
                .unwrap(),
                name
            );
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// A link to nothing in the place of a file git was told to skip. A look
    /// through the link says there is no file, as for one that was deleted.
    #[cfg(unix)]
    #[test]
    fn a_link_to_nothing_in_the_place_of_a_skipped_file_is_saved() {
        let h = h();
        let repo = temp_repo("dangling");
        for (name, link) in [("linked", true), ("gone", false)] {
            let wt = create(&*h, &repo, &req(name)).unwrap();
            let file = wt.path.join("a.txt");
            git(&*h, &wt.path, &["update-index", "--skip-worktree", "a.txt"]).unwrap();
            std::fs::remove_file(&file).unwrap();
            if link {
                std::os::unix::fs::symlink("no/such/file", &file).unwrap();
            }
            assert_eq!(status(&wt.path), "");
            let m = managed(&*h, &wt.path).unwrap();
            // What the mark is for: the file is not wanted here.
            assert_eq!(remove(&*h, &m, false).is_err(), link, "{name}");
            if link {
                remove(&*h, &m, true).unwrap();
                let saved = ["show", "refs/tty7/trash/linked:a.txt"];
                assert_eq!(git(&*h, &repo, &saved).unwrap(), "no/such/file");
            }
        }
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// Git's output is read as text, which for a name that is not UTF-8 is
    /// not the name. The directory is looked into all the same, and does not
    /// stop a removal by its name alone.
    ///
    /// Linux only: APFS refuses such a name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_repository_in_a_directory_that_is_not_utf8_is_found() {
        use std::os::unix::ffi::OsStrExt as _;
        let h = h();
        let repo = temp_repo("latin1");
        let odd = Path::new(std::ffi::OsStr::from_bytes(b"src/d\xff"));
        std::fs::create_dir_all(repo.join(odd)).unwrap();
        std::fs::write(repo.join(odd).join("lib.rs"), "").unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "src"]);
        let wt = create(&*h, &repo, &req("latin1-wt")).unwrap();
        init(&wt.path.join(odd));
        assert_eq!(status(&wt.path), "");
        let m = managed(&*h, &wt.path).unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("(a git repository of its own)"), "{e}");
        std::fs::remove_dir_all(wt.path.join(odd).join(".git")).unwrap();

        // Paths that git has to be given back, which can only be done as text.
        let file = wt.path.join(odd).join("lib.rs");
        let set = |mark: &str| {
            let mut git = std::process::Command::new("git");
            git.args(["update-index", mark, "--"]).arg(&file);
            assert!(git.current_dir(&wt.path).status().unwrap().success());
        };
        set("--skip-worktree");
        std::fs::write(&file, "changed").unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("not UTF-8"), "{e}");
        std::fs::write(&file, "").unwrap();
        set("--no-skip-worktree");

        remove(&*h, &m, false).unwrap();
        assert!(!wt.path.exists());

        // One added like a submodule, whose work would have to be looked into.
        let wt = create(&*h, &repo, &req("latin1-link")).unwrap();
        init(&wt.path.join(odd).join("own"));
        sh(&wt.path, &["git", "add", "."]);
        sh(&wt.path, &["git", "commit", "-q", "-m", "link"]);
        let m = managed(&*h, &wt.path).unwrap();
        let e = remove(&*h, &m, true).unwrap_err();
        assert!(e.contains("(a submodule whose name is not UTF-8)"), "{e}");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_locked_worktree_is_refused_before_anything_is_closed() {
        let h = h();
        let repo = temp_repo("locked");
        let wt = create(&*h, &repo, &req("locked-wt")).unwrap();
        let path = wt.path.to_str().unwrap();
        let m = managed(&*h, &wt.path).unwrap();
        for reason in [&[][..], &["--reason", "in use"]] {
            sh(
                &repo,
                &[&["git", "worktree", "lock"], reason, &[path]].concat(),
            );
            let e = check_removal(&*h, &m, true).unwrap_err();
            assert!(e.contains("is locked"), "{e}");
            sh(&repo, &["git", "worktree", "unlock", path]);
        }
        check_removal(&*h, &m, false).unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_sparse_checkout_is_not_taken_for_one_with_changes() {
        let h = h();
        let repo = temp_repo("sparse");
        std::fs::create_dir(repo.join("src")).unwrap();
        std::fs::create_dir(repo.join("docs")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "").unwrap();
        std::fs::write(repo.join("docs/a.md"), "").unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "dirs"]);
        let wt = create(&*h, &repo, &req("sparse-wt")).unwrap();
        sh(&wt.path, &["git", "sparse-checkout", "set", "src"]);
        assert!(!wt.path.join("docs").exists());
        let m = managed(&*h, &wt.path).unwrap();
        assert!(!m.dirty);

        // One it left out is there after all, and git is set to expect that.
        let expect = "sparse.expectFilesOutsideOfPatterns";
        sh(&repo, &["git", "config", expect, "true"]);
        std::fs::create_dir(wt.path.join("docs")).unwrap();
        std::fs::write(wt.path.join("docs/a.md"), "mine").unwrap();
        assert_eq!(status(&wt.path), "", "git does not see the change");
        let changed = managed(&*h, &wt.path).unwrap();
        assert!(changed.dirty);
        remove(&*h, &changed, true).unwrap();
        assert!(!wt.path.exists());
        let saved = "refs/tty7/trash/sparse-wt:docs/a.md";
        assert_eq!(git(&*h, &repo, &["show", saved]).unwrap(), "mine");

        let wt = create(&*h, &repo, &req("sparse-wt-2")).unwrap();
        sh(&wt.path, &["git", "sparse-checkout", "set", "src"]);
        let m = managed(&*h, &wt.path).unwrap();
        remove(&*h, &m, false).unwrap();
        assert!(!wt.path.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn ignored_files_are_named_and_counted_without_going_into_directories() {
        let h = h();
        let repo = temp_repo("ign");
        std::fs::write(repo.join(".gitignore"), "/target/\n/build/\n.env*\n*.db\n").unwrap();
        sh(&repo, &["git", "add", "."]);
        sh(&repo, &["git", "commit", "-q", "-m", "ignore"]);
        let wt = create(&*h, &repo, &req("ign-wt")).unwrap();
        assert_eq!(
            managed(&*h, &wt.path).unwrap().ignored,
            survey::Ignored::default()
        );
        for file in [
            "build/out",
            "target/a/1",
            "target/a/2",
            "target/b",
            ".env",
            "x.db",
        ] {
            let p = wt.path.join(file);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let m = managed(&*h, &wt.path).unwrap();
        assert!(!m.dirty);
        assert_eq!(m.ignored.total, 4);
        assert_eq!(m.ignored.to_string(), ".env, x.db, build/ (+1)");
        let removed = remove(&*h, &m, false).unwrap();
        assert_eq!(removed.ignored, m.ignored);
        let _ = std::fs::remove_dir_all(&repo);
    }
}
