//! Filesystem calls made on behalf of a pane, which may never come back.
//!
//! Where a pane is, and what its program names, can be on a mount whose server
//! has gone, and a thread that asks about it can then be stuck in the kernel
//! for good, past any signal. That costs the daemon one thread. A handoff it
//! would cost everything: `execve` ends every other thread of the process
//! first and waits until they are gone, so with one of them stuck it neither
//! goes ahead nor fails, and the daemon stays there with nobody serving its
//! panes. So these calls are counted while they are out, and a handoff goes
//! ahead only with none out ([`Calls::stop`]).
//!
//! The calls made for others, as for a file tree, are not counted. What a
//! handoff knows of those it learns from the threads ([`crate::daemon::held`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The daemon's own count.
pub(crate) static CALLS: Calls = Calls::new();

pub(crate) struct Calls {
    out: Mutex<Out>,
    changed: Condvar,
}

struct Out {
    /// What each call out now asks about, by the call's number.
    calls: BTreeMap<u64, PathBuf>,
    next: u64,
    /// Set while a handoff needs none to be out: a call waits to begin.
    stopped: bool,
    /// What every call so far asked about, for a test to look a call up.
    #[cfg(all(test, unix))]
    begun: Vec<PathBuf>,
}

impl Calls {
    const fn new() -> Self {
        Self {
            out: Mutex::new(Out {
                calls: BTreeMap::new(),
                next: 0,
                stopped: false,
                #[cfg(all(test, unix))]
                begun: Vec::new(),
            }),
            changed: Condvar::new(),
        }
    }

    fn out(&self) -> MutexGuard<'_, Out> {
        self.out.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a call about `path` until what this returns is dropped. While
    /// calls are stopped it waits, where the end of the process can reach it.
    pub(crate) fn begin(&self, path: &Path) -> Call<'_> {
        let mut out = self
            .changed
            .wait_while(self.out(), |out| out.stopped)
            .unwrap_or_else(PoisonError::into_inner);
        let number = out.next;
        out.next += 1;
        out.calls.insert(number, path.to_path_buf());
        #[cfg(all(test, unix))]
        out.begun.push(path.to_path_buf());
        Call {
            calls: self,
            number,
        }
    }

    /// How many calls about `path` have begun so far.
    #[cfg(all(test, unix))]
    pub(crate) fn begun(&self, path: &Path) -> usize {
        self.out().begun.iter().filter(|p| *p == path).count()
    }

    /// Lets no call begin until what this returns is dropped, and waits up to
    /// `limit` for those out to come back. An error, with calls let through
    /// again, names what the ones still out ask about.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn stop(&self, limit: Duration) -> Result<Stopped<'_>, Vec<PathBuf>> {
        let mut out = self.out();
        out.stopped = true;
        let stopped = Stopped { calls: self };
        let (out, _) = self
            .changed
            .wait_timeout_while(out, limit, |out| !out.calls.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        let stuck: Vec<PathBuf> = out.calls.values().cloned().collect();
        drop(out);
        if stuck.is_empty() {
            Ok(stopped)
        } else {
            Err(stuck)
        }
    }
}

/// One call, out until this is dropped.
pub(crate) struct Call<'a> {
    calls: &'a Calls,
    number: u64,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.calls.out().calls.remove(&self.number);
        self.calls.changed.notify_all();
    }
}

/// No call is out, and none begins, until this is dropped.
pub(crate) struct Stopped<'a> {
    calls: &'a Calls,
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        self.calls.out().stopped = false;
        self.calls.changed.notify_all();
    }
}

/// Asks the filesystem about `path`. `None`, with nothing asked, if nobody
/// wants the answer any more by the time a call may be made.
pub(crate) fn ask<T>(
    path: &Path,
    wanted: &dyn Fn() -> bool,
    call: impl FnOnce(&Path) -> T,
) -> Option<T> {
    let _call = CALLS.begin(path);
    wanted().then(|| call(path))
}

pub(crate) fn is_dir(path: &Path) -> bool {
    let _call = CALLS.begin(path);
    path.is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_stop_waits_for_the_calls_that_are_out() {
        let calls = Arc::new(Calls::new());
        let (began, begun) = std::sync::mpsc::channel();
        let back = Arc::new(AtomicBool::new(false));
        let caller = std::thread::spawn({
            let (calls, back) = (calls.clone(), back.clone());
            move || {
                let _call = calls.begin(Path::new("/slow"));
                began.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                back.store(true, Ordering::SeqCst);
            }
        });
        begun.recv().unwrap();

        let stopped = calls.stop(Duration::from_secs(20)).expect("came back");
        assert!(back.load(Ordering::SeqCst), "did not wait for the call");
        drop(stopped);
        caller.join().unwrap();
    }

    #[test]
    fn a_call_that_does_not_come_back_is_named_and_the_rest_go_on() {
        let calls = Calls::new();
        let stuck = calls.begin(Path::new("/mnt/gone"));
        drop(calls.begin(Path::new("/fine")));

        let why = calls.stop(Duration::from_millis(10)).err();
        assert_eq!(why, Some(vec![PathBuf::from("/mnt/gone")]));

        // Would wait for good if the stop that gave up still held them.
        drop(calls.begin(Path::new("/fine")));
        drop(stuck);
        assert!(calls.stop(Duration::from_millis(10)).is_ok());
    }

    #[test]
    fn no_call_begins_while_they_are_stopped() {
        let calls = Arc::new(Calls::new());
        let stopped = calls.stop(Duration::ZERO).expect("none is out");
        let caller = std::thread::spawn({
            let calls = calls.clone();
            move || drop(calls.begin(Path::new("/later")))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!caller.is_finished(), "a call began while they are stopped");
        drop(stopped);
        caller.join().unwrap();
    }
}
