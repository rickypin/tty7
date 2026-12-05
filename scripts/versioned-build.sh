#!/usr/bin/env bash
# Build tty7-server and the tty7 CLI for this machine from a committed tree,
# and keep them, read-only, in a directory of their own named for the version
# and the commit, with their SHA-256 sums and a record of how they were built.
#
#   scripts/versioned-build.sh [--out DIR]
#
# Builds the tree this script is in, as checked out (HEAD), wherever it is
# run from, in release, for the host's own target.
# Refuses a tree with changes to tracked files, before the build or after it,
# and binaries that do not report exactly HEAD's commit, unmodified, and a
# version of this fork (+rp.N): a kept build is the commit it names. A second
# build of the same commit (another toolchain, other flags) is refused as
# already kept, once it is built and has said its version; a different build
# wants a new +rp.N.
#
# Needs bash and GNU coreutils (realpath -m, mv -T, sha256sum): Linux.
#
# DIR defaults to ${XDG_DATA_HOME:-$HOME/.local/share}/tty7-builds. The build
# lands in DIR/<version>-<commit>/:
#   tty7-server, tty7   the binaries
#   SHA256SUMS          check with: cd <that dir> && sha256sum -c SHA256SUMS
#   BUILD-INFO          commit, version, target, toolchain, RUSTFLAGS, lock
#                       file digest, time, and what each binary says for
#                       --version
# Anything already at that name is never touched: a build is kept once, and a
# running server may be executing from it. The directory is filled under a
# temporary name and renamed into place, so it is never half filled, and is
# then checked against its sums where it landed.
#
# The CLI there finds the server next to it, so `<dir>/tty7 server restart`
# hands a running server over to that build (unless TTY7_SERVER_EXE names
# another). A server tells its clients its version, not its commit: give each
# build that is deployed a +rp.N of its own, or a later one is told apart
# from the one it replaced only by its instance. Do not remove a directory a
# server is running from.
#
# The build uses CARGO_TARGET_DIR if set, else this tree's target/; do not
# share one between worktrees. Nothing here starts or talks to a server:
# the binaries are run only for --version, which answers without reaching
# one, and all the same with an empty environment and a scratch home and
# configuration directory.
set -euo pipefail

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'
}

