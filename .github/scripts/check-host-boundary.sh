#!/usr/bin/env bash
#
# The GUI must not touch the filesystem or git directly.
#
# Once a workspace can live on a remote machine, a path held by `ui::` or
# `terminal::` is not necessarily a path on *this* box, and `std::path`'s
# fs-backed APIs quietly answer for the wrong machine:
# `canonicalize` walks the local filesystem, `is_absolute` says `false` for
# `/home/me` on Windows, `read_dir` lists the client's disk. Everything that may
# be looking at a workspace path has to go through `ui::host_ops` / the `Host`
# trait, which routes to the local disk or the far side as appropriate.
#
# This script enforces that. It is deliberately *not* the raw grep from the
# contract: run bare, that grep reports 42 hits on a clean tree — not one of them
# git, all of them modules whose paths are local by construction — and a guard
# that always fails is a guard everyone learns to ignore. Two things fix it:
#
#   1. Test code is left out properly. The contract's `grep -v '#\[cfg(test)\]'`
#      only removes the attribute line itself, leaving the whole test module
#      behind it in scope; here each top-level test-only item (a test module, a
#      test-only helper fn) is skipped from its attribute to its end, and
#      everything around it is scanned; so is code after a test module, which
#      the first version (stop at the first `#[cfg(test)] mod …`, on the theory
#      that tests come last) never saw. `host-boundary-scan.py` finds item ends
#      by tokenizing, comments and literals included, because a line-based
#      guess can be walked past production code by a `}` in a raw string. It
#      also blanks comments, so prose neither trips the pattern nor satisfies
#      the allowlist, and matches the pattern with string and character
#      literals blanked as well, so a message that names an API is not a
#      call to it. Input it cannot delimit fails the run rather than being
#      guessed at, and a self-test proves the skipping on every run.
#   2. An explicit allowlist, keyed on (file, pattern) rather than whole files, so
#      a module exempted for its `.is_absolute()` still trips on a new
#      `std::fs::`, even on the same line. Every entry carries the reason its
#      paths cannot be remote, and is pinned to the number of lines it
#      exempts, so a new call spelled like an exempted one, on a line of its
#      own, fails the run until the entry is looked at again; so does an entry
#      that no longer exempts anything, which would otherwise outlive its code
#      and cover what comes next. (A second such call on a line already
#      counted, or one moved within its file, keeps the count: review of the
#      diff has to catch those.)
#
# Adding an entry is a deliberate act: if the path could ever be a workspace
# path, the answer is `Host`, not an allowlist line.
#
# Usage: bash .github/scripts/check-host-boundary.sh [--self-test]
# Needs bash and python3 (no toolchain). Exit 0 = clean, 1 = violations
# (printed to stderr), 2 = the scan itself is broken (missing or unreadable
# roots, input the tokenizer refuses, a failed self-test). Every run starts with
# the self-test; `--self-test` runs only that.

set -euo pipefail

cd "$(dirname "$0")/../.."

ROOTS=(src/ui src/terminal)

# The forbidden constructs, as regex alternatives (Python `re`), matched
# against code with comments and string and character literals blanked:
#   - std::fs, however it is named: `std::fs::x`, `use std::fs;` then `fs::x`
#     (which also catches tokio's and smol's `fs::`), `fs as x` in a `use`
#     list, and `File::open(` / `File::create(` after `use std::fs::File`;
#   - starting a process at all (`Command::new(`), git or not;
#   - `std::path` methods that ask the filesystem: canonicalize, exists,
#     is_dir, is_file and the rest, and `is_absolute`, which answers by this
#     machine's rules.
# A method of the same name on another type (a `Metadata`'s `is_dir()`) trips
# it too and is allowlisted by its exact text.
PATTERN='\bfs::|\bstd::fs\b|\bfs\s+as\b|\bFile::(?:open|create)\(|\bCommand::new\(|\.canonicalize\(\)|\.is_absolute\(\)|\.(?:exists|try_exists|is_dir|is_file|is_symlink|read_dir|read_link|metadata|symlink_metadata)\(\)'

