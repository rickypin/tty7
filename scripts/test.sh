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
# A Cargo config that would hand the tests variables of its own (`[env]`) or
# run them through something else (a target `runner`) is refused.
#
# Signals: each step starts with no signal blocked and TERM, INT, HUP, QUIT
# and PIPE at their default action, whatever this shell inherited. (Rust's
# runtime then ignores SIGPIPE in its own binaries, as it always does.)
# A shell inside a tty7 pane can inherit the daemon's blocked SIGTERM, which
# Rust's `Command` passes on to every child. A test that SIGTERMs a child it
# spawned then fails, and the code is not at fault.
#
# Each step runs in a process group of its own. A step that runs out of time
# has the whole group stopped, and so does one that ends with part of its
# group still running. Processes that left the group (daemons detach) are
# found by their environment: a variable, other than PWD and OLDPWD, whose
# value lies inside the sandbox. The sandbox path is random and new each run,
# so a shell that merely `cd`s into it, or a `tail -f` of a file in it, does
# not match. They are stopped when the script exits, and reported; if the
# scan itself fails, the run fails.
#
# Usage: scripts/test.sh [--target TRIPLE] [--threads N|num-cpus] [--profile P] [--keep]
#                        [--handoff-from FILE [--handoff-to FILE]] [STEP...]
#   STEP      build | nextest | e2e | doc | updater | clippy; default: build,
#             nextest, e2e, doc, updater (clippy is explicit; CI runs it as a
#             job). Also `rehearsal`, never by default and on Linux and macOS
#             only: hands a daemon of another build over to this one and
#             back (crates/tty7-server/tests/handoff_rehearsal.rs).
#   --target  default: the host triple. CI passes its matrix target.
#   --threads nextest's test threads; default: `num-cpus`, the CPUs this
#             process may run on.
#   --profile nextest profile from .config/nextest.toml; default: `default`.
#   --keep    keep the sandbox directory even when everything passed.
#   --handoff-from  for `rehearsal`: the tty7-server of the other build, such
#             as a copy of the one a machine runs. Required by that step.
#   --handoff-to    for `rehearsal`: the build to hand over to, and the one
#             the way back starts from; default: the tty7-server cargo builds
#             for the test.
# Every requested step runs. The exit status is 1 if any failed, 2 on a usage
# or setup error, or when leftover processes could not be looked for.
#
# Needs cargo-nextest (`cargo install cargo-nextest --locked`) and perl.

set -euo pipefail

# A shell in a tty7 pane can have TERM blocked (see Signals above), and so
# would this script then: its traps would never run, and a TERM sent to it
# would be lost. So it starts over once, with nothing blocked.
if [ -z "${T7_TEST_SH_UNBLOCKED:-}" ] && command -v perl >/dev/null; then
    xtrace=
    case $- in *x*) xtrace=-x ;; esac
    T7_TEST_SH_UNBLOCKED=1 exec perl -MPOSIX -e '
        POSIX::sigprocmask(POSIX::SIG_SETMASK(), POSIX::SigSet->new()) or die "sigprocmask: $!\n";
        exec { $ARGV[0] } @ARGV or die "exec $ARGV[0]: $!\n";' -- "$BASH" ${xtrace:+"$xtrace"} "$0" "$@"
fi

# The script itself, links resolved, so that it finds the repository however
# it was started: through a link from elsewhere, or as `bash test.sh`.
script=$(perl -MCwd -e 'print Cwd::abs_path(shift)' "$0") || script=
if [ -z "$script" ]; then
    echo "test.sh: cannot tell where this script is" >&2
    exit 2
fi
# Paths given on the command line are taken from where it was run.
invoked_from=$PWD
cd "$(dirname "$script")/.."

die() {
    echo "test.sh: $*" >&2
    exit 2
}

target=
threads=
profile=default
keep=false
handoff_from=
handoff_to=
steps=()
while [ $# -gt 0 ]; do
    case $1 in
    --target) target=${2:?--target needs a value}; shift 2 ;;
    --threads) threads=${2:?--threads needs a value}; shift 2 ;;
    --profile) profile=${2:?--profile needs a value}; shift 2 ;;
    --keep) keep=true; shift ;;
    --handoff-from) handoff_from=${2:?--handoff-from needs a file}; shift 2 ;;
    --handoff-to) handoff_to=${2:?--handoff-to needs a file}; shift 2 ;;
    build | nextest | e2e | doc | updater | clippy | rehearsal) steps+=("$1"); shift ;;
    -h | --help) sed -n '3,/^$/s/^# \{0,1\}//p' "$script"; exit 0 ;;
    *) die "unknown argument '$1' (see --help)" ;;
    esac
