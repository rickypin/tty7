#!/usr/bin/env bash
#
# The test suite as CI runs it, in a sandbox. Run this rather than a bare
# `cargo test`; it is also what CI runs on Linux and macOS.
#
# Why a sandbox: the tests spawn shells, daemons and agent-hook installers.
# These read HOME, the XDG dirs, TTY7_*, CLAUDE_CONFIG_DIR, CODEX_HOME,
# SSH_AUTH_SOCK, GIT_SSH_COMMAND and more. Run from a real login, they would
# act on the real tty7 config, the real agent hooks and the real ssh agent,
# and could find a live tty7 server's sockets. So every run starts from an
# empty environment plus the allowlist below. It gets a fresh, short
# directory (unix socket paths are capped near 104 bytes) for HOME, the XDG
# dirs and TMPDIR. Parallel runs, say one per worktree, never share it.
#
# Signals: the tests are started with no signal blocked and TERM, INT, HUP,
# QUIT and PIPE at their default action, whatever this shell inherited.
# A shell inside a tty7 pane can inherit the daemon's blocked SIGTERM, which
# Rust's `Command` passes on to every child. A test that SIGTERMs a child it
# spawned then fails, and the code is not at fault.
#
# Processes a test leaves behind are found by the sandbox path in their
# environment. Daemons detach from the process group, so the group would miss
# them. The path is random and new each run, so nothing outside the run
# matches. They are stopped when the script exits, and reported.
#
# Usage: scripts/test.sh [--target TRIPLE] [--threads N] [--profile P] [--keep] [STEP...]
#   STEP      build | nextest | e2e | doc | updater; default: all, in that order.
#   --target  default: the host triple. CI passes its matrix target.
#   --threads nextest's test threads; default: CPUs, at most 16 until the
#             known flaky tests are fixed.
#   --profile nextest profile from .config/nextest.toml; default: `default`.
#   --keep    keep the sandbox directory even when everything passed.
# Every requested step runs. The exit status is 1 if any failed, 2 on a usage
# or setup error.
#
# Needs cargo-nextest (`cargo install cargo-nextest --locked`) and perl.

set -euo pipefail

cd "$(dirname "$0")/.."

die() {
    echo "test.sh: $*" >&2
    exit 2
}

target=
threads=
profile=default
keep=false
steps=()
while [ $# -gt 0 ]; do
    case $1 in
    --target) target=${2:?--target needs a value}; shift 2 ;;
    --threads) threads=${2:?--threads needs a value}; shift 2 ;;
    --profile) profile=${2:?--profile needs a value}; shift 2 ;;
    --keep) keep=true; shift ;;
    build | nextest | e2e | doc | updater) steps+=("$1"); shift ;;
    -h | --help) sed -n '3,/^$/s/^# \{0,1\}//p' "$0"; exit 0 ;;
    *) die "unknown argument '$1' (see --help)" ;;
    esac
done
[ ${#steps[@]} -gt 0 ] || steps=(build nextest e2e doc updater)

command -v perl >/dev/null || die "perl is required"
command -v cargo >/dev/null || die "cargo is required"
real_cargo_home=${CARGO_HOME:-$HOME/.cargo}
# The sandbox's PATH starts with wherever this shell finds the toolchain:
# rustup's proxies are in ~/.cargo/bin when rustup installed itself, and in a
# keg of their own when Homebrew did (GitHub's macOS runners).
tool_path=
for tool in cargo rustup cargo-nextest; do
    found=$(command -v "$tool") || continue
    dir=$(dirname "$found")
    case ":$tool_path:" in *":$dir:"*) ;; *) tool_path=${tool_path:+$tool_path:}$dir ;; esac
done
real_rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
if [ -z "$target" ]; then
    target=$(rustc -vV | sed -n 's/^host: //p')
    [ -n "$target" ] || die "could not tell the host triple; pass --target"
fi
if [ -z "$threads" ]; then
    threads=$(getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu)
    [ "$threads" -le 16 ] || threads=16
