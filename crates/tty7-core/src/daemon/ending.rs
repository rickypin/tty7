//! How the daemon ends: it stops, or (on unix) it hands itself to a new
//! image. One of them, once.
//!
//! Both tear something down on the way. A stop writes every pane's screen down
//! and hangs every pane up; a handoff closes the panes that cannot cross and
//! then replaces the program. Run side by side they leave a new image adopting
//! panes the stop has already hung up, or a stop that the `exec` erased
//! halfway through. Whichever starts first owns the end. A handoff asked for
//! during a stop is refused, and a stop asked for during a handoff is turned
//! away — except SIGTERM's, which waits for the handoff to be over
//! ([`claim_stop_for_sigterm`]), and which the handoff in turn gives way to
//! (`daemon::handoff::take_over`).

#[cfg(unix)]
use std::sync::Condvar;
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(unix)]
use std::time::Instant;

enum Ending {
    /// Serving.
    None,
    /// A handoff is under way.
    #[cfg(unix)]
    HandingOff,
    /// Stopping. The daemon will not serve again.
    Stopping,
}

static ENDING: Mutex<Ending> = Mutex::new(Ending::None);

/// Woken when a handoff is over, for the stop that waits it out.
#[cfg(unix)]
static HANDOFF_OVER: Condvar = Condvar::new();

fn ending() -> MutexGuard<'static, Ending> {
    ENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What asking to stop got.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The stop is the caller's to carry out ([`carry_out`]).
    Ours,
    /// Someone else is already stopping the daemon.
    Stopping,
    /// A handoff is under way.
    #[cfg(unix)]
    HandingOff,
}

/// Ask to stop. Only [`Claim::Ours`] may go on to stop anything.
pub(crate) fn claim_stop() -> Claim {
    let mut ending = ending();
    match *ending {
        Ending::None => {
            *ending = Ending::Stopping;
            Claim::Ours
        }
        Ending::Stopping => Claim::Stopping,
        #[cfg(unix)]
        Ending::HandingOff => Claim::HandingOff,
    }
}

/// [`claim_stop`] for a SIGTERM, which is not turned away by a handoff: it
/// waits, until `deadline`, for the handoff to be over. A handoff that
/// happens takes this thread with it; one that does not leaves the daemon
/// serving, and then the stop is this one's. [`Claim::HandingOff`] only if
/// the handoff is still under way at `deadline`.
#[cfg(unix)]
pub(crate) fn claim_stop_for_sigterm(deadline: Instant) -> Claim {
    let mut ending = ending();
    loop {
        match *ending {
            Ending::None => {
                *ending = Ending::Stopping;
                return Claim::Ours;
            }
            Ending::Stopping => return Claim::Stopping,
            Ending::HandingOff => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Claim::HandingOff;
                };
                #[cfg(test)]
                PARKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                ending = HANDOFF_OVER
                    .wait_timeout(ending, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
    }
}

/// Carry out a stop that [`claim_stop`] made the caller's. A stop ends the
/// process; one that comes back, or panics, has not, and the daemon is left
/// stopping for good, turning every other stop and every handoff away. So
/// the caller must end the process itself once this returns.
pub(crate) fn carry_out(stop: impl FnOnce()) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(stop));
    log::error!(
        "the stop {} without ending the daemon",
        if outcome.is_err() {
            "panicked"
        } else {
            "returned"
        }
    );
}

/// A handoff in progress on this thread. Dropping it, which is what a handoff
/// that did not happen does, makes the daemon a serving one again. It stays
/// on the thread that began it, whose signal mask it puts back.
#[cfg(unix)]
pub(crate) struct Handoff {
    mask: libc::sigset_t,
    _this_thread: std::marker::PhantomData<*const ()>,
}

/// Start a handoff on this thread, which keeps SIGTERM blocked until the
/// returned [`Handoff`] is dropped.
///
/// Blocked, because the `exec` would otherwise let SIGTERM through with its
/// default action. The new image starts with the mask of the thread that
/// called `exec` and with every caught signal back at its default, and until
/// it has caught SIGTERM again (`daemon::sigterm::catch`, which unblocks it),
/// a SIGTERM would kill it and every pane it carries. Blocked, one that
/// arrives once this thread is the last one waits for the new image.
///
/// One that arrives before that is caught by another thread, and its stop
/// waits for the handoff to be over ([`claim_stop_for_sigterm`]). The
/// handoff looks for one just before the `exec` and gives way to it
/// (`daemon::handoff::take_over`): the stop then has a daemon that is
/// serving again to stop. What that look cannot see is lost with the
/// `exec`: a handler that has not written by then, or a SIGTERM in the
/// moments after it.
///
/// A SIGTERM sent to this thread itself, rather than to the process, stays
/// pending here: caught once a handoff that did not happen is over, or
/// handed to the new image, which catches it if it is a build that does.
#[cfg(unix)]
pub(crate) fn begin_handoff() -> Result<Handoff, &'static str> {
    let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
    let blocked = unsafe {
        let mut term: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut term);
        libc::sigaddset(&mut term, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &term, &mut mask)
    };
    if blocked != 0 {
        return Err("SIGTERM could not be held off across the exec");
    }
    let refused = {
        let mut ending = ending();
        match *ending {
            Ending::None => {
                *ending = Ending::HandingOff;
                None
            }
            Ending::Stopping => Some("the daemon is stopping"),
            Ending::HandingOff => Some("another handoff is under way"),
        }
    };
    if let Some(why) = refused {
        restore_mask(&mask);
        return Err(why);
    }
    Ok(Handoff {
        mask,
        _this_thread: std::marker::PhantomData,
    })
}

#[cfg(unix)]
fn restore_mask(mask: &libc::sigset_t) {
    let restored = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) };
    if restored != 0 {
        log::error!(
            "could not unblock SIGTERM after a handoff that did not happen: {}",
            std::io::Error::from_raw_os_error(restored)
        );
    }
}

#[cfg(unix)]
impl Drop for Handoff {
    fn drop(&mut self) {
        // Before the handoff is over: a SIGTERM sent to this thread itself
        // waited here, and comes out now, to be caught like any other while
        // no second handoff can have begun and taken it for its own.
        restore_mask(&self.mask);
        *ending() = Ending::None;
        HANDOFF_OVER.notify_all();
    }
}

/// How many times a SIGTERM's stop has gone to wait for a handoff to be over:
/// for a test to know the waiter is parked there, and what it left behind.
#[cfg(all(test, unix))]
pub(crate) static PARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(test, unix))]
pub(crate) fn is_stopping() -> bool {
    matches!(*ending(), Ending::Stopping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_that_panics_comes_back_for_the_caller_to_end_the_process() {
        carry_out(|| panic!("the stop failed halfway"));
    }
}
