//! Stdout for a command that lives inside pipelines.
//!
//! A reader that hangs up early — `| head -1`, `| grep -q`, PowerShell's
//! `Select-Object -First` — is how a pipeline ends, not a failure. Rust makes
//! that awkward twice over: it ignores SIGPIPE at startup so the doomed write
//! comes back as an `io::Error` instead, and `println!` turns that error into a
//! panic. `tty7 capture %1 | head -1` therefore printed a panic and a backtrace
//! note where `cat` would have exited without a word — noise on stderr for a
//! correct invocation, from a CLI whose whole point is being driven by scripts
//! and agents.
//!
//! Two mechanisms, one contract, both in [`out`]:
//!
//! - On Unix the write that finds the reader gone raises the SIGPIPE that Rust
//!   held back, which gives callers the ending they already know from `cat`
//!   (shells report 141).
//! - Windows has no SIGPIPE — the write fails with `ERROR_NO_DATA` instead — so
//!   there the process leaves quietly.
//!
//! The signal is raised here, for stdout, and not left to the kernel for the
//! whole process. This binary also writes to the server's sockets, and one the
//! server has closed raises the same signal: with it at its default, a verb
//! whose server went away under it was killed at its next request, with
//! nothing said on stderr and nothing in `--json`.
//!
//! Which is why every stdout write in this binary goes through [`out`] or
//! [`line`]: the `print!` family has no way to express "the reader left".
//! `eprintln!` is this module's too, for the same reason: see [`complain`].

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

/// Exit code once the reader is gone. Unix only gets here with SIGPIPE blocked
/// — it kills the process, and shells render that as 141 — so this is
/// Windows's answer, and Windows has no signal convention to imitate. Success
/// is the honest report: everything the reader asked for did reach it.
const READER_GONE: i32 = 0;

/// Whether what went out last stopped short of the end of its line, as the
/// output of a command may that `run` streams.
static MID_LINE: AtomicBool = AtomicBool::new(false);

/// End this process the way a hung-up pipe ends `cat`.
pub fn reader_gone() -> ! {
    #[cfg(unix)]
    // SAFETY: neither call touches memory. SIG_DFL is the disposition every
    // other process starts with — Rust's runtime is the thing that changed it —
    // and the process does not outlive the raise, so nothing else sees it.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::raise(libc::SIGPIPE);
    }
    std::process::exit(READER_GONE)
}

/// Takes the place of the standard one in this crate (see `main.rs`), which
/// panics when stderr is a pipe nobody reads any more.
macro_rules! eprintln {
    ($($arg:tt)*) => {
        $crate::stdio::complain(format_args!($($arg)*))
    };
}

/// One line to stderr. When that has no reader left there is nobody to tell,
/// and the exit code still says what it was going to say.
pub fn complain(message: std::fmt::Arguments<'_>) {
    // In one write: another process may be writing to the same terminal.
    let line = format!("{message}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// Whether [`complain`] would not have to wait for somebody to read.
#[cfg(unix)]
pub fn can_complain() -> bool {
    let mut stderr = libc::pollfd {
        fd: libc::STDERR_FILENO,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one structure, which outlives the call. An error counts as ready,
    // since the write then fails at once.
    unsafe { libc::poll(&mut stderr, 1, 0) > 0 }
}

/// Not known there.
#[cfg(not(unix))]
pub fn can_complain() -> bool {
    false
}

/// Write to stdout, leaving quietly if the reader has hung up.
///
/// Exiting from this depth is deliberate — it is what the signal does on Unix,
/// and it keeps every call site a plain statement. A `run` cut short this way
/// leaves its pane behind, same as any other interrupted `run`.
pub fn out(bytes: &[u8]) {
    if let Err(e) = try_out(bytes) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            reader_gone();
        }
        // A stdout that failed for any other reason (full disk, closed fd) is
        // worth saying out loud — the caller is missing output either way, and
        // silence would make it look like there was none.
        eprintln!("tty7: writing to stdout: {e}");
        std::process::exit(1);
    }
}

/// [`out`] for `trace`, which has a child to wait for and a session to end
/// before it can go.
pub fn try_out(bytes: &[u8]) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    // Flush here rather than at exit: `std::process::exit` runs no destructors,
    // and stdout is a LineWriter, so anything not ending in a newline would be
    // dropped on the floor.
    stdout.write_all(bytes)?;
    stdout.flush()?;
    if let Some(last) = bytes.last() {
        MID_LINE.store(*last != b'\n', Ordering::Relaxed);
    }
    Ok(())
}

/// One line and its newline, in a single write, and none of it on the line
/// something else began.
pub fn line(text: &str) {
    let mut buf = String::with_capacity(text.len() + 2);
    if MID_LINE.load(Ordering::Relaxed) {
        buf.push('\n');
    }
    buf.push_str(text);
    buf.push('\n');
    out(buf.as_bytes());
}
