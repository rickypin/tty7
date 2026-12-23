//! How the daemon hears SIGTERM.
//!
//! SIGTERM is the polite stop: the daemon writes down every pane's screen and
//! the machine tree, hangs up its panes and exits 0. Whichever thread the
//! kernel hands the signal to, that has to be what happens.
//!
//! It is caught, not blocked and waited for. It used to be blocked in every
//! thread and taken with `sigwait` in one, and a blocked signal is part of the
//! signal mask, which is inherited: by a thread from the thread that starts
//! it, and by a child, across `exec`, from the thread that forks it. So every
//! shell the daemon started had SIGTERM blocked, and so did everything those
//! shells ran, where `kill` and `timeout` then did nothing; and a thread started
//! before the block took SIGTERM's default action, which killed the daemon
//! with nothing written down. A handler belongs to the process, not a thread,
//! and `exec` resets it to the default for the new program, so neither can
//! happen.
//!
//! The handler does one thing that is safe in a signal handler: it writes a
//! byte to a socket. A thread waiting on the other end, started with the
//! handler, does the stopping, once the daemon has said how ([`serve`]).
//! Until then a SIGTERM waits for it, for a while ([`STARTUP_GRACE`]), and
//! after that ends the daemon the default way.
//!
//! The stop and a handoff exclude each other (`daemon::ending`). A SIGTERM
//! that arrives during a handoff waits for it to be over, and the handoff
//! gives way to it: it looks for one just before its `exec` ([`waiting`]),
//! and if there is one, it does not happen and the daemon stops. Its wake-up
//! is left in the socket until a stop is claimed, which is where the handoff
//! looks; or, if the handoff outlasts the grace, until the process is gone.

use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::daemon::ending;

/// How long a SIGTERM waits for the daemon to be ready to stop cleanly: a
/// daemon that is still starting has not said how to stop yet ([`serve`]).
/// Starting takes well under a second, adopting a handoff included. One that
/// is stuck must still be stoppable, so past this it ends the default way,
/// with nothing written down. Counted from when the waiter takes the SIGTERM;
/// what it logs on the way out is not counted, and a logger stuck on its file
/// lock holds it up like everything else.
const STARTUP_GRACE: Duration = Duration::from_secs(10);

type Stop = Box<dyn FnOnce() + Send>;

/// How to stop, once [`serve`] has said, and the waiter's wake-up for it.
static STOP: (Mutex<Option<Stop>>, Condvar) = (Mutex::new(None), Condvar::new());

/// The waiter's end of the handler's socket, for [`waiting`].
static READ_END: OnceLock<Arc<UnixStream>> = OnceLock::new();

/// Set once nobody reads the handler's socket any more ([`give_up`]): from
/// then on SIGTERM has its default action, and a handler that was already
/// running when that changed ends the process itself.
static GAVE_UP: AtomicBool = AtomicBool::new(false);

/// Catch SIGTERM from here on, and unblock it in this thread.
///
/// At daemon entry, first: every thread and child the daemon starts takes its
/// signal mask from the thread that starts it. A launcher can hand the daemon
/// SIGTERM blocked — a pane of an older build does — and so does a handoff,
/// deliberately (`ending::begin_handoff`). Then a SIGTERM may already be
/// pending, and the block comes off only after the handler is in, so it is
/// caught rather than fatal. No other signal's block is touched: what the
/// launcher blocked for its own reasons stays blocked for everything below it.
pub(crate) fn catch() {
    catch_with(spawn_waiter, STARTUP_GRACE);
}

type Spawn = fn(std::thread::Builder, Arc<UnixStream>, Duration) -> std::io::Result<()>;

fn spawn_waiter(
    builder: std::thread::Builder,
    read: Arc<UnixStream>,
    grace: Duration,
) -> std::io::Result<()> {
    builder.spawn(move || wait(&read, grace)).map(drop)
}