out=${XDG_DATA_HOME:-$HOME/.local/share}/tty7-builds
while [ $# -gt 0 ]; do
    case $1 in
        --out)
            if [ $# -lt 2 ] || [ -z "$2" ]; then
                echo "--out needs a directory" >&2
                exit 2
            fi
            out=$2
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "unknown argument: $1 (see --help)" >&2
            exit 2
            ;;
    esac
done

# Before changing directory, so a relative DIR is where it was run from.
out=$(realpath -m -- "$out")
root=$(git -C "$(dirname -- "$(realpath -- "$0")")" rev-parse --show-toplevel)
cd "$root"

# A failed `git status` stops the script, rather than reading as a clean tree.
require_clean() {
    local changes
    changes=$(git --no-optional-locks status --porcelain --untracked-files=no) || {
        echo "refusing: could not read the tree's status with git status" >&2
        exit 1
    }
    if [ -n "$changes" ]; then
        echo "refusing: tracked files have changes$1; commit or stash them first" >&2
        printf '%s\n' "$changes" >&2
        exit 1
    fi
}
require_clean ""
commit=$(git rev-parse HEAD)
short=${commit:0:12}
echo "building $root at $short into $out" >&2

host=$(rustc -vV | sed -n 's/^host: //p')
[ -n "$host" ] || { echo "could not tell the host target from rustc -vV" >&2; exit 1; }
target_dir=${CARGO_TARGET_DIR:-$root/target}

cargo build --release --locked --target "$host" -p tty7-server -p tty7-cli
bin_dir=$target_dir/$host/release
for bin in tty7-server tty7; do
    [ -x "$bin_dir/$bin" ] || { echo "no $bin in $bin_dir after the build" >&2; exit 1; }
done
# The binaries' own `(<commit>, modified)` covers only the sources their
# build scripts watch; this covers the rest of the tree, checked before the
# build and after it (a change made and undone in between is not seen).
require_clean " since the build started"
head_now=$(git rev-parse HEAD)
[ "$head_now" = "$commit" ] || {
    echo "refusing: HEAD moved from $short to ${head_now:0:12} during the build" >&2
    exit 1
}

scratch=$(mktemp -d)
tmp=
cleanup() {
    rm -rf -- "$scratch"
    # A directory left half filled by a failure, never one renamed into place.
    if [ -n "$tmp" ] && [ -d "$tmp" ]; then
        chmod u+w "$tmp"
        rm -rf -- "$tmp"
    fi
}
trap cleanup EXIT
# These signals end the script through `exit`, so the cleanup above still
# runs.
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 131' QUIT
trap 'exit 143' TERM

# Copied first, and everything below is checked on the copies: the target
# directory can be built over meanwhile.
mkdir -p "$out"
tmp=$(mktemp -d "$out/.incoming.XXXXXX")
cp "$bin_dir/tty7-server" "$bin_dir/tty7" "$tmp/"

mkdir -p "$scratch/home" "$scratch/config"
version_of() {
    env -i HOME="$scratch/home" TTY7_CONFIG_DIR="$scratch/config" PATH=/usr/bin:/bin \
        "$tmp/$1" --version
}
server_says=$(version_of tty7-server)
cli_says=$(version_of tty7)

# Exactly `<name> <version> (<commit>)`: HEAD's commit, unmodified (a build
# from changed sources says `(<commit>, modified)`; see
# build-support/commit.rs), and a version that marks a build of this fork.
version=${server_says#tty7-server }
version=${version% (*}
case $version in
    *+rp.*) ;;
    *)
        echo "refusing: tty7-server reports '$server_says', not a version of this fork (+rp.N)" >&2
        exit 1
        ;;
esac
if [ "$server_says" != "tty7-server $version ($short)" ] ||
    [ "$cli_says" != "tty7 $version ($short)" ]; then
    echo "refusing: the binaries report '$server_says' and '$cli_says'," \
        "not version $version at commit $short, unmodified" >&2
    exit 1
fi

name=$version-$short
dest=$out/$name
# Whatever is at `$dest`, a symlink to nothing included, is left as it is.
refuse_existing() {
    if [ -d "$dest" ] && [ ! -L "$dest" ]; then
        echo "already kept: $dest (left as it is)" >&2
    else
        echo "refusing: $dest exists and is not a kept build (left as it is)" >&2
    fi
    exit 1
}
if [ -e "$dest" ] || [ -L "$dest" ]; then
    refuse_existing
fi
(cd "$tmp" && sha256sum tty7-server tty7 > SHA256SUMS)
# Each taken on its own, where a failure stops the script, rather than inside
# the echo below, where it would leave an empty field.
rustc_says=$(rustc -V)
cargo_says=$(cargo -V)
lock_sum=$(sha256sum Cargo.lock)
lock_sum=${lock_sum%% *}
built=$(date -u +%Y-%m-%dT%H:%M:%SZ)
{
    echo "commit: $commit"
    echo "version: $version"
    echo "target: $host"
    echo "profile: release"
    echo "rustc: $rustc_says"
    echo "cargo: $cargo_says"
    echo "RUSTFLAGS: ${RUSTFLAGS-(unset)}"
    echo "CARGO_ENCODED_RUSTFLAGS: ${CARGO_ENCODED_RUSTFLAGS-(unset)}"
    echo "Cargo.lock sha256: $lock_sum"
    echo "built: $built"
    echo "tty7-server --version: $server_says"
    echo "tty7 --version: $cli_says"
} > "$tmp/BUILD-INFO"
chmod 0555 "$tmp/tty7-server" "$tmp/tty7"
chmod 0444 "$tmp/SHA256SUMS" "$tmp/BUILD-INFO"
chmod 0555 "$tmp"
# Into place in one step, and never over or into anything of that name made
# since the check above: `-n` leaves `$tmp` where it is if `$dest` exists by
# then, and `-T` keeps it from being moved inside it. Whether `$tmp` is still
# there is what tells if it moved, not mv's status: GNU mv skips with status
# 0 in some versions and 1 in others. Both are in `$out`, so the rename does
# not need `$tmp` itself to be writable.
mv_status=0
mv -n -T "$tmp" "$dest" 2>"$scratch/mv.err" || mv_status=$?
if [ -e "$tmp" ]; then
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        refuse_existing
    fi
    echo "could not move the build into $dest; nothing was kept:" >&2
    if [ -s "$scratch/mv.err" ]; then
        cat "$scratch/mv.err" >&2
    else
        echo "mv gave no reason (status $mv_status)" >&2
    fi
    exit 1
fi
if [ "$mv_status" -ne 0 ]; then
    echo "mv reported a failure (status $mv_status), but the build was moved:" >&2
    cat "$scratch/mv.err" >&2
fi

# What was kept, checked where it now is. A directory that fails this was
# renamed into place all the same, and is left there for a look.
if ! (cd "$dest" && sha256sum --quiet -c SHA256SUMS && [ -s BUILD-INFO ]); then
    echo "refusing: $dest does not match its SHA256SUMS, or has no BUILD-INFO;" \
        "it is left there: remove it (chmod -R u+w first) before building this commit again" >&2
    exit 1
fi
echo "kept $dest"
cat "$dest/SHA256SUMS"
