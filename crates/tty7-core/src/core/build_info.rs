//! Which build this process is: the version, and the commit its binary was
//! built from.
//!
//! The version is the workspace's, and this fork marks its own with build
//! metadata, `+rp.N`: upstream's `26.10.0` and the fork's `26.10.0+rp.1` are
//! different builds to everything that compares build strings, which is all
//! of them, by equality (`daemon::spawn`). N goes up for every build deployed
//! anywhere. Two builds of one N are told apart only by the commit, which is
//! why the binaries report it.
//!
//! The commit is the binary's to know, not this crate's: each binary's build
//! script works it out (`build-support/commit.rs`) and the binary hands it
//! over first thing ([`set_commit`]). Worked out here, every commit would
//! rebuild this crate and everything above it.

use std::sync::OnceLock;

static COMMIT: OnceLock<&'static str> = OnceLock::new();

/// Record the commit this binary was built from, as its build script put it
/// in `TTY7_COMMIT`. The first call counts.
pub fn set_commit(commit: &'static str) {
    let _ = COMMIT.set(commit);
}

/// The version and the commit, as `--version` and the logs give them:
/// `26.10.0+rp.1 (0123456789ab)`, `(0123456789ab, modified)` for a build from
/// a working tree with changes, `(commit unknown)` when the binary did not
/// say or its build could not tell.
pub fn describe() -> String {
    format!(
        "{} ({})",
        env!("CARGO_PKG_VERSION"),
        COMMIT.get().copied().unwrap_or("commit unknown")
    )
}

#[cfg(test)]
mod tests {
    /// Merging upstream brings its version line with it. Taken as it is, this
    /// fork's builds would claim to be upstream's, and a daemon of either
    /// would pass for the other.
    #[test]
    fn the_version_marks_a_build_of_this_fork() {
        let version = env!("CARGO_PKG_VERSION");
        let (_, fork) = version
            .split_once("+rp.")
            .unwrap_or_else(|| panic!("{version} does not carry the fork's +rp.N"));
        assert!(
            !fork.is_empty() && fork.bytes().all(|b| b.is_ascii_digit()),
            "N in {version} is not a number"
        );
    }
}