fn catch_with(spawn: Spawn, grace: Duration) {
    // Held off in this thread, the only one at daemon entry, while the handler
    // goes in: signal-hook installs the kernel's handler before it publishes
    // the action that handler runs, and a SIGTERM in between finds no action,
    // falls back to a default that a handler cannot carry out, and is lost.
    // Blocked, it waits.
    set_blocked(libc::SIG_BLOCK);
    match install() {
        Ok(read) => {
            let read = Arc::new(read);
            let _ = READ_END.set(read.clone());
            let builder = std::thread::Builder::new().name("tty7-daemon-sigterm".to_string());
            if let Err(e) = spawn(builder, read.clone(), grace) {
                log::warn!(
                    "could not start the SIGTERM thread ({e}); SIGTERM will stop the daemon \
                     without writing anything down"
                );
                give_up(&read);
            }
        }
        Err(e) => {
            log::warn!(
                "could not catch SIGTERM ({e}); it will stop the daemon without writing anything down"
            );
            // Not left as the launcher had it: an ignored SIGTERM stays
            // ignored across `exec`, and this daemon must still be stoppable.
            restore_default();
        }
    }
    set_blocked(libc::SIG_UNBLOCK);
}

fn install() -> std::io::Result<UnixStream> {
    let (read, write) = UnixStream::pair()?;
    // A full buffer means a wake-up is already waiting; the handler must not
    // stall on it.
    write.set_nonblocking(true)?;
    let write = OwnedFd::from(write);
    let daemon = unsafe { libc::getpid() };
    let action = move || {
        // A child forked from the daemon runs this handler too, between the
        // fork and its `exec`, and it holds a copy of `write`. A SIGTERM meant
        // for the child must stop the child, not the daemon.
        if unsafe { libc::getpid() } != daemon {
            let _ = signal_hook::low_level::emulate_default_handler(libc::SIGTERM);
            return;
        }
        let byte = 1u8;
        loop {
            if unsafe { libc::write(write.as_raw_fd(), (&raw const byte).cast(), 1) } == 1 {
                break;
            }
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::Interrupted => continue,
                // Full: the wake-ups already in it will do.
                std::io::ErrorKind::WouldBlock => break,
                // Nobody can be told. Rather stopped without writing anything
                // down than not stopped.
                _ => {
                    let _ = signal_hook::low_level::emulate_default_handler(libc::SIGTERM);
                    return;
                }
            }
        }
        // Written after the waiter gave up, and after it took what was there
        // (`give_up` sets this first): nobody will read it.
        if GAVE_UP.load(Ordering::SeqCst) {
            let _ = signal_hook::low_level::emulate_default_handler(libc::SIGTERM);
        }
    };
    // SAFETY: the action only calls `getpid`, `write` and
    // `emulate_default_handler`, all async-signal-safe, and loads an atomic;
    // it reads `errno` and allocates nothing.
    unsafe { signal_hook::low_level::register(libc::SIGTERM, action) }?;
    Ok(read)
}

/// Say how to stop on SIGTERM, once the daemon has something to write down.
/// A SIGTERM that came before this is acted on now.
pub(crate) fn serve(stop: impl FnOnce() + Send + 'static) {
    let (slot, ready) = &STOP;
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(stop));
    ready.notify_all();
}

/// Whether a SIGTERM has been caught that no stop has taken yet. For a
/// handoff, which gives way to it: the wake-up is in a socket that the
/// `exec` would close, and the SIGTERM with it. An error when it cannot be
/// told, which a handoff takes as a reason not to go ahead: one that does
/// not happen costs a retry, a SIGTERM the `exec` takes costs the stop.
///
/// Only a wake-up already written counts. A handler running on another
/// thread that has not written yet is not seen, and neither is a SIGTERM
/// that comes after this looks. Nor is one once the waiter has given up
/// (`give_up`): from then on SIGTERM has its default action, and a handoff
/// that goes ahead can take the waiter, and a wake-up it has not read yet,
/// with it.
pub(crate) fn waiting() -> std::io::Result<bool> {
    let Some(read) = READ_END.get() else {
        return Ok(false);
    };
    // SIGTERM has its default action again: one that comes now ends the
    // process, and what is left in the socket is nobody's.
    if GAVE_UP.load(Ordering::SeqCst) {
        return Ok(false);
    }
    readable_within(read, 0)
}

