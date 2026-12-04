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
#      everything around it is scanned. `non-test-lines.py` finds those ends by
#      tokenizing — comments, strings and raw strings included — because a
#      line-based guess can be walked past production code by a `}` in a raw
#      string. This used to stop at the first `#[cfg(test)] mod …` instead, on
#      the theory that tests come last; they do not, and production code after
#      a test module (in `terminal/remote.rs`, `ui/tray/mod.rs`, `ui/app.rs`, …)
#      went unscanned. Input the tokenizer cannot delimit fails the run rather
#      than being guessed at, and a self-test proves the skipper on every run.
#   2. An explicit allowlist, keyed on (file, pattern) rather than whole files, so
#      a module exempted for its `.is_absolute()` still trips on a new
#      `std::fs::`. Every entry carries the reason its paths cannot be remote.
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

# The forbidden constructs, as extended-regex alternatives.
PATTERN='std::fs::|Command::new\("git"\)|\.canonicalize\(\)|\.is_absolute\(\)'

# Allowlist entries are `<path>|<literal pattern>`, one per line. `<path>|*`
# exempts a file wholesale (used only for the boundary module itself). The
# pattern side is matched as a plain substring of the offending line.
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

# Violations among the given files, one `<file>:<line>:<text>` per line:
# pattern hits outside test-only items (see non-test-lines.py), minus comment
# lines and allowlisted lines. Fails when the files could not be read in full —
# never reports a partial read as clean. A pipeline rather than here-strings,
# so nothing depends on writable temp space.
scan() {
    python3 .github/scripts/non-test-lines.py "$@" |
        { grep -E "^[^:]+:[0-9]+:.*($PATTERN)" || [ $? -eq 1 ]; } |
        while IFS= read -r hit; do
            file=${hit%%:*}
            rest=${hit#*:}
            text=${rest#*:}
            # Prose, not code.
            case "$(printf '%s' "$text" | sed 's/^[[:space:]]*//')" in '//'*) continue ;; esac
            if allowed "$file" "$text"; then
                continue
            fi
            printf '%s\n' "$hit"
        done
}

allowed() {
    local file=$1 line=$2 entry path pat
    while IFS= read -r entry; do
        case "$entry" in '' | '#'*) continue ;; esac
        path=${entry%%|*}
        pat=${entry#*|}
        [ "$path" = "$file" ] || continue
        if [ "$pat" = '*' ] || [ "${line#*"$pat"}" != "$line" ]; then
            return 0
        fi
    done <<<"$ALLOW"
    return 1
}

# The skipper is the part that can go quietly wrong, so every run proves it on
# fixtures first. Each shape here once led a line-based skipper past
# production code, or must not be mistaken for test-only. Run as a subshell
# whose every step is checked by hand: it is called from an `if`, where
# `set -e` does not apply.
self_test() (
    dir=$(mktemp -d) && [ -d "$dir" ] || exit 1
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
EOF
    printf '#![cfg(test)]\nfn only_in_tests() { let _ = std::fs::read("l"); }\n' >"$dir/inner.rs" || exit 1
    got=$(scan "$dir/mixed.rs" "$dir/inner.rs" | cut -d: -f2 | tr '\n' ' ') || {
        echo "check-host-boundary: self-test failed: the fixtures could not be scanned" >&2
        exit 1
    }
    want="1 11 15 27 29 35 37 40 42 48 52 "
    if [ "$got" != "$want" ]; then
        echo "check-host-boundary: self-test failed: hits on lines '$got', want '$want'" >&2
        exit 1
    fi
    # Input it cannot delimit has to fail the scan, not be guessed at.
    printf '#[cfg(test)]\nmod t {\n    const S: &str = r#"\n}\n' >"$dir/unterminated.rs" || exit 1
    printf 'fn f() {}\n}\nfn g() { let _ = std::fs::read("m"); }\n' >"$dir/unbalanced.rs" || exit 1
    printf 'fn f() {}\n#[cfg(test)]\n' >"$dir/dangling.rs" || exit 1
    for refused in unterminated unbalanced dangling; do
        [ -s "$dir/$refused.rs" ] || exit 1
        if scan "$dir/$refused.rs" >/dev/null 2>&1; then
            echo "check-host-boundary: self-test failed: $refused.rs was not refused" >&2
            exit 1
        fi
    done
)

if ! self_test; then
    exit 2
fi
if [ "${1:-}" = --self-test ]; then
    echo "check-host-boundary: self-test passed"
    exit 0
fi

# A guard that scans nothing reports success, which is the one failure mode worse
# than a noisy guard. Fail loudly if a root has moved out from under us, or
# cannot be listed in full.
for root in "${ROOTS[@]}"; do
    if [ ! -d "$root" ]; then
        echo "check-host-boundary: scan root '$root' does not exist (moved? renamed?)" >&2
        exit 2
    fi
done
listing=$(find "${ROOTS[@]}" -name '*.rs' | sort) || {
    echo "check-host-boundary: could not list the scan roots (see above)" >&2
    exit 2
}
files=()
while IFS= read -r file; do
    files+=("$file")
done <<<"$listing"
scanned=${#files[@]}

if [ "$scanned" -lt 10 ]; then
    echo "check-host-boundary: only $scanned files scanned — the roots look wrong" >&2
    exit 2
fi

found=$(scan "${files[@]}") || {
    echo "check-host-boundary: the scan did not complete (see above)" >&2
    exit 2
}
violations=0
if [ -n "$found" ]; then
    printf '%s\n' "$found" >&2
    violations=$(printf '%s\n' "$found" | wc -l)
fi

if [ "$violations" -ne 0 ]; then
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
fi

echo "host boundary clean: $scanned files in ${ROOTS[*]}, no direct fs/git calls"