# Allowlist entries are `<path>|<literal pattern>`, one per line, or
# `<path>:<lines>|<literal pattern>` for one that covers more than one line.
# The pattern side is a plain substring of the line's code, comments blanked
# (literals are kept, so `Command::new("open")` names that one call), and
# exempts only the matches inside it: a line is reported if any match on it
# lies outside every allowed substring. An entry must exempt a match on
# exactly as many lines as it says, one if it says nothing: a new call
# written like an exempted one, on a new line of the same file, fails the run
# rather than riding on the old call's reason. `<path>|*` would exempt a file wholesale;
# nothing needs that now, the boundary module (`ui::host_ops`) included,
# which goes through `tty7_core`'s `Host`.
ALLOW=$(
    cat <<'EOF'
# Themes and presets are app-owned files under the local config dir
# (`themes_dir()`), never a workspace path — a remote workspace does not carry
# the user's color schemes with it. A theme's background image is a path its
# YAML names, relative to that dir, absolute or under `~`: a file on this
# machine whichever, since the theme is.
src/ui/presets.rs:3|std::fs::
src/ui/presets.rs|.is_absolute()
src/ui/presets.rs|dir.join(format!("{stem}.yaml")).exists()
src/ui/app.rs|std::fs::create_dir_all

# tty7's own settings file (`config_path("config.json")`), written out if it
# is missing before it is shown; and the gateway's state directory under the
# same config dir. App state on this machine.
src/ui/settings/pages.rs|!path.exists()
src/ui/settings/mobile.rs|dir.is_dir()

# The default working directory setting is the local daemon's: it says where
# panes that this machine's daemon starts open, so it is checked on this disk.
src/ui/app.rs|std::path::Path::new(path).is_dir()

# The directory of a local pane whose agent is to be resumed, right after this
# machine's daemon has looked for it to start the shell there. A remote pane's
# is asked for through its `Host`, before the pane is in the window.
src/ui/app.rs|dir.try_exists()

# This machine's own name, which is what the caller asks for.
src/ui/remote_connect.rs|Command::new("hostname")

# The editor's record of which files each tab had open is app state under the
# local config dir, like the themes above — not a file in any workspace.
src/ui/editor_session.rs|std::fs::read

# Reading a private key off *this* machine to hash it into a keychain account
# (`core::keychain`). The key is the client's credential; the far side never
# sees the file, only the resulting auth.
src/ui/ssh_prompt.rs:2|std::fs::read
src/ui/ssh_connect.rs|std::fs::read
src/ui/settings.rs:3|std::fs::read
# The host editor asking which of those keys is on this machine before it offers
# a passphrase box for one — the same client-side key, never a workspace path.
src/ui/settings.rs|std::fs::metadata

# History search reads the local shells' history files (`HISTFILE`,
# `~/.zsh_history` &co., and those the shell integration lists in
# `shell-histfiles`) for the local scope only, and reads and appends to the
# app's own history files under the local config dir (`history`, and one per
# remote host in `history.d`). A remote shell's own history files are read
# through its `Host`, not through these calls.
src/terminal/history.rs:7|std::fs::
src/terminal/history.rs|p.is_file()

# Completion is already remote-aware: a remote pane is signalled by `cwd: None`,
# which disables exactly these local-filesystem candidate sources in favour of
# `remote_path_request` / `remote_path_candidates`. A WSL pane lists its
# `\\wsl$` share, a translated path this machine reads, and lists nothing for a
# `~` word, quoted or not, since this machine's home is not the distro's.
# (On Windows a `C:/...` word still resolves on this machine's disk there:
# tty7-alc.) The `$PATH` scan and `shell-commands-{zsh,bash}` (under the local
# config dir) are this machine's state, withheld from both. A listed entry's
# kind comes from its `FileType`, and a symlink's from following it in the same
# directory.
src/terminal/completion.rs:2|std::fs::read_dir
src/terminal/completion.rs|std::fs::File::open(path)
src/terminal/completion.rs|.is_absolute()
src/terminal/completion.rs|t.is_dir() || (t.is_symlink() && entry.path().is_dir())
# Completion generators run in the pane's cwd only when the pane's paths are
# local (`paths_are_local()`), under this machine's shell, which on Windows is
# a bash.exe found on this machine's PATH.
src/terminal/generator.rs|Command::new(shell)
src/terminal/generator.rs|Command::new("/bin/sh")
src/terminal/generator.rs|p.is_file()

# Completion specs: the bundled ones in `assets/completions`, resolved from the
# app bundle / dev manifest dir, and the user's own under the local config
# dir or `TTY7_COMPLETIONS_DIR`. App data on this machine, not workspace data.
src/terminal/signature.rs|std::fs::read_to_string

# `local_probe` answers whether a path scraped out of terminal output exists,
# and the view asks it only for a local pane; a remote one goes to
# `LinkProbes`, which asks the pane's own host.
src/terminal/search.rs|path.is_file()
src/terminal/search.rs|path.is_dir()

# Clipboard-image paste stages the bytes into the OS temp dir so an agent TUI
# can be handed a path. Always `std::env::temp_dir()` on this machine.
src/terminal/view.rs|std::fs::create_dir_all
src/terminal/view.rs|std::fs::write
# The source side of a paste/drop upload into a remote pane: the paths the
# clipboard or desktop hands over are on this machine by construction, so
# asking whether one is a directory is a local read. The remote side of the
# copy goes over SFTP.
src/terminal/view.rs|std::fs::metadata
src/terminal/view.rs|meta.is_dir()
# A completion candidate's own `is_dir()`, which reads its kind, not a disk.
src/terminal/view.rs:2|cand.is_dir()
# Handing a path to the desktop (open, reveal, the user's link command). Every
# caller checks first that the path is on this machine: a remote pane's file
# link opens in the built-in editor whatever the setting says, open-with and
# reveal return early on a remote pane, the editor checks its file's host, and
# the file tree that the window spawns on this machine. (A `file://` URL printed in a remote pane takes
# another route to the desktop, `open_url`, which does not check: tty7-cix.)
src/terminal/view.rs|Command::new(opener)
src/terminal/view.rs|Command::new("open")
src/terminal/view.rs|Command::new("explorer")
src/terminal/view.rs|Command::new("xdg-open")
src/terminal/view.rs|Command::new(program)

# SFTP's local side: downloads land in this machine's download directory, and
# uploads start from paths picked or dropped on this machine.
src/ui/sftp.rs:2|p.exists()
src/ui/sftp.rs|path.is_dir()

# Folders dropped on the sidebar come from this machine's desktop, and the
# drop is refused on a remote workspace before they are looked at.
src/ui/tab_sidebar.rs|p.is_dir()

# Resuming an agent session checks its directory when the agent would be
# started on this machine (`spawn_host(cx).is_local()`). Not yet sound: the
# session row does not record which host listed it, so a row left over from a
# remote workspace after switching to a local one is checked here (tty7-34v).
src/ui/agent_launch.rs|dir.is_dir()

# OpenCode @-mentions are resolved against the cwd only for a local pane
# (`host_id().is_local()`).
src/terminal/composer.rs|cwd.join(p).exists()

# Asking whether a file would be *launched* rather than shown before handing it
# to the desktop opener, and handing it to the browser. Only reachable behind
# `host_id.is_local()` — a path on another machine takes the earlier arm and
# never gets here. The `PermissionsExt` import reads mode bits off metadata
# already fetched.
src/ui/code_editor.rs|std::fs::metadata
src/ui/code_editor.rs|m.is_file()
src/ui/code_editor.rs|std::os::unix::fs::PermissionsExt
src/ui/code_editor.rs|Command::new("open")

# The source side of a file drop. What the desktop hands over is by
# construction a path on the desktop's own machine, so reading it is a local
# read even when the tree being dropped on is remote — the destination side of
# that copy goes through `Host`, and the `std::fs::copy` and `File::create`
# that touch a destination sit inside a branch already gated on
# `host.id().is_local()`. And the local side of a download: `download_file`
# reads the file through `Host` and writes it into this machine's download
# directory, under a name `safe_local_name` has checked.
src/ui/file_copy.rs:8|std::fs::
src/ui/file_copy.rs|src.exists()
src/ui/file_copy.rs|meta.is_dir()
src/ui/file_copy.rs|std::fs::File::open(src)
src/ui/file_copy.rs|std::fs::File::create(dest)

# The code editor's language servers run on this machine and only ever take a
# local buffer: `OpenFile::local` refuses anything whose host is not local, so
# every path `ui::lsp` holds is on this disk. It reads files a server points
# into that are not open (to measure a column, to apply a rename to disk),
# looks for project markers above a file (`Cargo.toml`, `package.json`, …),
# and checks a server binary is executable. A remote buffer never gets here.
src/ui/lsp/editor.rs|std::fs::read_to_string
src/ui/lsp/locations.rs|std::fs::read_to_string
src/ui/lsp/mod.rs|std::fs::read_to_string
src/ui/lsp/client.rs|Command::new(program)
src/ui/lsp/servers.rs|std::fs::metadata
src/ui/lsp/servers.rs|std::fs::read_to_string
src/ui/lsp/servers.rs|meta.is_file()
src/ui/lsp/servers.rs|std::os::unix::fs::PermissionsExt
src/ui/lsp/servers.rs|p.join(m).exists()
src/ui/lsp/servers.rs|dir.join(marker).exists()
# Its tests live in their own file (not a trailing `mod tests`), writing
# fixtures into a local temp dir.
src/ui/lsp/tests.rs|std::fs::write
src/ui/lsp/tests.rs|.canonicalize()
EOF
)