fi
case " ${steps[*]} " in
*" nextest "* | *" updater "*)
    cargo nextest --version >/dev/null 2>&1 ||
        die "cargo-nextest is not installed: cargo install cargo-nextest --locked"
    ;;
esac

# ---------------------------------------------------------------- the sandbox

sb=$(mktemp -d /tmp/t7.XXXXXX) || die "could not create the sandbox directory"
[ -d "$sb" ] || die "could not create the sandbox directory"
mkdir -p "$sb"/{home,config,data,cache,state,run,tmp}
chmod 700 "$sb" "$sb/run"

case $(uname -s) in
Darwin) lang=en_US.UTF-8 ;;
*) lang=C.UTF-8 ;;
esac
sandbox_env=(
    PATH="$tool_path:$real_cargo_home/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    HOME="$sb/home"
    USER="${USER:-$(id -un)}"
    LOGNAME="${USER:-$(id -un)}"
    SHELL=/bin/bash
    LANG="$lang"
    TERM=xterm-256color
    TMPDIR="$sb/tmp"
    XDG_CONFIG_HOME="$sb/config"
    XDG_DATA_HOME="$sb/data"
    XDG_CACHE_HOME="$sb/cache"
    XDG_STATE_HOME="$sb/state"
    XDG_RUNTIME_DIR="$sb/run"
    CARGO_HOME="$real_cargo_home"
    RUSTUP_HOME="$real_rustup_home"
)
[ "$(uname -s)" != Linux ] || [ -n "${LIBGSSAPI_IMPL:-}" ] || sandbox_env+=(LIBGSSAPI_IMPL=mit)
# Settings that change how things are built, never what a test touches, pass
# through. The RUSTFLAGS family does not: it would override the `--config`
# rustflags below and silently drop `-D warnings`.
for name in $(compgen -e); do
    case $name in
    CARGO_HOME | RUSTUP_HOME) ;;
    RUSTFLAGS | RUSTDOCFLAGS | CARGO_ENCODED_RUST*FLAGS | CARGO_BUILD_RUST*FLAGS | CARGO_TARGET_*_RUSTFLAGS) ;;
    CARGO_* | RUSTUP_* | RUSTC_WRAPPER | RUSTC_WORKSPACE_WRAPPER | RUST_BACKTRACE | NEXTEST_* | CI | \
        LIBGSSAPI_IMPL | PKG_CONFIG* | CC | CXX | AR | CFLAGS | CXXFLAGS | LDFLAGS | \
        SDKROOT | DEVELOPER_DIR | MACOSX_DEPLOYMENT_TARGET)
        sandbox_env+=("$name=${!name}")
        ;;
    esac
done

# Runs "$@" in the sandbox: empty environment plus the list above, signals
# unblocked and at their defaults, stopped after `$1` seconds. A command that
# runs out of time exits 124, as with timeout(1), and the cleanup below stops
# whatever it left running.
# shellcheck disable=SC2016 # perl, not shell
RUN='
use strict;
use POSIX ();
my $limit = shift @ARGV;
$SIG{$_} = "DEFAULT" for qw(TERM INT HUP QUIT PIPE);
POSIX::sigprocmask(POSIX::SIG_SETMASK(), POSIX::SigSet->new()) or die "sigprocmask: $!\n";
my $pid = fork() // die "fork: $!\n";
if ($pid == 0) { exec { $ARGV[0] } @ARGV; die "exec $ARGV[0]: $!\n"; }
my $timed_out = 0;
$SIG{ALRM} = sub {
    if ($timed_out) { kill "KILL", $pid; return; }
    $timed_out = 1;
    kill "TERM", $pid;
    alarm 30;
};
alarm $limit;
while (waitpid($pid, 0) < 0) { die "waitpid: $!\n" unless $!{EINTR}; }
my $status = $?;
alarm 0;
if ($timed_out) { print STDERR "test.sh: still running after ${limit}s, stopped\n"; exit 124; }
exit($status & 127 ? 128 + ($status & 127) : $status >> 8);
'
in_sandbox() {
    env -i "${sandbox_env[@]}" perl -e "$RUN" "$@"
}

