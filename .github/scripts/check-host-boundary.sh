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
#      paths cannot be remote, and an entry that no longer exempts anything
#      fails the run, so one cannot outlive its code and cover what comes next.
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

# Allowlist entries are `<path>|<literal pattern>`, one per line. `<path>|*`
# would exempt a file wholesale; nothing needs that now, the boundary module
# (`ui::host_ops`) included, which goes through `tty7_core`'s `Host`. The
# pattern side is a plain substring of the line's code, comments blanked
# (literals are kept, so `Command::new("open")` names that one call), and
# exempts only the matches inside it: a line is reported if any match on it
# lies outside every allowed substring. An entry that exempts nothing fails
# the run.
ALLOW=$(
    cat <<'EOF'
# Themes and presets are app-owned files under the local config dir
# (`themes_dir()`), never a workspace path — a remote workspace does not carry
# the user's color schemes with it.
src/ui/presets.rs|std::fs::
src/ui/presets.rs|.is_absolute()
src/ui/presets.rs|dir.join(format!("{stem}.yaml")).exists()
src/ui/app.rs|std::fs::create_dir_all

# tty7's own settings file (`config_path("config.json")`), written out if it
# is missing and then handed to the desktop to open or show; and the gateway's
# state directory under the same config dir. App state on this machine.
src/ui/app.rs|!path.exists()
src/ui/app.rs|Command::new(opener)
src/ui/settings/pages.rs|!path.exists()
src/ui/settings/mobile.rs|dir.is_dir()

# The default working directory setting is the local daemon's: it says where
# panes that this machine's daemon starts open, so it is checked on this disk.
src/ui/app.rs|std::path::Path::new(path).is_dir()

# This machine's own name, which is what the caller asks for.
src/ui/remote_connect.rs|Command::new("hostname")

# The editor's record of which files each tab had open is app state under the
# local config dir, like the themes above — not a file in any workspace.
src/ui/editor_session.rs|std::fs::read

# Reading a private key off *this* machine to hash it into a keychain account
# (`core::keychain`). The key is the client's credential; the far side never
# sees the file, only the resulting auth.
src/ui/ssh_prompt.rs|std::fs::read
src/ui/ssh_connect.rs|std::fs::read
src/ui/settings.rs|std::fs::read
# The host editor asking which of those keys is on this machine before it offers
# a passphrase box for one — the same client-side key, never a workspace path.
src/ui/settings.rs|std::fs::metadata

# Shell history lives in the local user's home (`~/.zsh_history` &co.) and backs
# this app's own history search. A remote pane's history is the remote shell's
# business, read over the wire, not through here.
src/terminal/history.rs|std::fs::
src/terminal/history.rs|p.is_file()

# Completion is already remote-aware: a remote pane is signalled by `cwd: None`,
# which disables exactly these local-filesystem candidate sources in favour of
# `remote_path_request` / `remote_path_candidates`. The `$PATH` scan is likewise
# this machine's `$PATH`, deliberately withheld from remote panes.
src/terminal/completion.rs|std::fs::read_dir
src/terminal/completion.rs|.is_absolute()
src/terminal/completion.rs|t.is_dir() || (t.is_symlink() && entry.path().is_dir())
# Completion generators run in the pane's cwd only when the pane's paths are
# local (`paths_are_local()`), under this machine's shell, which on Windows is
# a bash.exe found on this machine's PATH.
src/terminal/generator.rs|Command::new(shell)
src/terminal/generator.rs|Command::new("/bin/sh")
src/terminal/generator.rs|p.is_file()

# Bundled completion specs shipped in `assets/completions`, resolved from the
# app bundle / dev manifest dir. Program data, not user or workspace data.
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
src/terminal/view.rs|cand.is_dir()
# Handing a path to the desktop (open, reveal, the user's link command). Every
# caller passes a path from a local pane: a remote pane's link opens in the
# built-in editor whatever the setting says, and open-with and reveal return
# early on one.
src/terminal/view.rs|Command::new(opener)
src/terminal/view.rs|Command::new("open")
src/terminal/view.rs|Command::new("explorer")
src/terminal/view.rs|Command::new("xdg-open")
src/terminal/view.rs|Command::new(program)

# SFTP's local side: downloads land in this machine's download directory, and
# uploads start from paths picked or dropped on this machine.
src/ui/sftp.rs|p.exists()
src/ui/sftp.rs|path.is_dir()

# Folders dropped on the sidebar come from this machine's desktop, and the
# drop is refused on a remote workspace before they are looked at.
src/ui/tab_sidebar.rs|p.is_dir()

# Resuming an agent session checks its directory only when the agent would be
# started on this machine (`spawn_host(cx).is_local()`).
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
# `host.id().is_local()`.
src/ui/file_copy.rs|std::fs::
src/ui/file_copy.rs|src.exists()
src/ui/file_copy.rs|meta.is_dir()
src/ui/file_copy.rs|std::fs::File::open(src)
src/ui/file_copy.rs|std::fs::File::create(dest)

# The code editor's language servers run on this machine and only ever take a
# local buffer: `OpenFile::local` refuses anything whose host is not local, so
# every path `ui::lsp` holds is on this disk. It reads files a server points
# into that are not open (to measure a column, to apply a rename to disk),
# looks for project markers above a file (`Cargo.toml`, `package.json`, …),
# and checks a server binary is executable. A remote workspace gets language
# servers by running them over there, not by routing these reads.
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

    status=0
    # In wide.rs, `p.exists()` is allowed, and so is the call spelled with its
    # literal; an entry for code that is not there is reported.
    allow="$dir/mixed.rs|std::fs::create_dir_all
$dir/combining.rs|std::fs::create_dir_all
$dir/wide.rs|p.exists()
$dir/wide.rs|p.join(\"std::fs::\").exists()
$dir/wide.rs|Command::new(\"git\")
$dir/wide.rs|gone.exists()"
    got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$allow" \
        "$dir/mixed.rs" "$dir/cr.rs" "$dir/shebang.rs" "$dir/nul.rs" "$dir/shebangnested.rs" \
        "$dir/shebangdoc.rs" "$dir/bom.rs" "$dir/combining.rs" "$dir/nel.rs" "$dir/inner.rs" \
        "$dir/wide.rs") || status=$?
    [ "$status" -eq 1 ] || fail_self_test "the fixtures scanned with status $status, want 1"
    got=$(printf '%s\n' "$got" | sed -E -e 's|^.*/([a-z]+)\.rs:([0-9]+):.*$|\1:\2|' \
        -e 's#^.*/([a-z]+)\.rs\|.*: allowlist entry exempts nothing; remove it$#unused:\1#' | tr '\n' ' ') ||
        fail_self_test "could not list the hits"
    want="mixed:1 mixed:11 mixed:15 mixed:27 mixed:29 mixed:35 mixed:37 mixed:40 mixed:42 mixed:48 mixed:52 mixed:55 mixed:60 mixed:63 mixed:64 mixed:67 mixed:68 mixed:69 cr:2 shebang:2 nul:2 shebangnested:1 shebangdoc:2 bom:2 combining:1 nel:2 wide:1 wide:2 wide:3 wide:5 wide:9 wide:10 wide:11 wide:12 wide:13 wide:17 unused:wide unused:wide "
    [ "$got" = "$want" ] || fail_self_test "hits '$got', want '$want'"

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
changed: remove the entry, or update it to the code as it now reads.
--------------------------------------------------------------------------------
EOF
exit 1