/// The waiter: turns a byte from the handler into a stop.
fn wait(read: &UnixStream, grace: Duration) {
    // This thread started with whatever mask `catch` had at the time, which
    // blocks SIGTERM. Whatever the stop starts must not inherit that.
    set_blocked(libc::SIG_UNBLOCK);
    loop {
        match readable_within(read, -1) {
            Ok(true) => {}
            Ok(false) => continue,
            // Short of resources for a moment: macOS's `poll` can say so
            // even for one descriptor. Asking again loses nothing; giving up
            // would turn every later SIGTERM into the default action.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::ENOMEM)) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => {
                log::error!("lost the SIGTERM socket: {e}");
                break;
            }
        }
        let deadline = Instant::now() + grace;
        // The wake-up is taken only once a stop is claimed: during a
        // handoff it has to stay where the handoff looks for it.
        match ending::claim_stop_for_sigterm(deadline) {
            ending::Claim::Ours => {
                drain(read);
                log::info!("daemon shutting down on SIGTERM");
                stop_by(deadline, grace);
            }
            ending::Claim::Stopping => drain(read),
            ending::Claim::HandingOff => {
                // Left in the socket: a handoff that gets as far as its last
                // look finds it and does not `exec`, which would take this
                // thread, and the SIGTERM, with it.
                log::warn!(
                    "SIGTERM during a handoff that is still under way after {grace:?}; ending \
                     the daemon without writing anything down"
                );
                die_by_sigterm();
            }
        }
    }
    // Nobody is listening for the handler's byte any more.
    give_up(read);
}

