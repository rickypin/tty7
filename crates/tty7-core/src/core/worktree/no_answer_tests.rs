//! What is done about a path that the machine gives no answer about: it can be
//! there, so nothing is deleted or written over on the strength of it.

use std::io;
use std::path::{Path, PathBuf};

use super::*;
use crate::core::git::test_support::pin_repo_config;
use crate::host::local::LocalHost;
use crate::host::{
    ContentLimits, ContentQuery, ContentResults, Entry, HostId, Meta, Output, SearchHit,
    SharedHost, ShellInventory, WatchSub,
};

/// This machine, but far away, and silent when it is asked for `about`.
struct Silent {
    machine: SharedHost,
    about: PathBuf,
}

impl Silent {
    fn about(path: &Path) -> Self {
        Silent {
            machine: LocalHost::new(),
            about: path.to_path_buf(),
        }
    }
}

impl Host for Silent {
    fn id(&self) -> HostId {
        HostId::from_connection_key("silent")
    }
    fn separator(&self) -> char {
        self.machine.separator()
    }
    fn is_absolute(&self, p: &Path) -> bool {
        self.machine.is_absolute(p)
    }
    fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<Entry>> {
        self.machine.read_dir(dir, root)
    }
    fn stat(&self, p: &Path) -> io::Result<Meta> {
        match self.about == p {
            true => Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")),
            false => self.machine.stat(p),
        }
    }
    fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
        self.machine.read_file(p, max_bytes)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.machine.canonicalize(p)
    }
    fn search(
        &self,
        roots: &[PathBuf],
        query: &str,
        limit: usize,
        max_dirs: usize,
        show_hidden: bool,
    ) -> io::Result<Vec<SearchHit>> {
        self.machine
            .search(roots, query, limit, max_dirs, show_hidden)
    }
    fn search_content(
        &self,
        roots: &[PathBuf],
        query: &ContentQuery,
        limits: &ContentLimits,
    ) -> io::Result<ContentResults> {
        self.machine.search_content(roots, query, limits)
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
        self.machine.shells()
    }
    fn watch(&self, dirs: &[PathBuf]) -> io::Result<WatchSub> {
        self.machine.watch(dirs)
    }
}

fn run(dir: &Path, args: &[&str]) {
    super::git(&*LocalHost::new(), dir, args).unwrap();
}

/// A repository that ignores `vault/` and `.env`.
fn repo(at: &Path) -> PathBuf {
    let repo = std::fs::canonicalize(at).unwrap().join("repo");
    let repo = crate::core::path_spelling::local_spelling_buf(repo);
    std::fs::create_dir(&repo).unwrap();
    run(&repo, &["init", "-q"]);
    assert!(pin_repo_config(&repo));
    std::fs::write(repo.join(".gitignore"), "vault/\n.env\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

fn request(name: &str) -> WorktreeRequest {
    WorktreeRequest {
        name: name.into(),
        branch: name.into(),
        base: "HEAD".into(),
    }
}

/// Neither removes a worktree with something at `kept` in it when the machine
/// says nothing of `asked`, nor takes it for one that can be removed.
fn stays(repo: &Path, wt: &Path, asked: &Path, kept: &Path) {
    let here = LocalHost::new();
    let managed = find(&*here, repo, "wt").unwrap();
    assert_eq!(managed.blocked.len(), 1, "it is there: {managed:?}");
    let silent = Silent::about(asked);
    let e = remove(&silent, &managed, true).unwrap_err();
    assert!(e.contains("nothing was removed"), "{e}");
    assert!(e.contains("no answer"), "{e}");
    assert!(kept.exists());
    let e = find(&silent, repo, wt.to_str().unwrap()).unwrap_err();
    assert!(e.contains("no answer"), "{e}");
}

#[test]
fn a_repository_that_may_be_in_a_worktree_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let wt = create(&*LocalHost::new(), &repo, &request("wt"))
        .unwrap()
        .path;
    let own = wt.join("vault");
    std::fs::create_dir(&own).unwrap();
    run(&own, &["init", "-q"]);
    stays(&repo, &wt, &own.join(".git"), &own.join(".git"));
}

#[test]
fn a_worktree_that_may_be_in_another_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let wt = create(&*LocalHost::new(), &repo, &request("wt"))
        .unwrap()
        .path;
    let inner = wt.join("vault").join("inner");
    let at = inner.to_str().unwrap();
    run(&repo, &["worktree", "add", "-q", "-b", "inner", at]);
    stays(&repo, &wt, &inner, &inner);
}

#[test]
fn a_worktree_that_was_not_found_out_about_is_not_said_to_be_gone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let wt = create(&*LocalHost::new(), &repo, &request("wt"))
        .unwrap()
        .path;
    let e = find(&Silent::about(&wt), &repo, "wt").unwrap_err();
    assert!(e.contains("no answer"), "{e}");
}

#[test]
fn none_is_made_where_there_may_be_something() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let at = [".tty7", "worktrees", "wt"]
        .iter()
        .fold(repo.clone(), |p, c| p.join(c));
    let e = create(&Silent::about(&at), &repo, &request("wt")).unwrap_err();
    assert!(e.contains("no answer"), "{e}");
    assert!(!branch_exists(&*LocalHost::new(), &repo, "wt"));
}

/// Ignored in the main checkout, and a file of the branch in the new one.
#[test]
fn a_file_that_may_be_in_the_new_worktree_is_not_carried_over() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    run(&repo, &["checkout", "-q", "-b", "with-env"]);
    std::fs::write(repo.join(".env"), "theirs").unwrap();
    run(&repo, &["add", "-f", ".env"]);
    run(&repo, &["commit", "-q", "-m", "env"]);
    run(&repo, &["checkout", "-q", "-"]);
    std::fs::write(repo.join(".env"), "mine").unwrap();
    std::fs::write(repo.join(include::FILE), ".env\n").unwrap();
    let at = [".tty7", "worktrees", "wt", ".env"]
        .iter()
        .fold(repo.clone(), |p, c| p.join(c));
    let wt = WorktreeRequest {
        base: "with-env".into(),
        ..request("wt")
    };
    let made = create(&Silent::about(&at), &repo, &wt).unwrap();
    assert_eq!(std::fs::read_to_string(&at).unwrap(), "theirs");
    assert!(made.carried.copied.is_empty());
    let [(name, why)] = &made.carried.skipped[..] else {
        panic!("{:?}", made.carried)
    };
    assert_eq!(name, ".env");
    assert!(why.contains("no answer"), "{why}");
}