# Pids of live processes whose environment mentions the sandbox. This script's
# own environment does not, nor does the grep's. Never fails: it runs from the
# EXIT trap.
leftovers() {
    local pid rest out
    case $(uname -s) in
    Linux)
        { grep -lzF -- "$sb" /proc/[0-9]*/environ 2>/dev/null || true; } |
            sed -n 's|^/proc/\([0-9]*\)/environ$|\1|p'
        ;;
    Darwin)
        # Matched in bash: a grep over `ps -E` would find itself.
        out=$(ps -E -ww -x -o pid=,command= 2>/dev/null) || return 0
        while read -r pid rest; do
            case $rest in *"$sb"*) echo "$pid" ;; esac
        done <<<"$out"
        ;;
    esac
    return 0
}

failed=()
cleanup() {
    local pids
    pids=$(leftovers)
    if [ -n "$pids" ]; then
        echo "test.sh: stopping processes the tests left running:" >&2
        ps -o pid=,command= -p "$(printf '%s\n' "$pids" | paste -sd, -)" >&2 || true
        # shellcheck disable=SC2086
        kill -TERM $pids 2>/dev/null || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            [ -n "$(leftovers)" ] || break
            sleep 0.5
        done
        pids=$(leftovers)
        # shellcheck disable=SC2086
        [ -z "$pids" ] || kill -KILL $pids 2>/dev/null || true
    fi
    if [ ${#failed[@]} -eq 0 ] && ! $keep; then
        rm -rf "$sb"
    else
        echo "test.sh: sandbox kept at $sb" >&2
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# The point of the exercise: prove the children really start unblocked.
if [ -r /proc/self/status ]; then
    # shellcheck disable=SC2016 # awk's $2
    blocked=$(in_sandbox 10 awk '/^SigBlk:/ { print $2 }' /proc/self/status)
    case $blocked in
    *[!0]* | '') die "the sandbox still blocks signals (SigBlk: ${blocked:-?})" ;;
    esac
fi
# And that the toolchain is reachable from inside it, so a broken PATH is a
# setup error here rather than every step failing.
in_sandbox 60 cargo --version >/dev/null || die "cargo does not run inside the sandbox (PATH=$tool_path:...)"

# -------------------------------------------------------------------- steps

deny="target.$target.rustflags=['-D','warnings']"
cargo_args=(--locked --config "$deny" --target "$target")

step() { # name, timeout in seconds, command...
    local name=$1 limit=$2 start status=0
    shift 2
    echo "==> $name: $*" >&2
    start=$(date +%s)
    in_sandbox "$limit" "$@" || status=$?
    if [ "$status" -eq 0 ]; then
        echo "==> $name: ok in $(($(date +%s) - start))s" >&2
    else
        echo "==> $name: FAILED (exit $status) after $(($(date +%s) - start))s" >&2
        failed+=("$name")
    fi
}

for s in "${steps[@]}"; do
    case $s in
    build) step build 3600 cargo build "${cargo_args[@]}" ;;
    nextest) step nextest 2400 cargo nextest run "${cargo_args[@]}" --profile "$profile" --test-threads "$threads" ;;
    e2e) step e2e 900 cargo test "${cargo_args[@]}" -p tty7-cli --test cli_e2e ;;
    doc) step doc 1200 cargo test "${cargo_args[@]}" --doc ;;
    updater) step updater 1200 cargo nextest run "${cargo_args[@]}" --profile "$profile" --features updater --bin tty7-updater ;;
    esac
done

if [ ${#failed[@]} -gt 0 ]; then
    echo "test.sh: failed: ${failed[*]}" >&2
    exit 1
fi
echo "test.sh: all passed: ${steps[*]}" >&2