SCAN=.github/scripts/host-boundary-scan.py

fail_self_test() {
    echo "check-host-boundary: self-test failed: $*" >&2
    exit 1
}

# The scanner's output on fixtures, reduced to what the self-test compares:
# `file:line` for a hit, `unused:file|entry` for an entry that exempts
# nothing, and `count:file|entry:got/pinned` for one that exempts a different
# number of lines.
normalize() {
    sed -E \
        -e 's#^.*/([a-z]+)\.rs(:[0-9]+)?\|(.*): allowlist entry exempts nothing; remove it$#unused:\1|\3#' \
        -e 's#^.*/([a-z]+)\.rs(:[0-9]+)?\|(.*): allowlist entry exempts ([0-9]+) lines?, not ([0-9]+): .*$#count:\1|\3:\4/\5#' \
        -e 's#^.*/([a-z]+)\.rs:([0-9]+):.*$#\1:\2#'
}

# The scanner's test-item skipping is the part that can go quietly wrong, so
# every run proves it on fixtures first. Each shape below once led a skipper
# past production code, or must not be mistaken for test-only. The function
# runs as a subshell and checks every step by hand: it is called from an `if`,
# where `set -e` does not apply.
self_test() (
    dir=$(mktemp -d) || exit 1
    [ -d "$dir" ] || exit 1
    trap 'rm -rf "$dir"' EXIT
    cat >"$dir/mixed.rs" <<'EOF' || exit 1
fn before() { let _ = std::fs::read("a"); }
#[cfg(test)]
mod tests {
    fn t() { let _ = std::fs::read("in test"); }
    const RAW: &str = r#"
}
fn fake() { std::fs::read("in a raw string, in a test"); }
"#;
} // tests
std::thread_local! {
    static DATA: Vec<u8> = std::fs::read("b").unwrap();
}
#[cfg(test)]
mod declared;
fn after_declaration() { let _ = std::fs::read("c"); }
#[cfg(all(unix, test))]
#[allow(dead_code)]
pub(crate) fn helper(
    a: u8,
) -> u8 {
    let _ = std::fs::read("in helper");
    a
}
#[cfg(test)]
use std::fs::read as _;
#[cfg(any(target_os = "macos", test))]
fn production_on_macos() { let _ = std::fs::read("d"); }
#[cfg(not(test))]
fn production_when_not_testing() { let _ = std::fs::read("e"); }
#[cfg(test)]
// a comment between the attribute and the item
struct Wrapper(
    std::fs::File,
);
fn after_tuple_struct() { let _ = std::fs::read("f"); }
#[cfg(all(test, unix))] mod a {}
fn p() { let _ = std::fs::read("g"); }
#[cfg(test)]
#[allow(dead_code)] fn b() {}
fn q() { let _ = std::fs::read("h"); }
#[cfg(test)]
mod c {} fn r() { let _ = std::fs::read("i"); }
fn prod() {
    let _ = r#"
#[cfg(test)]
mod example {
    "#;
    let _ = std::fs::read("j");
}
#[cfg(test)]
const CHARS: [char; 2] = ['{', '"'];
fn after_chars() { let _ = std::fs::read("k"); }
#[cfg(test)]
const A: [char; 2] = ['\u{4_____1}', '['];
type ProdA = std::fs::File;
const B: [char; 2] = ['\u{4_____1}', ']'];
macro_rules! sink { ($($t:tt)*) => {} }
#[cfg(test)]
sink! { ""r"\"" }
type ProdB = std::fs::File;
// " }
/*
// */ type ProdC = std::fs::File;
type ProdD = std::fs::File; // std::fs::create_dir_all
fn allowed() { let _ = std::fs::create_dir_all("l"); }
// let _ = std::fs::read("only in a comment");
fn half_allowed() { let _ = std::fs::create_dir_all("m"); let _ = std::fs::read("n"); }
fn longer_name() { let _ = std::fs::create_dir_all_of("p"); }
fn prefixed() { let _ = local_std::fs::create_dir_all("q"); }
EOF
    printf '// note\r#![cfg(test)]\ntype ProdE = std::fs::File;\n' >"$dir/cr.rs" || exit 1
    printf '#!/bin/true ; #![cfg(test)]\ntype ProdF = std::fs::File;\n' >"$dir/shebang.rs" || exit 1
    printf '//\0\ntype ProdG = std::fs::File;\n' >"$dir/nul.rs" || exit 1
    # rustc skips plain comments, nested ones included, between `#!` and `[`,
    # but not doc comments; and it drops a byte order mark before all of it.
    printf '#! /* a /* b */ a */ [allow(dead_code)] type ProdH = std::fs::File;\n' >"$dir/shebangnested.rs" || exit 1
    printf '#! /** doc */ [cfg(test)]\ntype ProdI = std::fs::File;\n' >"$dir/shebangdoc.rs" || exit 1
    printf '\xef\xbb\xbf#!/bin/true ; #![cfg(test)]\ntype ProdJ = std::fs::File;\n' >"$dir/bom.rs" || exit 1
    # U+0301 continues the identifier `cafe\u{301}std`, so the allowed text inside it is not a match.
    # The second line is the same call allowed, so the entry is in use.
    printf 'fn f() { let _ = cafe\xcc\x81std::fs::create_dir_all("r"); }\nfn g() { let _ = std::fs::create_dir_all("s"); }\n' >"$dir/combining.rs" || exit 1
    # U+0085 is Rust whitespace, not part of `match`, so `r#"` opens a raw string.
    printf 'fn f() {\n    match\xc2\x85r#""//"# { _ => drop(std::fs::read("o")) }\n}\n' >"$dir/nel.rs" || exit 1
    printf '#![cfg(test)]\nfn only_in_tests() { let _ = std::fs::read("z"); }\n' >"$dir/inner.rs" || exit 1
    # Every spelling the pattern stands for, and literals that only name them.
    cat >"$dir/wide.rs" <<'EOF' || exit 1
use std::fs;
fn a() { let _ = fs::write(x, y); }
use std::fs as sfs;
use std::{
    fs as f3,
    io,
};
fn b(p: &Path) -> bool { p.exists() }
fn c(q: &Path) -> bool { q.exists() }
fn d(q: &Path) -> bool { q.is_dir() || q.is_file() }
fn e() { let _ = File::open(x); }
fn f() { let _ = std::process::Command::new("open"); }
fn g() { let _ = tokio::fs::read(x); }
const HELP: &str = "std::fs::read_to_string wants UTF-8";
const RAW: &str = r#"Command::new("git") and p.exists()"#;
fn h() { let _ = (b'x', '{', p.join("std::fs::").exists()); }
fn i() { let _ = x.metadata(); }
EOF
    # One line for each alternative of the pattern that wide.rs does not show
    # on a line of its own, then names that only look like them.
    cat >"$dir/methods.rs" <<'EOF' || exit 1
fn a(p: &Path) { let _ = p.canonicalize(); }
fn b(p: &Path) { let _ = p.try_exists(); }
fn c(p: &Path) { let _ = p.is_file(); }
fn d(p: &Path) { let _ = p.is_symlink(); }
fn e(p: &Path) { let _ = p.read_dir(); }
fn f(p: &Path) { let _ = p.read_link(); }
fn g(p: &Path) { let _ = p.symlink_metadata(); }
fn h(p: &Path) { let _ = p.is_absolute(); }
fn i(p: &Path) { let _ = p.is_dir(); }
fn j() { let _ = File::create(x); }
fn k() { let _ = std::fs::read(x); }
fn l() { let _ = Command::new(x); }
fn m(p: &Path) { let _ = (p.is_dir_entry(), p.exists_in(x), p.metadata(x)); }
fn n() { let _ = (MyCommand::new(x), MyFile::open(x), profs::read(x), fsa::b(x)); }
EOF
    # Test code that ends its line, before a comment or a CR, is still test
    # code; on a line it shares with production code, only its own part is.
    printf '#[cfg(test)] fn t() { let _ = std::fs::read("x"); } // note\nfn prod() {}\n' >"$dir/tail.rs" || exit 1
    printf '#[cfg(test)]\r\nfn t() { let _ = std::fs::read("x"); }\r\nfn prod() {}\r\n' >"$dir/crlf.rs" || exit 1
    # Offsets count every CR: five CRLF lines in, the production `use` right
    # after the test item is still outside it.
    printf '// %s\r\n' a b c d e >"$dir/drift.rs" || exit 1
    printf '#[cfg(test)] mod t {}use std::fs;\r\n' >>"$dir/drift.rs" || exit 1
    printf '%s\n' 'fn prod() { let _ = std::fs::read("w"); }' 'fn prod2() { let _ = std::fs::read("v"); }' >"$dir/whole.rs" || exit 1
    printf '%s\n' '#[cfg(test)] fn t(p: &Path) { p.exists(); } fn prod() {}' \
        '#[cfg(test)] fn u() {} fn prod2(q: &Path) { q.exists(); }' \
        '#[cfg(test)] fn v(p: &Path) { p.is_file(); } fn prod3(q: &Path) { q.is_file(); }' >"$dir/shared.rs" || exit 1
    # An entry exempts exactly as many lines as it says, one by default; it
    # counts lines, not matches, and two entries that cover one match both
    # count it.
    cat >"$dir/pinned.rs" <<'EOF' || exit 1
fn a(p: &Path) -> bool { p.exists() }
fn b(p: &Path) -> bool { p.exists() }
fn c(q: &Path) -> bool { q.is_dir() }
fn d(r: &Path) -> bool { r.is_file() }
fn e(r: &Path) -> bool { r.is_file() }
fn f(s: &Path) -> bool { s.is_symlink() }
fn g(t: &Path) -> bool { t.is_dir() || t.is_file() }
EOF

    status=0
    # In wide.rs, `p.exists()` is allowed, and so is the call spelled with its
    # literal; an entry for code that is not there is reported. A file exempt
    # wholesale whose only call is in a test item has nothing to exempt; one
    # with a call in production code has.
    allow="$dir/mixed.rs:2|std::fs::create_dir_all
$dir/combining.rs|std::fs::create_dir_all
$dir/wide.rs|p.exists()
$dir/wide.rs|p.join(\"std::fs::\").exists()
$dir/wide.rs|Command::new(\"git\")
$dir/wide.rs|gone.exists()
$dir/tail.rs|*
$dir/whole.rs|*
$dir/shared.rs|p.exists()
$dir/pinned.rs:2|p.exists()
$dir/pinned.rs:2|q.is_dir()
$dir/pinned.rs|r.is_file()
$dir/pinned.rs|s.is_symlink()
$dir/pinned.rs|{ s.is_symlink() }
$dir/pinned.rs|t.is_dir() || t.is_file()"
    got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$allow" \
        "$dir/mixed.rs" "$dir/cr.rs" "$dir/shebang.rs" "$dir/nul.rs" "$dir/shebangnested.rs" \
        "$dir/shebangdoc.rs" "$dir/bom.rs" "$dir/combining.rs" "$dir/nel.rs" "$dir/inner.rs" \
        "$dir/wide.rs" "$dir/methods.rs" "$dir/tail.rs" "$dir/crlf.rs" "$dir/drift.rs" \
        "$dir/whole.rs" "$dir/shared.rs" "$dir/pinned.rs") || status=$?
    [ "$status" -eq 1 ] || fail_self_test "the fixtures scanned with status $status, want 1"
    got=$(printf '%s\n' "$got" | normalize | tr '\n' ' ') || fail_self_test "could not list the hits"
    want="mixed:1 mixed:11 mixed:15 mixed:27 mixed:29 mixed:35 mixed:37 mixed:40 mixed:42 mixed:48 mixed:52 mixed:55 mixed:60 mixed:63 mixed:64 mixed:67 mixed:68 mixed:69 cr:2 shebang:2 nul:2 shebangnested:1 shebangdoc:2 bom:2 combining:1 nel:2 wide:1 wide:2 wide:3 wide:5 wide:9 wide:10 wide:11 wide:12 wide:13 wide:17 methods:1 methods:2 methods:3 methods:4 methods:5 methods:6 methods:7 methods:8 methods:9 methods:10 methods:11 methods:12 drift:6 shared:2 shared:3 unused:wide|Command::new(\"git\") unused:wide|gone.exists() unused:tail|* unused:shared|p.exists() count:pinned|q.is_dir():1/2 count:pinned|r.is_file():2/1 "
    [ "$got" = "$want" ] || fail_self_test "hits '$got', want '$want'"

    # A stale entry fails the run on its own, with nothing else to report.
    printf 'fn ok(p: &Path) -> bool { p.exists() }\n' >"$dir/clean.rs" || exit 1
    status=0
    got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$dir/clean.rs|p.exists()
$dir/clean.rs|gone.exists()" "$dir/clean.rs") || status=$?
    got=$(printf '%s\n' "$got" | normalize | tr '\n' ' ') || fail_self_test "could not list the hits"
    if [ "$status" -ne 1 ] || [ "$got" != "unused:clean|gone.exists() " ]; then
        fail_self_test "a stale entry alone: status $status, '$got'"
    fi
    # The largest count there is still reads as one.
    for count in 2 999999; do
        status=0
        got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$dir/clean.rs:$count|p.exists()" "$dir/clean.rs") || status=$?
        got=$(printf '%s\n' "$got" | normalize | tr '\n' ' ') || fail_self_test "could not list the hits"
        if [ "$status" -ne 1 ] || [ "$got" != "count:clean|p.exists():1/$count " ]; then
            fail_self_test "an entry miscounted as $count alone: status $status, '$got'"
        fi
    done
    status=0
    got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$dir/clean.rs|p.exists()" "$dir/clean.rs") || status=$?
    if [ "$status" -ne 0 ] || [ "$got" != 1 ]; then
        fail_self_test "an exact entry: status $status, '$got'"
    fi

    # So does an entry the scanner cannot read as one.
    for entry in "$dir/clean.rs:0|p.exists()" "$dir/clean.rs:|p.exists()" "$dir/clean.rs:x|p.exists()" \
        "$dir/clean.rs:1000000|p.exists()" "$dir/clean.rs:1$(printf '%04300d' 0)|p.exists()" \
        "$dir/clean.rs:2|*" "$dir/clean.rs|" "|p.exists()" "$dir/clean.rs p.exists()"; do
        status=0
        err=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$entry" "$dir/clean.rs" 2>&1 >/dev/null) || status=$?
        [ "$status" -eq 2 ] || fail_self_test "entry '$entry': status $status, want 2"
        case $err in *"malformed allowlist entry"*) ;; *) fail_self_test "entry '$entry': refused with '$err'" ;; esac
    done
    # A name with a '|' could not be named in the allowlist. It is refused for
    # its name before it is looked up, so the file need not exist (and a file
    # system that refuses the name cannot fail the self-test).
    status=0
    err=$(python3 "$SCAN" --pattern "$PATTERN" "$dir/a|b.rs" 2>&1 >/dev/null) || status=$?
    [ "$status" -eq 2 ] || fail_self_test "a '|' in a file name: status $status, want 2"
    case $err in *"the allowlist ambiguous"*) ;; *) fail_self_test "a '|' in a file name: refused with '$err'" ;; esac
    for second in "$dir/clean.rs:2|p.exists()" "$dir/clean.rs|p.exists()"; do
        status=0
        err=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$dir/clean.rs|p.exists()
