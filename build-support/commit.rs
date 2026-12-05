// Included by the build scripts of the binaries that say which commit they
// were built from: `tty7-app` (the root `build.rs`), `tty7` and `tty7-server`.
// Not a module of any crate; `include!` it into a build script.
//
// It sets `TTY7_COMMIT` for the crate being built: the commit's first 12 hex
// digits, with `, modified` after them when the sources the binary is built
// from (`sources`) differ from that commit, or `commit unknown` when git
// cannot say (no git, no repository, a repository git will not read).
//
// The version string alone cannot tell two builds of one version apart, and a
// build from a working tree with changes in it is not the commit it names.
//
// When this runs again: when any of `sources` changes, or the commit does
// (HEAD, or the branch it names). That keeps `modified` true to the sources.
// A change to them rebuilds the binary anyway; a commit rebuilds it once
// more, to carry the new commit. With the files ref store, a commit on
// another branch, in another worktree, does not; with reftable, whose table
// list every worktree shares, it can.
//
// `sources` are watched whole, a crate's tests included: a change to a file
// that does not go into the binary still reads as `modified`. That errs on
// the side of saying so.

/// Emit `TTY7_COMMIT`, and when to work it out again. `root` is the
/// workspace root; `sources` are paths under it, the ones this binary is
/// built from.
fn emit_commit(root: &std::path::Path, sources: &[&str]) {
    for source in sources {
        let path = root.join(source);
        // Only paths that exist: cargo takes a missing one as changed, and
        // would run this on every build.
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let commit = describe_commit(root, sources).unwrap_or_else(|| "commit unknown".to_string());
    println!("cargo:rustc-env=TTY7_COMMIT={commit}");
}

fn describe_commit(root: &std::path::Path, sources: &[&str]) -> Option<String> {
    // Only the repository whose work tree this is: a source tree unpacked
    // inside some other repository is not that repository's commit.
    let top = git(root, &["rev-parse", "--show-toplevel"])?;
    if std::fs::canonicalize(&top).ok()? != std::fs::canonicalize(root).ok()? {
        return None;
    }
    // Twelve digits, always: `--short` gives more where twelve would be
    // ambiguous in this repository, and the binaries promise twelve.
    let sha: String = git(root, &["rev-parse", "HEAD"])?.chars().take(12).collect();
    if sha.len() != 12 {
        return None;
    }

    // The commit moves when HEAD does (a checkout, a detached HEAD) or when
    // the branch it names does. Watched: this worktree's HEAD and its
    // reflog, which every commit, checkout and reset here appends to; the
    // branch's own ref and reflog, where they exist; and the files a packed
    // or reftable ref store keeps refs in: with reftable, the shared list
    // (which a commit to any branch, in any worktree, rewrites) and a linked
    // worktree's own, where its HEAD is. A file that does not exist yet
    // cannot be watched (cargo takes a missing one as always changed), so a
    // packed branch that the next commit writes loose is seen through the
    // reflog — unless reflogs are switched off, and then not until something
    // else here moves.
    let git_dir = git(root, &["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let common = git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let git_dir = std::path::Path::new(&git_dir);
    let common = std::path::Path::new(&common);
    let mut watched = vec![
        git_dir.join("HEAD"),
        git_dir.join("logs").join("HEAD"),
        common.join("packed-refs"),
        common.join("reftable").join("tables.list"),
    ];
    if git_dir != common {
        watched.push(git_dir.join("reftable").join("tables.list"));
    }
    if let Some(branch) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
        watched.push(common.join(&branch));
        watched.push(common.join("logs").join(&branch));
    }
    for watched in watched {
        if watched.exists() {
            println!("cargo:rerun-if-changed={}", watched.display());
        }
    }

    // Tracked files only: an untracked file is not part of any build until it
    // is named somewhere tracked, which is a change to a tracked file.
    let mut status = vec!["status", "--porcelain", "--untracked-files=no", "--"];
    status.extend_from_slice(sources);
    let modified = !git(root, &status)?.is_empty();
    Some(if modified {
        format!("{sha}, modified")
    } else {
        sha
    })
}

/// What git prints for `args`, run in `root`; `None` if it cannot be run or
/// fails. `--no-optional-locks`: `status` may otherwise take the index lock
/// to refresh it, and get in the way of a git command run alongside the build.
fn git(root: &std::path::Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}