done
[ ${#steps[@]} -gt 0 ] || steps=(build nextest e2e doc updater)

# The rehearsal's builds, as absolute paths: the sandbox starts elsewhere.
absolute_file() { # option, path
    local path=$2
    case $path in /*) ;; *) path=$invoked_from/$path ;; esac
    [ -f "$path" ] || die "$1 $2: no such file"
    printf '%s\n' "$path"
}
case " ${steps[*]} " in
*" rehearsal "*)
    # Elsewhere its tests compile to nothing, and nextest would only say it
    # found none to run.
    case $(uname -s) in
    Linux | Darwin) ;;
    *) die "the rehearsal step runs on Linux and macOS only" ;;
    esac
    [ -n "$handoff_from" ] || die "the rehearsal step needs --handoff-from FILE: a tty7-server of another build"
    handoff_from=$(absolute_file --handoff-from "$handoff_from")
    [ -z "$handoff_to" ] || handoff_to=$(absolute_file --handoff-to "$handoff_to")
    ;;
*)
    [ -z "$handoff_from$handoff_to" ] || die "--handoff-from and --handoff-to are for the rehearsal step only"
    ;;
esac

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
# nextest counts them itself: unlike a count of online CPUs, on Linux its
# count takes in the affinity mask and a container's CPU quota.
[ -n "$threads" ] || threads=num-cpus
# A terminal with `tostop` set stops a background process group the moment it
# writes to it, and every step is one: the run would hang at its first line.
if { [ -t 1 ] || [ -t 2 ]; } && modes=$(stty -a 2>/dev/null </dev/tty) &&
    printf '%s\n' "$modes" | grep -Eq '(^|[[:space:];])tostop([[:space:];]|$)'; then
    die "the terminal has tostop set, which would stop each step at its first line of output; run: stty -tostop"
fi

# Cargo reads the .cargo/config(.toml) of the repository, of every directory
# above it, and of CARGO_HOME. Two things there would undo the sandbox, so a
# config that has them is refused, not guessed at: `[env]`, whose variables
# reach the tests (a way back in for a live socket or an agent's config), and
# a target `runner`, which could stand in for the tests (`echo` passes them
# all without running one). `include` is refused too, since this check does
# not follow it.
# shellcheck disable=SC2016 # perl, not shell
CONFIG_CHECK='
use strict;
my $bad = 0;
for my $file (@ARGV) {
    open(my $fh, "<", $file) or next;
    my ($table, %said) = ("");
    while (my $line = <$fh>) {
        $line =~ s/^\xEF\xBB\xBF// if $. == 1;
        # Drop a comment: a # outside quotes and everything after it.
        $line =~ s/^((?:[^#"\x27]|"(?:[^"\\]|\\.)*"|\x27[^\x27]*\x27)*)#.*/$1/s;
        next if $line =~ /^\s*$/;
        my $path = $table;  # a line that goes on with an inline table
        if ($line =~ /^\s*\[\[?(.*?)\]\]?\s*(?:#.*)?$/) {
            ($table = $1) =~ s/[\s"\x27]//g;
            $path = $table;
        } elsif ($line =~ /^\s*([^=#\[{]+?)\s*=/) {
            (my $key = $1) =~ s/[\s"\x27]//g;
            $path = $table eq "" ? $key : "$table.$key";
        }
        # `runner` is a key only under [target], however the table is written
        # (dotted keys, inline tables over several lines); an alias may share
        # the name.
        my $why =
            $path =~ /^env(\.|$)/ ? "sets [env], which would reach the tests"
          : $path !~ /^alias(\.|$)/ && $line =~ /(?:^|[\s{,.])["\x27]?runner["\x27]?\s*=/
            ? "sets a target runner, which could stand in for the tests"
          : $path eq "include" ? "includes other config files, which this check does not follow"
          : undef;
        next unless defined $why && !$said{$why}++;
        print STDERR "test.sh: $file:$.: $why; move it out of the way\n";
        $bad = 1;
    }
}
exit $bad;
'
# Where both `config` and `config.toml` exist, Cargo reads only the first.
# The walk starts from the physical directory, as Cargo's does.
config_in() {
    if [ -f "$1/config" ]; then configs+=("$1/config"); else configs+=("$1/config.toml"); fi
}
configs=()
config_in "$real_cargo_home"
dir=$(pwd -P)
while :; do
    config_in "$dir/.cargo"
    [ "$dir" != / ] || break
    dir=$(dirname "$dir")
done
perl -e "$CONFIG_CHECK" "${configs[@]}" || exit 2

# ---------------------------------------------------------------- the sandbox

sb=$(mktemp -d /tmp/t7.XXXXXX) || die "could not create the sandbox directory"
[ -d "$sb" ] || die "could not create the sandbox directory"
# Named as the kernel names it. On macOS /tmp is a link to /private/tmp, and a
# shell that reports its resolved cwd would otherwise not see HOME in it (no
# `~`), nor would the cleanup know a test's resolved temp dir as the sandbox.
sb=$(cd "$sb" && pwd -P) || die "could not resolve the sandbox directory"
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
[ -z "$handoff_from" ] || sandbox_env+=("TTY7_HANDOFF_FROM=$handoff_from")
[ -z "$handoff_to" ] || sandbox_env+=("TTY7_HANDOFF_TO=$handoff_to")
# Settings that change how things are built, never what runs or what a test
# touches, pass through, by name (CARGO_TARGET_*_LINKER names a linker).
# Everything else stays out, notably: the RUSTFLAGS family, which would
# override the `--config` rustflags below and drop `-D warnings`;
# CARGO_TARGET_*_RUNNER, which could run the tests through anything at all,
# `echo` included; RUSTUP_TOOLCHAIN, which would override rust-toolchain.toml;
# NEXTEST_*, which could turn retries back on; and registry tokens.
for name in $(compgen -e); do
    case $name in
    CARGO_TARGET_DIR | CARGO_INCREMENTAL | CARGO_BUILD_JOBS | CARGO_TERM_COLOR | \
        CARGO_NET_RETRY | CARGO_NET_GIT_FETCH_WITH_CLI | CARGO_NET_OFFLINE | \
        CARGO_PROFILE_*_DEBUG | CARGO_PROFILE_*_INCREMENTAL | CARGO_PROFILE_*_CODEGEN_UNITS | \
        RUSTC_WRAPPER | RUSTC_WORKSPACE_WRAPPER | RUST_BACKTRACE | CI | \
        CARGO_TARGET_*_LINKER | LIBGSSAPI_IMPL | PKG_CONFIG_PATH | PKG_CONFIG_LIBDIR | \
        PKG_CONFIG_SYSROOT_DIR | CC | CXX | AR | CFLAGS | CXXFLAGS | LDFLAGS | \
        SDKROOT | DEVELOPER_DIR | MACOSX_DEPLOYMENT_TARGET)
        sandbox_env+=("$name=${!name}")
        ;;
    esac
done

# Runs "$@" in the sandbox: empty environment plus the list above, signals
# unblocked and at their defaults, in a process group of its own, stopped
# after `$1` seconds. A command that runs out of time exits 124, as with
# timeout(1); its whole group gets TERM, then KILL 30s later. Whatever is
# still in the group when the command itself has exited (a test binary its
# cargo gave up on, a child that ignores TERM) is stopped the same way before
# the runner returns, so nothing of one step overlaps the next. The cleanup
# below stops whatever left the group. INT and TERM sent to the runner are
# passed on to the group.
# shellcheck disable=SC2016 # perl, not shell
RUN='
use strict;
use POSIX ();
use Time::HiRes ();
my $limit = shift @ARGV;
$SIG{$_} = "DEFAULT" for qw(TERM INT HUP QUIT PIPE);
my ($pid, $stopping, $last_cancel, $timed_out);  # $stopping: when the group was first told to stop
sub stop_group {
    my ($sig) = @_;
    kill $sig, -$pid;
    return if defined $stopping;
    $stopping = time;
    alarm 30;  # then KILL, however many times it is asked to stop
}
# INT or TERM: passed on to the group once. A second one within two seconds is
# the same request twice (a terminal Ctrl-C reaches this runner and test.sh,
# which passes it on as well); a later one is passed on again.
sub cancel {
    my ($sig) = @_;
    my $now = Time::HiRes::time();
    return if defined $last_cancel && $now - $last_cancel < 2;
    $last_cancel = $now;
    stop_group($sig) if $pid;
}
$SIG{INT} = sub { cancel("INT") };
$SIG{TERM} = sub { cancel("TERM") };
$SIG{ALRM} = sub {
    if (defined $stopping) { kill "KILL", -$pid; return; }
    $timed_out = 1;
    stop_group("TERM");
};
POSIX::sigprocmask(POSIX::SIG_SETMASK(), POSIX::SigSet->new()) or die "sigprocmask: $!\n";
$pid = fork() // die "fork: $!\n";
if ($pid == 0) {  # exec resets the two handlers above to their defaults
    POSIX::setpgid(0, 0) or die "setpgid: $!\n";
    exec { $ARGV[0] } @ARGV;
    die "exec $ARGV[0]: $!\n";
}
POSIX::setpgid($pid, $pid);  # also from this side, so it holds before any kill
if (defined $last_cancel) { stop_group("TERM"); } else { alarm $limit; }
while (waitpid($pid, 0) < 0) { die "waitpid: $!\n" unless $!{EINTR}; }
my $status = $?;
alarm 0;
if (kill 0, -$pid) {
    unless (defined $stopping) {
        print STDERR "test.sh: stopping what the step left in its process group\n";
        kill "TERM", -$pid;
        $stopping = time;
    }
    select(undef, undef, undef, 0.2) while kill(0, -$pid) && time < $stopping + 30;
    kill "KILL", -$pid if kill 0, -$pid;
}
if ($timed_out) { print STDERR "test.sh: still running after ${limit}s, stopped\n"; exit 124; }
exit($status & 127 ? 128 + ($status & 127) : $status >> 8);
'
in_sandbox() {
    env -i "${sandbox_env[@]}" perl -e "$RUN" "$@"
}

# Pids of live processes with an environment variable, other than PWD and
# OLDPWD, whose value (or one `:`-separated part of it) is the sandbox or lies
# inside it. Neither this script's environment nor the scanner's has one.
# Fails when it cannot look. On Linux a process that made itself undumpable
# hides its environment and is missed; nothing the tests start does that.
# shellcheck disable=SC2016 # perl, not shell
LEFTOVERS='
use strict;
my @roots = @ARGV;
sub ours {
    my ($name, $value) = @_;
    return 0 if $name eq "PWD" || $name eq "OLDPWD";
    for my $part (split /:/, $value) {
        for my $root (@roots) {
            return 1 if $part eq $root || index($part, "$root/") == 0;
        }
    }
    return 0;
}
if ($^O eq "linux") {
    opendir(my $proc, "/proc") or die "cannot read /proc: $!\n";
    for my $pid (grep { /^\d+$/ } readdir $proc) {
        open(my $fh, "<", "/proc/$pid/environ") or next;  # gone, or not ours to read
        local $/;
        my $env = <$fh> // next;
        for my $entry (split /\0/, $env) {
            my ($name, $value) = split /=/, $entry, 2;
            if (defined $value && ours($name, $value)) { print "$pid\n"; last; }
        }
    }
} else {
    # macOS: `ps -E` prints the command line and then the environment, on
    # one line. The command line, as plain `ps` prints it, is cut off the
    # front first, so an argument that looks like NAME=value (a `grep
    # HOME=...` watching the run) does not count. Plain `ps` runs before and
    # after, and a process that names the sandbox but changed its command
    # line in between (it started, or ran exec) means another look. A value
    # with spaces in it still reads as several words, so a variable quoting
    # ` NAME=<sandbox path>` would be misread; nothing outside the run knows
    # the path, which is random.
    sub ps {
        my @lines = `ps @_ -ww -x -o pid=,command= 2>/dev/null`;
        die "ps failed\n" if $? != 0;
        return map { chomp; s/^\s+//; my ($pid, $rest) = split / /, $_, 2; [$pid, $rest // ""] } @lines;
    }
    for my $look (1 .. 3) {
        my %before = map { @$_ } ps();
        my @with_env = ps("-E");
        my %after = map { @$_ } ps();
        my ($unsettled, @found) = (0);
        for (@with_env) {
            my ($pid, $line) = @$_;
            next if $pid == $$ || !grep { index($line, $_) >= 0 } @roots;
            my $command = $before{$pid};
            if (!defined $command || ($after{$pid} // "") ne $command || index($line, $command) != 0) {
                $unsettled = 1;
                next;
            }
            for my $word (split " ", substr($line, length $command)) {
                if ($word =~ /^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/ && ours($1, $2)) { push @found, $pid; last; }
            }
        }
        if (!$unsettled || $look == 3) { print "$_\n" for @found; last; }
    }
}
'
leftovers() {
    perl -e "$LEFTOVERS" "$sb"
}

failed=()
cleanup() {
    local pids scan_failed=false
    pids=$(leftovers) || { pids=; scan_failed=true; }
    if [ -n "$pids" ]; then
        echo "test.sh: stopping processes the tests left running:" >&2
        ps -o pid=,command= -p "$(printf '%s\n' "$pids" | paste -sd, -)" >&2 || true
        # shellcheck disable=SC2086
        kill -TERM $pids 2>/dev/null || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            [ -n "$(leftovers || true)" ] || break
            sleep 0.5
        done
        pids=$(leftovers) || { pids=; scan_failed=true; }
        # shellcheck disable=SC2086
        [ -z "$pids" ] || kill -KILL $pids 2>/dev/null || true
    fi
    if $scan_failed; then
        echo "test.sh: could not look for processes the tests left running" >&2
    fi
    if [ ${#failed[@]} -eq 0 ] && ! $keep && ! $scan_failed; then
        rm -rf "$sb"
    else
        echo "test.sh: sandbox kept at $sb" >&2
    fi
    if $scan_failed; then exit 2; fi
}
trap cleanup EXIT
# A step runs in the background, with this shell waiting on it, so that INT or
# TERM reach this shell at once rather than when the step ends. Either is
# passed on to the runner as TERM (a background job starts with INT ignored,
# until the runner resets it), and the runner gets the time it needs to stop
# its group: 30 seconds at most.
current=
on_signal() { # exit status
    if [ -n "$current" ]; then
        kill -TERM "$current" 2>/dev/null || true
        wait "$current" 2>/dev/null || true
    fi
    exit "$1"
}
trap 'on_signal 130' INT
trap 'on_signal 143' TERM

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
case " ${steps[*]} " in
*" nextest "* | *" updater "* | *" rehearsal "*)
    in_sandbox 60 cargo nextest --version >/dev/null 2>&1 ||
        die "cargo-nextest does not run inside the sandbox; install it: cargo install cargo-nextest --locked"
    ;;
esac
if [ -z "$target" ]; then
    target=$(in_sandbox 60 rustc -vV | sed -n 's/^host: //p') || target=
    [ -n "$target" ] || die "could not tell the host triple; pass --target"
fi

# -------------------------------------------------------------------- steps

deny="target.$target.rustflags=['-D','warnings']"
cargo_args=(--locked --config "$deny" --target "$target")

step() { # name, timeout in seconds, command...
    local name=$1 limit=$2 start status=0
    shift 2
    echo "==> $name: $*" >&2
    start=$(date +%s)
    # stdin is /dev/null: the step runs in a process group of its own, which a
    # terminal would stop the moment anything in it read from the terminal.
    # `exec`, so that $! is the runner itself, which passes signals on.
    (exec env -i "${sandbox_env[@]}" perl -e "$RUN" "$limit" "$@") </dev/null &
    current=$!
    wait "$current" || status=$?
    current=
    if [ "$status" -eq 0 ]; then
        echo "==> $name: ok in $(($(date +%s) - start))s" >&2
    else
        echo "==> $name: FAILED (exit $status) after $(($(date +%s) - start))s" >&2
        failed+=("$name")
    fi
}

for s in "${steps[@]}"; do
    case $s in
    # Time limits sit inside CI's step limits (ci.yml), so a hang is reported
    # here, step by step, before Actions kills the job.
    build) step build 1800 cargo build "${cargo_args[@]}" --workspace ;;
    nextest) step nextest 1200 cargo nextest run "${cargo_args[@]}" --workspace --profile "$profile" --test-threads "$threads" ;;
    e2e) step e2e 300 cargo test "${cargo_args[@]}" -p tty7-cli --test cli_e2e ;;
    doc) step doc 300 cargo test "${cargo_args[@]}" --workspace --doc ;;
    updater) step updater 420 cargo nextest run "${cargo_args[@]}" --profile "$profile" --test-threads "$threads" --features updater --bin tty7-updater ;;
    # Clippy has a large historical warning baseline. Enforce the workspace's
    # declared deny lints now without turning the whole baseline into a gate;
    # the rest can be ratcheted later.
    clippy) step clippy 900 cargo clippy "${cargo_args[@]}" --workspace --all-targets -- -A clippy::all -D clippy::dbg_macro -D clippy::todo ;;
    # Built first, under the build's limit: on a cold cache compiling is most
    # of the run, and the rehearsal's own limit is for the handoffs.
    rehearsal)
        step rehearsal-build 1800 cargo nextest run "${cargo_args[@]}" --profile "$profile" -p tty7-server --test handoff_rehearsal --no-run
        step rehearsal 900 cargo nextest run "${cargo_args[@]}" --profile "$profile" --test-threads "$threads" -p tty7-server --test handoff_rehearsal --run-ignored only
        ;;
    esac
done

if [ ${#failed[@]} -gt 0 ]; then
    echo "test.sh: failed: ${failed[*]}" >&2
    exit 1
fi
echo "test.sh: all passed: ${steps[*]}" >&2