/// Whether the handler has written to `read`, waiting up to `timeout_ms`
/// (`-1`: for as long as it takes) without taking anything. An error if the
/// socket broke: the handler holds the other end for as long as the process
/// lives, so that is nothing anyone expects.
fn readable_within(read: &UnixStream, timeout_ms: libc::c_int) -> std::io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: read.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        match unsafe { libc::poll(&mut poll, 1, timeout_ms) } {
            0 => return Ok(false),
            n if n > 0 => {
                if poll.revents & libc::POLLIN != 0 {
                    return Ok(true);
                }
                return Err(std::io::Error::other(format!(
                    "poll reported {:#x}",
                    poll.revents
                )));
            }
            _ => {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// Take every wake-up waiting in `read`: however many SIGTERMs, one stop.
fn drain(read: &UnixStream) {
    let mut bytes = [0u8; 64];
    loop {
        let got = unsafe {
            libc::recv(
                read.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if got > 0 {
            continue;
        }
        if got < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return;
    }
}

/// Carry out the stop [`serve`] gave, waiting until `deadline` for it; end
/// the daemon the default way if there is none by then, or if it comes back.
fn stop_by(deadline: Instant, grace: Duration) -> ! {
    let (slot, ready) = &STOP;
    let mut stop = slot.lock().unwrap_or_else(PoisonError::into_inner);
    while stop.is_none() {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        stop = ready
            .wait_timeout(stop, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    match stop.take() {
        Some(stop_now) => {
            drop(stop);
            ending::carry_out(stop_now);
        }
        None => log::warn!(
            "SIGTERM before the daemon could stop cleanly, and it still could not after \
             {grace:?}; ending it without writing anything down"
        ),
    }
    die_by_sigterm()
}

/// No waiter: SIGTERM goes back to its default action, and a wake-up the
/// handler already wrote is turned back into a SIGTERM on this thread: one
/// that arrives at once, or when the block comes off where SIGTERM is
/// blocked.
fn give_up(read: &UnixStream) {
    // First: a handler that writes after the socket is emptied below must see
    // it, and end the process itself.
    GAVE_UP.store(true, Ordering::SeqCst);
    restore_default();
    let mut byte = 0u8;
    loop {
        let got = unsafe {
            libc::recv(
                read.as_raw_fd(),
                (&raw mut byte).cast(),
                1,
                libc::MSG_DONTWAIT,
            )
        };
        if got == 1 {
            unsafe { libc::raise(libc::SIGTERM) };
        } else if got < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        }
        break;
    }
}

/// What a test looks at just before the process ends: it cannot afterwards.
#[cfg(test)]
static BEFORE_DYING: OnceLock<fn()> = OnceLock::new();

/// End the process the way an uncaught SIGTERM does.
fn die_by_sigterm() -> ! {
    #[cfg(test)]
    if let Some(look) = BEFORE_DYING.get() {
        look();
    }
    log::logger().flush();
    restore_default();
    set_blocked(libc::SIG_UNBLOCK);
    unsafe {
        libc::raise(libc::SIGTERM);
        libc::_exit(128 + libc::SIGTERM)
    }
}

fn restore_default() {
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_DFL) };
}

fn set_blocked(how: libc::c_int) {
    let failed = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(how, &set, std::ptr::null_mut())
    };
    if failed != 0 {
        log::error!(
            "could not {} SIGTERM: {}",
            if how == libc::SIG_BLOCK {
                "block"
            } else {
                "unblock"
            },
            std::io::Error::from_raw_os_error(failed)
        );
    }
}

/// Each scenario changes what its whole process does with SIGTERM, and most
/// end that process, so each runs in a process of its own: this test binary
/// again, running only [`tests::scenario`] with the scenario named in the
/// environment. The same under `cargo test`, which runs every test in one
/// process, as under nextest.
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::sync::atomic::{AtomicBool, Ordering};

    const SCENARIO: &str = "TTY7_SIGTERM_SCENARIO";
    /// What a scenario exits with when its daemon stopped the way it should.
    const STOPPED: i32 = 42;
    /// ... and when it stopped when it should not have.
    const STOPPED_WRONGLY: i32 = 43;
    /// A scenario that came back: nothing ended it.
    const SURVIVED: i32 = 44;

    fn run(name: &str) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::sigterm::tests::scenario",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SCENARIO, name)
            .output()
            .expect("run the scenario")
    }

    fn assert_exits(name: &str, code: i32) {
        let out = run(name);
        assert_eq!(
            (out.status.code(), out.status.signal()),
            (Some(code), None),
            "{name}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The scenario ended by SIGTERM, having printed `marker` first: the
    /// signal was caught, and what ended the process came after.
    fn assert_killed_by_sigterm_after(name: &str, marker: &str) {
        let out = run(name);
        let printed = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGTERM),
            "{name}: {:?}: {printed}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            printed.contains(marker),
            "{name}: died by SIGTERM without {marker:?} first: {printed}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Runs the scenario named in the environment; with none, nothing.
    #[test]
    fn scenario() {
        let Ok(name) = std::env::var(SCENARIO) else {
            return;
        };
        match name.as_str() {
            "pending" => pending(),
            "ignored" => ignored(),
            "child" => child(),
            "early" => early(),
            "stuck" => stuck(),
            "returning" => returning(),
            "panicking" => panicking(),
            "no_waiter" => no_waiter(),
            "handoff" => handoff(),
            "gives_way" => gives_way(),
            "stuck_handoff" => stuck_handoff(),
            "to_the_handoff_thread" => to_the_handoff_thread(),
            "stopping" => stopping(),
            other => panic!("no scenario {other}"),
        }
        std::process::exit(SURVIVED);
    }

    fn blocked(signal: libc::c_int) -> bool {
        unsafe {
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask);
            libc::sigismember(&mask, signal) == 1
        }
    }

    fn pending_here(signal: libc::c_int) -> bool {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigpending(&mut set);
            libc::sigismember(&set, signal) == 1
        }
    }

    fn block(signals: &[libc::c_int]) {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for &signal in signals {
                libc::sigaddset(&mut set, signal);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
    }

    fn sigterm_to_the_process() {
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    }

    fn linger() {
        std::thread::sleep(Duration::from_secs(10));
    }

    /// Wait up to five seconds for `what`, failing with `why` if it never is.
    fn eventually(what: impl Fn() -> bool, why: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !what() {
            assert!(Instant::now() < deadline, "{why}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Where a scenario keeps the waiter it has not started yet.
    static HELD: Mutex<Option<(Arc<UnixStream>, Duration)>> = Mutex::new(None);

    /// A spawner that keeps the waiter for later, so that the scenario can
    /// look at what the handler wrote before anyone reads it.
    fn hold_waiter(
        _: std::thread::Builder,
        read: Arc<UnixStream>,
        grace: Duration,
    ) -> std::io::Result<()> {
        *HELD.lock().unwrap() = Some((read, grace));
        Ok(())
    }

    fn held_read_end() -> Arc<UnixStream> {
        HELD.lock().unwrap().as_ref().unwrap().0.clone()
    }

    fn start_held_waiter() {
        let (read, grace) = HELD.lock().unwrap().take().unwrap();
        std::thread::spawn(move || wait(&read, grace));
    }

    /// Whether a wake-up is waiting, without taking it; waiting up to
    /// `within` for one.
    fn woken(read: &UnixStream, within: Duration) -> bool {
        let mut poll = libc::pollfd {
            fd: read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ready = unsafe { libc::poll(&mut poll, 1, within.as_millis() as libc::c_int) };
            if ready >= 0 {
                return ready == 1 && poll.revents & libc::POLLIN != 0;
            }
            let e = std::io::Error::last_os_error();
            assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "poll: {e}");
        }
    }

    /// A stop that exits with `code`, if it runs with SIGTERM unblocked:
    /// whatever a stop starts inherits its mask.
    fn stop_with(code: i32) {
        serve(move || {
            std::process::exit(if blocked(libc::SIGTERM) {
                STOPPED_WRONGLY
            } else {
                code
            })
        });
    }

    // A launcher that blocked SIGTERM and SIGUSR2, and a SIGTERM that arrived
    // while it was blocked: what a handoff, or a pane of an older build, hands
    // the daemon.
    fn pending() {
        block(&[libc::SIGTERM, libc::SIGUSR2]);
        unsafe { libc::raise(libc::SIGTERM) };
        catch_with(hold_waiter, STARTUP_GRACE);
        assert!(!blocked(libc::SIGTERM), "catching SIGTERM unblocks it");
        assert!(
            blocked(libc::SIGUSR2),
            "and nothing else: the launcher's other blocks are its own"
        );
        // Delivered to this thread as the block came off, so it is there.
        assert!(
            woken(&held_read_end(), Duration::ZERO),
            "the pending SIGTERM is caught, not lost"
        );
        start_held_waiter();
        stop_with(STOPPED);
        linger();
    }

    #[test]
    fn a_sigterm_pending_at_entry_is_caught_and_only_sigterm_is_unblocked() {
        assert_exits("pending", STOPPED);
    }

    // An ignored SIGTERM survives `exec`; a launcher can hand one over.
    fn ignored() {
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        catch();
        stop_with(STOPPED);
        sigterm_to_the_process();
        linger();
    }

    #[test]
    fn a_sigterm_the_launcher_ignored_is_caught_anyway() {
        assert_exits("ignored", STOPPED);
    }

    // A child between its fork and its exec runs the daemon's handler. It
    // must die the way SIGTERM kills, and the daemon must not hear it.
    fn child() {
        catch_with(hold_waiter, STARTUP_GRACE);
        let read = held_read_end();
        let status = unsafe {
            std::process::Command::new("true")
                .pre_exec(|| {
                    libc::raise(libc::SIGTERM);
                    Ok(())
                })
                .status()
                .expect("start a child")
        };
        assert_eq!(
            status.signal(),
            Some(libc::SIGTERM),
            "a SIGTERM in a fresh child stops the child: {status:?}"
        );
        // The child is gone, so anything it was going to write is written.
        assert!(
            !woken(&read, Duration::ZERO),
            "a SIGTERM in a fresh child must not stop the daemon"
        );
        sigterm_to_the_process();
        assert!(
            woken(&read, Duration::from_secs(5)),
            "one sent to the daemon reaches it"
        );
        start_held_waiter();
        stop_with(STOPPED);
        linger();
    }

    #[test]
    fn a_sigterm_in_a_fresh_child_stops_the_child_not_the_daemon() {
        assert_exits("child", STOPPED);
    }

    // SIGTERM while the daemon is still starting: it waits for the stop.
    fn early() {
        catch();
        sigterm_to_the_process();
        eventually(ending::is_stopping, "the waiter never took the SIGTERM");
        stop_with(STOPPED);
        linger();
    }

    #[test]
    fn a_sigterm_during_startup_waits_for_the_daemon_to_say_how_to_stop() {
        assert_exits("early", STOPPED);
    }

    /// The grace the `stuck` scenarios give.
    const SHORT_GRACE: Duration = Duration::from_millis(300);

    /// When a `stuck` scenario sent its SIGTERM.
    static SENT: OnceLock<Instant> = OnceLock::new();

    /// Sends the SIGTERM, and has the process say, as it ends, whether the
    /// grace was waited out and whether a wake-up is still in the socket.
    fn sigterm_and_report_the_end() {
        let _ = BEFORE_DYING.set(|| {
            let waited = SENT.get().is_some_and(|sent| sent.elapsed() >= SHORT_GRACE);
            let kept = match waiting() {
                Ok(kept) => kept.to_string(),
                Err(e) => format!("unknown({e})"),
            };
            println!("DYING after_grace={waited} kept={kept}");
        });
        let _ = SENT.set(Instant::now());
        sigterm_to_the_process();
    }

    // ... but not forever: a daemon stuck starting must still be stoppable.
    fn stuck() {
        catch_with(spawn_waiter, SHORT_GRACE);
        sigterm_and_report_the_end();
        linger();
    }

    #[test]
    fn a_sigterm_during_a_startup_that_never_finishes_ends_the_daemon() {
        assert_killed_by_sigterm_after("stuck", "DYING after_grace=true");
    }

    fn returning() {
        catch();
        serve(|| println!("STOP_RAN"));
        sigterm_to_the_process();
        linger();
    }

    #[test]
    fn a_stop_that_comes_back_still_ends_the_daemon() {
        assert_killed_by_sigterm_after("returning", "STOP_RAN");
    }

    fn panicking() {
        catch();
        serve(|| {
            println!("STOP_RAN");
            panic!("the stop failed halfway")
        });
        sigterm_to_the_process();
        linger();
    }

    #[test]
    fn a_stop_that_panics_still_ends_the_daemon() {
        assert_killed_by_sigterm_after("panicking", "STOP_RAN");
    }

    // No thread to act on SIGTERM, and a SIGTERM already caught before that
    // was known: SIGTERM must stop the daemon some other way, that one
    // included.
    fn no_waiter() {
        fn caught_then_failed(
            _: std::thread::Builder,
            read: Arc<UnixStream>,
            _: Duration,
        ) -> std::io::Result<()> {
            // This thread has SIGTERM blocked; the harness's main thread
            // takes it, and the handler writes the wake-up.
            sigterm_to_the_process();
            assert!(woken(&read, Duration::from_secs(5)), "the handler ran");
            println!("CAUGHT");
            Err(std::io::Error::other("no threads to be had"))
        }
        catch_with(caught_then_failed, STARTUP_GRACE);
        linger();
    }

    #[test]
    fn without_a_thread_to_act_on_it_sigterm_falls_back_to_its_default() {
        assert_killed_by_sigterm_after("no_waiter", "CAUGHT");
    }

    static OVER: AtomicBool = AtomicBool::new(false);

    /// A stop that is right only once the handoff is [`OVER`].
    fn stop_once_over() {
        serve(|| {
            std::process::exit(if OVER.load(Ordering::SeqCst) {
                STOPPED
            } else {
                STOPPED_WRONGLY
            })
        });
    }

    fn read_end() -> Arc<UnixStream> {
        READ_END.get().expect("SIGTERM is caught").clone()
    }

    /// Long enough that a scenario's `linger` ends first: a waiter that has
    /// to wait out its grace has missed what should have woken it.
    const PATIENT: Duration = Duration::from_secs(60);

    // A SIGTERM during a handoff waits for it to be over, its wake-up left
    // where the handoff looks for it, and stops a daemon the handoff left
    // serving.
    fn handoff() {
        catch_with(spawn_waiter, PATIENT);
        stop_once_over();
        let handoff = ending::begin_handoff().expect("a serving daemon can hand off");
        assert!(
            blocked(libc::SIGTERM),
            "a handoff holds SIGTERM off in its thread"
        );
        assert_eq!(
            ending::claim_stop(),
            ending::Claim::HandingOff,
            "a shutdown request is turned away during a handoff"
        );
        // Blocked here, so another thread takes it.
        sigterm_to_the_process();
        assert!(
            woken(&read_end(), Duration::from_secs(5)),
            "the handler ran"
        );
        eventually(
            || ending::PARKED.load(Ordering::SeqCst) > 0,
            "the waiter never went to wait for the handoff",
        );
        assert!(
            waiting().expect("look for the wake-up"),
            "the wake-up stays put during a handoff, for the handoff to find"
        );
        // The exec did not happen.
        OVER.store(true, Ordering::SeqCst);
        drop(handoff);
        linger();
    }

    #[test]
    fn a_sigterm_during_a_handoff_waits_for_it_and_stops_a_daemon_it_left_serving() {
        assert_exits("handoff", STOPPED);
    }

    // The handoff looks for a SIGTERM at the last moment before its `exec`,
    // and gives way to one: the `exec` would close the socket with the
    // wake-up in it.
    fn gives_way() {
        catch_with(spawn_waiter, PATIENT);
        stop_once_over();
        let handoff = ending::begin_handoff().expect("a serving daemon can hand off");
        sigterm_to_the_process();
        assert!(
            woken(&read_end(), Duration::from_secs(5)),
            "the handler ran"
        );
        // Had the exec happened, this process would be a shell, refusing
        // `--daemon` with a status of its own.
        let staged = crate::daemon::handoff::stage(&[]).expect("stage a handoff of no panes");
        let failed =
            crate::daemon::handoff::take_over(std::path::Path::new("/bin/sh"), staged, 1, None);
        assert!(
            failed
                .to_string()
                .starts_with("a SIGTERM came first; the daemon stops"),
            "the handoff gives way to the SIGTERM: {failed}"
        );
        OVER.store(true, Ordering::SeqCst);
        drop(handoff);
        linger();
    }

    #[test]
    fn a_handoff_gives_way_to_a_sigterm_caught_before_its_exec() {
        assert_exits("gives_way", STOPPED);
    }

    // ... and a handoff that never ends must not leave the daemon
    // unstoppable.
    // The wake-up stays in the socket to the end: a handoff that is only
    // slow, not stuck, must still find it at its last look, and not `exec`
    // while the process is on its way out.
    fn stuck_handoff() {
        catch_with(spawn_waiter, SHORT_GRACE);
        stop_once_over();
        let _handoff = ending::begin_handoff().expect("a serving daemon can hand off");
        sigterm_and_report_the_end();
        linger();
    }

    #[test]
    fn a_sigterm_during_a_handoff_that_never_ends_ends_the_daemon() {
        assert_killed_by_sigterm_after("stuck_handoff", "DYING after_grace=true kept=true");
    }

    // A SIGTERM sent to the thread doing the handoff waits on it, and is
    // caught once a handoff that did not happen is over.
    fn to_the_handoff_thread() {
        catch_with(spawn_waiter, PATIENT);
        stop_once_over();
        let handoff = ending::begin_handoff().expect("a serving daemon can hand off");
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(pending_here(libc::SIGTERM), "held off on this thread");
        assert!(
            !waiting().expect("look for the wake-up"),
            "and not caught yet"
        );
        OVER.store(true, Ordering::SeqCst);
        drop(handoff);
        linger();
    }

    #[test]
    fn a_sigterm_to_the_handoff_thread_is_caught_once_the_handoff_is_over() {
        assert_exits("to_the_handoff_thread", STOPPED);
    }

    fn stopping() {
        catch();
        serve(|| {
            let refused = ending::begin_handoff().is_err();
            std::process::exit(if refused { STOPPED } else { STOPPED_WRONGLY })
        });
        sigterm_to_the_process();
        linger();
    }

    #[test]
    fn a_stopping_daemon_refuses_to_hand_off() {
        assert_exits("stopping", STOPPED);
    }
}