$second" "$dir/clean.rs" 2>&1 >/dev/null) || status=$?
        [ "$status" -eq 2 ] || fail_self_test "a repeated entry ($second): status $status, want 2"
        case $err in *repeats*) ;; *) fail_self_test "a repeated entry ($second): refused with '$err'" ;; esac
    done

    # Input it cannot delimit has to stop the scan, for the stated reason.
    printf '#[cfg(test)]\nmod t {\n    const S: &str = r#"\n}\n' >"$dir/unterminated.rs" || exit 1
    printf '#[cfg(test)]\nmod t {)\ntype P = std::fs::File;\n' >"$dir/mismatched.rs" || exit 1
    printf 'fn f() {}\n}\nfn g() { let _ = std::fs::read("m"); }\n' >"$dir/stray.rs" || exit 1
    printf 'fn f() {}\n#[cfg(test)]\n' >"$dir/dangling.rs" || exit 1
    printf 'type P = std::fs::File;\n#![cfg(test)]\n' >"$dir/lateinner.rs" || exit 1
    printf '#![cfg(test)]\n}\n' >"$dir/teststray.rs" || exit 1
    printf "const C: char = ';\\ntype P = std::fs::File;\\n" >"$dir/quote.rs" || exit 1
    printf -- '---\n# ; #![cfg(test)]\n---\ntype P = std::fs::File;\n' >"$dir/frontmatter.rs" || exit 1
    mkdir "$dir/empty" || exit 1
    for case in "unterminated.rs|raw string never closes" "mismatched.rs|does not match its opener" \
        "stray.rs|closes nothing" "dangling.rs|attribute with no item" \
        "lateinner.rs|inner attribute after an item" "teststray.rs|closes nothing" \
        "quote.rs|starts no character literal" "frontmatter.rs|frontmatter is not supported" "empty|no .rs files"; do
        path=$dir/${case%%|*}
        status=0
        err=$(python3 "$SCAN" --pattern "$PATTERN" "$path" 2>&1 >/dev/null) || status=$?
        [ "$status" -eq 2 ] || fail_self_test "${case%%|*}: status $status, want 2"
        case $err in *"${case#*|}"*) ;; *) fail_self_test "${case%%|*}: refused with '$err'" ;; esac
    done
)

