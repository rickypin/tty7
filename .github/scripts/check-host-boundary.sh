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
#      behind it in scope; here each top-level `#[cfg(test)]` item (a test
#      module, a test-only helper fn) is skipped from its attribute to its
#      closing brace, and everything around it is scanned. This used to stop at
#      the first `#[cfg(test)] mod …` instead, on the theory that tests come
#      last — they do not, and thousands of lines of production code after a
#      test module (in `ui/app.rs`, `terminal/remote.rs`, …) went unscanned.
#      An item the skipper cannot delimit fails the run rather than being
#      skipped to the end of the file, and `--self-test` proves both halves.
#   2. An explicit allowlist, keyed on (file, pattern) rather than whole files, so
#      a module exempted for its `.is_absolute()` still trips on a new
#      `std::fs::`. Every entry carries the reason its paths cannot be remote.
#
# Adding an entry is a deliberate act: if the path could ever be a workspace
# path, the answer is `Host`, not an allowlist line.
#
# Usage: bash .github/scripts/check-host-boundary.sh [--self-test]
# Exit 0 = clean, 1 = violations (printed to stderr), 2 = the scan itself is
# broken (missing roots, an undelimitable test item, a failed self-test).
# Every run starts with the self-test; `--self-test` runs only that.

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

# Every line of `file` that is not inside a top-level test-only item, as
# `<line number>:<text>`. Exits 3, naming the line, on an item it cannot
# delimit.
#
# A test-only item is one whose attributes, at column 0, include
# `#[cfg(test)]` or `#[cfg(all(test, …))]` — not `any(…, test)`, which is
# production code on some platform. rustfmt indents everything inside a
# top-level item and puts the line that closes it (`}`, `};`, `);`, `];`) at
# column 0, so:
#   - an item whose first line ends in `;` or `}` is that one line;
#   - one whose first line ends in `{`, `(` or `[` (a body, a signature split
#     over lines, a multi-line `use`) runs to the next column-0 line ending in
#     `;` or `}` — `) -> T {` and `where` in between end in neither;
#   - anything else (say a fixture `const` opening a raw string) is refused.
# Refusing is the safe side: guessing an end too late would skip production
# code — the very blindness this replaces — so a column-0 line that starts a
# new item before the current one has closed is refused too.
body_of() {
    awk '
        function refuse(why) {
            printf "%s:%d: %s\n", FILENAME, NR, why > "/dev/stderr"
            failed = 1
            exit 3
        }
        function last_char(s) {
            sub(/[[:space:]]+$/, "", s)
            return substr(s, length(s), 1)
        }
        BEGIN { pending = 0; skip = 0 }
        skip {
            if ($0 !~ /^[^[:space:]]/) next
            # Before the end test: a one-line item such as `fn f() { … }`
            # also ends in `}`, and taking it for the close would swallow it.
            if ($0 ~ /^(#\[|(pub|fn|impl|mod|use|struct|enum|union|const|static|type|trait|macro_rules!|async|unsafe|extern)[^A-Za-z0-9_])/)
                refuse("a new item starts before the test-only item on line " start " closed (a raw string at column 0? move the fixture into a file)")
            c = last_char($0)
            if (c == ";" || c == "}") skip = 0
            next
        }
        pending && (/^#\[/ || /^\/\//) { next }   # more attributes or comments on the same item
        pending {
            pending = 0
            if ($0 !~ /^[A-Za-z_]/) refuse("a test-only attribute is not followed by an item at column 0")
            c = last_char($0)
            if (c == ";" || c == "}") next
            if (c == "{" || c == "(" || c == "[") { skip = 1; start = NR; next }
            refuse("cannot tell where this test-only item ends; give it a body or keep it on one line")
        }
        /^#\[cfg\(test\)\][[:space:]]*$/ || /^#\[cfg\(all\(test[,)]/ { pending = 1; next }
        { print NR ":" $0 }
        END {
            if (failed) exit 3
            if (skip) { printf "%s:%d: test-only item never closes\n", FILENAME, start > "/dev/stderr"; exit 3 }
            if (pending) { printf "%s: file ends on a test-only attribute\n", FILENAME > "/dev/stderr"; exit 3 }
        }
    ' "$1"
}

# Violations in `file` as `<line number>:<text>`, comments and allowlisted
# lines dropped. Exits 2 when the file cannot be delimited.
hits_in() {
    local file=$1 body hit lineno text
    body=$(body_of "$file") || return 2
    while IFS= read -r hit; do
        lineno=${hit%%:*}
        text=${hit#*:}
        # Prose, not code.
        case "$(printf '%s' "$text" | sed 's/^[[:space:]]*//')" in '//'*) continue ;; esac
        if allowed "$file" "$text"; then
            continue
        fi
        printf '%s:%s\n' "$lineno" "$text"
    done < <(grep -E "^[0-9]+:.*($PATTERN)" <<<"$body" || true)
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
# fixtures first: production code after a test module, after a `mod tests;`
# declaration, after a test helper with a split signature and stacked
# attributes, after a multi-line tuple struct; an `any(…, test)` item (which is
# production); and the two shapes it must refuse rather than guess at.
# A subshell, so the temp dir's EXIT trap cannot outlive it.
self_test() (
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    cat >"$dir/mixed.rs" <<'EOF'
fn before() { let _ = std::fs::read("a"); }
#[cfg(test)]
mod tests {
    fn t() { let _ = std::fs::read("in test"); }
}
fn after_test_module() { let _ = std::fs::read("b"); }
#[cfg(test)]
mod declared;
fn after_declaration() { let _ = std::fs::read("c"); }
#[cfg(all(test, unix))]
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
#[cfg(test)]
// a comment between the attribute and the item
struct Wrapper(
    std::fs::File,
);
fn after_tuple_struct() { let _ = std::fs::read("e"); }
EOF
    got=$(hits_in "$dir/mixed.rs" | cut -d: -f1 | tr '\n' ' ')
    want="1 6 9 21 27 "
    if [ "$got" != "$want" ]; then
        echo "check-host-boundary: self-test failed: hits on lines '$got', want '$want'" >&2
        exit 1
    fi
    # A raw string's lines are not at a depth rustfmt controls.
    printf '#[cfg(test)]\nconst FIXTURE: &str = r#"\n}\n"#;\nfn prod() { let _ = std::fs::read("f"); }\n' >"$dir/raw.rs"
    # A closing brace off column 0 (unformatted code) must not swallow what follows.
    printf '#[cfg(test)]\nmod t {\n    fn x() {}\n    }\nfn prod() { let _ = std::fs::read("g"); }\n' >"$dir/lost.rs"
    for refused in raw lost; do
        status=0
        hits_in "$dir/$refused.rs" >/dev/null 2>&1 || status=$?
        if [ "$status" -ne 2 ]; then
            echo "check-host-boundary: self-test failed: $refused.rs was not refused (status $status)" >&2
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
# than a noisy guard. Fail loudly if a root has moved out from under us.
for root in "${ROOTS[@]}"; do
    if [ ! -d "$root" ]; then
        echo "check-host-boundary: scan root '$root' does not exist (moved? renamed?)" >&2
        exit 2
    fi
done

violations=0
scanned=0
while IFS= read -r file; do
    scanned=$((scanned + 1))
    hits=$(hits_in "$file") || {
        echo "check-host-boundary: could not scan $file (see above)" >&2
        exit 2
    }
    while IFS= read -r hit; do
        [ -n "$hit" ] || continue
        printf '%s:%s\n' "$file" "$hit" >&2
        violations=$((violations + 1))
    done <<<"$hits"
done < <(find "${ROOTS[@]}" -name '*.rs' | sort)

if [ "$scanned" -lt 10 ]; then
    echo "check-host-boundary: only $scanned files scanned — the roots look wrong" >&2
    exit 2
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
