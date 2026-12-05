include!("../../build-support/commit.rs");

fn main() {
    // Everything `tty7-server` is built from, besides the registry: its own
    // sources, tty7-core, and the workspace manifest and lock file.
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = crate_dir
        .ancestors()
        .nth(2)
        .expect("a workspace crate sits two levels under the root");
    emit_commit(
        root,
        &[
            "Cargo.toml",
            "Cargo.lock",
            "build-support",
            "crates/tty7-core",
            "crates/tty7-server",
        ],
    );
}