if ! self_test; then
    exit 2
fi
if [ "${1:-}" = --self-test ]; then
    echo "check-host-boundary: self-test passed"
    exit 0
fi

# The scanner refuses missing or unlistable roots, and fewer than ten files in
# all — a guard that scans nothing reports success, the one failure mode worse
# than a noisy guard.
status=0
out=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$ALLOW" --min-files 10 "${ROOTS[@]}") || status=$?
case $status in
0)
    case $out in '' | *[!0-9]*) echo "check-host-boundary: the scanner said '$out', not a file count" >&2; exit 2 ;; esac
    echo "host boundary clean: $out files in ${ROOTS[*]}, no unreviewed filesystem or process calls"
    exit 0
    ;;
1)
    printf '%s\n' "$out" >&2
    ;;
*)
    echo "check-host-boundary: the scan did not complete (see above)" >&2
    exit 2
    ;;
esac
cat >&2 <<'EOF'

--------------------------------------------------------------------------------
The GUI reached the filesystem, or started a process, directly.

A path in `ui::` or `terminal::` may belong to a remote workspace, where these
calls answer for the wrong machine. Route it through `ui::host_ops` / `Host`
instead (`Host::read_dir`, `join`, `is_absolute`, `canonicalize`, …).

If the path genuinely cannot be remote — app config, bundled assets, the local
temp dir — add it to the allowlist in this script with the reason why.

An allowlist entry that "exempts nothing" names code that is gone or has
changed: remove the entry, or update it to the code as it now reads. One that
exempts a different number of lines than it says has gained or lost a call
spelled the same way: check that the reason holds for each line it now
covers, then update the count.
--------------------------------------------------------------------------------
EOF
exit 1
