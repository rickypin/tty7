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
#      the allowlist. Input it cannot delimit fails the run rather than being
#      guessed at, and a self-test proves the skipping on every run.
#   2. An explicit allowlist, keyed on (file, pattern) rather than whole files, so
#      a module exempted for its `.is_absolute()` still trips on a new
#      `std::fs::`, even on the same line. Every entry carries the reason its
#      paths cannot be remote.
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

# The forbidden constructs, as regex alternatives (Python `re`).
PATTERN='std::fs::|Command::new\("git"\)|\.canonicalize\(\)|\.is_absolute\(\)'

# Allowlist entries are `<path>|<literal pattern>`, one per line. `<path>|*`
# exempts a file wholesale (used only for the boundary module itself). The
# pattern side is a plain substring of the line's code, comments blanked, and
# exempts only the matches inside it: a line is reported if any match on it
# lies outside every allowed substring.
ALLOW=$(
    cat <<'EOF'
# The host boundary itself: every routed filesystem call lands here by design.
src/ui/host_ops.rs|*

# Themes and presets are app-owned files under the local config dir
# (`themes_dir()`), never a workspace path — a remote workspace does not carry
# the user's color schemes with it.
src/ui/presets.rs|std::fs::
src/ui/presets.rs|.is_absolute()
src/ui/app.rs|std::fs::create_dir_all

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

# Completion is already remote-aware: a remote pane is signalled by `cwd: None`,
# which disables exactly these local-filesystem candidate sources in favour of
# `remote_path_request` / `remote_path_candidates`. The `$PATH` scan is likewise
# this machine's `$PATH`, deliberately withheld from remote panes.
src/terminal/completion.rs|std::fs::read_dir
src/terminal/completion.rs|.is_absolute()

# Bundled completion specs shipped in `assets/completions`, resolved from the
# app bundle / dev manifest dir. Program data, not user or workspace data.
src/terminal/signature.rs|std::fs::read_to_string

# Opening a path scraped out of terminal output resolves it against the local
# cwd — a local-pane affordance; `resolve_existing_path` declines when there is
# no local cwd.
src/terminal/search.rs|.is_absolute()

# Clipboard-image paste stages the bytes into the OS temp dir so an agent TUI
# can be handed a path. Always `std::env::temp_dir()` on this machine.
src/terminal/view.rs|std::fs::create_dir_all
src/terminal/view.rs|std::fs::write
# The source side of a paste/drop upload into a remote pane: the paths the
# clipboard or desktop hands over are on this machine by construction, so
# asking whether one is a directory is a local read. The remote side of the
# copy goes over SFTP.
src/terminal/view.rs|std::fs::metadata

# Asking whether a file would be *launched* rather than shown before handing it
# to the desktop opener. Only reachable behind `host_id.is_local()` — a path on
# another machine takes the earlier arm and never gets here.
src/ui/code_editor.rs|std::fs::metadata

# The source side of a file drop. What the desktop hands over is by
# construction a path on the desktop's own machine, so reading it is a local
# read even when the tree being dropped on is remote — the destination side of
# that copy goes through `Host`, and the one `std::fs::copy` that touches a
# destination sits inside a branch already gated on `host.id().is_local()`.
src/ui/file_copy.rs|std::fs::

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
src/ui/lsp/servers.rs|std::fs::metadata
src/ui/lsp/servers.rs|std::fs::read_to_string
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
    printf 'fn f() { let _ = cafe\xcc\x81std::fs::create_dir_all("r"); }\n' >"$dir/combining.rs" || exit 1
    # U+0085 is Rust whitespace, not part of `match`, so `r#"` opens a raw string.
    printf 'fn f() {\n    match\xc2\x85r#""//"# { _ => drop(std::fs::read("o")) }\n}\n' >"$dir/nel.rs" || exit 1
    printf '#![cfg(test)]\nfn only_in_tests() { let _ = std::fs::read("z"); }\n' >"$dir/inner.rs" || exit 1

    status=0
    allow="$dir/mixed.rs|std::fs::create_dir_all
$dir/combining.rs|std::fs::create_dir_all"
    got=$(python3 "$SCAN" --pattern "$PATTERN" --allow "$allow" \
        "$dir/mixed.rs" "$dir/cr.rs" "$dir/shebang.rs" "$dir/nul.rs" "$dir/shebangnested.rs" \
        "$dir/shebangdoc.rs" "$dir/bom.rs" "$dir/combining.rs" "$dir/nel.rs" "$dir/inner.rs") || status=$?
    [ "$status" -eq 1 ] || fail_self_test "the fixtures scanned with status $status, want 1"
    got=$(printf '%s\n' "$got" | sed -E 's|^.*/([a-z]+)\.rs:([0-9]+):.*$|\1:\2|' | tr '\n' ' ') ||
        fail_self_test "could not list the hits"
    want="mixed:1 mixed:11 mixed:15 mixed:27 mixed:29 mixed:35 mixed:37 mixed:40 mixed:42 mixed:48 mixed:52 mixed:55 mixed:60 mixed:63 mixed:64 mixed:67 mixed:68 mixed:69 cr:2 shebang:2 nul:2 shebangnested:1 shebangdoc:2 bom:2 combining:1 nel:2 "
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
    echo "host boundary clean: $out files in ${ROOTS[*]}, no direct fs/git calls"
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
The GUI reached the filesystem/git directly.

A path in `ui::` or `terminal::` may belong to a remote workspace, where these
calls answer for the wrong machine. Route it through `ui::host_ops` / `Host`
instead (`Host::read_dir`, `join`, `is_absolute`, `canonicalize`, …).

If the path genuinely cannot be remote — app config, bundled assets, the local
temp dir — add it to the allowlist in this script with the reason why.
--------------------------------------------------------------------------------
EOF
exit 1
