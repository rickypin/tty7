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
// When this runs again: when any of `sources` changes, or the commit does.
// That keeps `modified` true to the sources, and costs nothing a build would
// not spend anyway: a change to them rebuilds the binary regardless.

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
    let sha = git(root, &["rev-parse", "--short=12", "HEAD"])?;

    // The commit moves when HEAD does (a checkout, a detached HEAD) or when
    // the branch it names does: a loose ref under refs/heads, or one in
    // packed-refs. The whole refs/heads tree is watched, so a branch packed
    // now and written loose by the next commit is still seen.
    let git_dir = git(root, &["rev-parse", "--path-format=absolute", "--git-dir"])?;
    let common = git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    for watched in [
        std::path::Path::new(&git_dir).join("HEAD"),
        std::path::Path::new(&common).join("refs").join("heads"),
        std::path::Path::new(&common).join("packed-refs"),
    ] {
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
