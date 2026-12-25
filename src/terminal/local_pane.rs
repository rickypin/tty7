//! A pane of this computer's daemon, for the requests about it that go out on
//! connections of their own and name it by its number.
//!
//! A number is only good on the daemon process that gave it out. One that is
//! started afresh counts from the start again, past the panes in its layouts,
//! so the number of a pane in none of them can be given to a session on
//! another server: an SSH tab in the window of another machine is one. A pane's
//! own link cannot end up there. So while it is up, the daemon that takes
//! connections here is the pane's; once it is down, the daemon has to name
//! itself as the process that the link led to, or nothing is asked of it.
//!
//! A daemon that replaces itself in place carries the numbers on under a new
//! name. The SSH panes, which are what the requests are about, end with that.
//! Any other pane gets a new link, and with it the new name.

use std::cell::OnceCell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::remote;
use crate::daemon::transport::Stream;
use crate::ui::i18n::{L10nKey, t};

/// The link of a [`RemoteTerminal`](super::RemoteTerminal), as far as it says
/// which daemon the terminal's pane is on. One for as long as the terminal
/// lives, whatever links it gets.
pub(super) struct PaneLink {
    serial: u64,
    /// The terminal's `exited_flag`, which all of its links share.
    exited: Arc<AtomicBool>,
    current: Mutex<Current>,
}

struct Current {
    /// The `reader_quit` of the link there is now, which has one of its own.
    retired: Arc<AtomicBool>,
    /// The daemon process the link leads to, by the instance it gives. Empty
    /// for a daemon too old to give one.
    daemon: Option<String>,
    /// What the link before this one led to, as far as that was known.
    before: Option<String>,
}

impl PaneLink {
    pub(super) fn new(exited: Arc<AtomicBool>, retired: Arc<AtomicBool>) -> Arc<Self> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self {
            serial: LAST.fetch_add(1, Ordering::Relaxed) + 1,
            exited,
            current: Mutex::new(Current {
                retired,
                daemon: None,
                before: None,
            }),
        })
    }

    /// The terminal has another link, which can lead to another daemon.
    pub(super) fn replaced(&self, retired: Arc<AtomicBool>) {
        let mut current = self.current();
        let before = current.daemon.take().or(current.before.take());
        *current = Current {
            retired,
            daemon: None,
            before,
        };
    }

    fn current(&self) -> MutexGuard<'_, Current> {
        self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_up(&self, link: &Current) -> bool {
        !self.exited.load(Ordering::SeqCst) && !link.retired.load(Ordering::SeqCst)
    }

    /// The link there is, if it is up and nobody knows where it leads.
    fn unknown(&self) -> Option<Arc<AtomicBool>> {
        let current = self.current();
        (self.is_up(&current) && current.daemon.is_none()).then(|| current.retired.clone())
    }

    /// `daemon` has just answered. That is where `link` leads if it is still
    /// the link there is, and up.
    fn leads_to(&self, link: &Arc<AtomicBool>, daemon: &str) {
        let mut current = self.current();
        if Arc::ptr_eq(&current.retired, link) && self.is_up(&current) {
            current.daemon = Some(daemon.to_string());
        }
    }
}

/// Tells a pane from every other one this app has shown, also from one of the
/// same number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PaneKey {
    id: u64,
    link: u64,
}

impl std::fmt::Display for PaneKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.id, self.link)
    }
}

/// See the module. Good for any thread, and for longer than the pane's view.
#[derive(Clone)]
pub(crate) struct LocalPane {
    id: u64,
    link: Arc<PaneLink>,
}

impl PartialEq for LocalPane {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl std::fmt::Debug for LocalPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.key().fmt(f)
    }
}

impl LocalPane {
    pub(super) fn new(id: u64, link: Arc<PaneLink>) -> Self {
        Self { id, link }
    }

    /// One that no window shows any more. Nothing is asked about it.
    pub(crate) fn gone(id: u64) -> Self {
        let yes = Arc::new(AtomicBool::new(true));
        Self::unlinked(id, yes)
    }

    /// One that is there for as long as the test is.
    #[cfg(test)]
    pub(crate) fn for_test(id: u64) -> Self {
        let no = Arc::new(AtomicBool::new(false));
        Self::unlinked(id, no)
    }

    fn unlinked(id: u64, exited: Arc<AtomicBool>) -> Self {
        let link = PaneLink {
            serial: 0,
            current: Mutex::new(Current {
                retired: exited.clone(),
                daemon: None,
                before: None,
            }),
            exited,
        };
        Self::new(id, Arc::new(link))
    }

    /// The daemon it is on has answered that it is `daemon`.
    #[cfg(test)]
    pub(crate) fn leads_to_for_test(&self, daemon: &str) {
        let link = self.link.unknown().expect("a link that nobody knows");
        self.link.leads_to(&link, daemon);
    }

    /// Whether its link is up.
    #[cfg(test)]
    pub(crate) fn has_link(&self) -> bool {
        self.link.is_up(&self.link.current())
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn key(&self) -> PaneKey {
        PaneKey {
            id: self.id,
            link: self.link.serial,
        }
    }

    /// The daemon that gave the number out, if that has ever been found out.
    /// With the number it tells a pane for longer than [`Self::key`] does: a
    /// window can let go of a pane and attach to it again.
    pub(crate) fn daemon(&self) -> Option<String> {
        let current = self.link.current();
        current.daemon.clone().or_else(|| current.before.clone())
    }

    /// Finds out which daemon the links of `panes` lead to, for the ones where
    /// that is not known. It cannot be found out any more once a link is down.
    pub(crate) fn learn(panes: &[LocalPane]) {
        let unknown: Vec<_> = panes
            .iter()
            .filter_map(|pane| Some((&pane.link, pane.link.unknown()?)))
            .collect();
        if unknown.is_empty() {
            return;
        }
        let Some(daemon) = remote::instance_of_local_daemon(ANSWER_WAIT) else {
            return;
        };
        for (pane, link) in unknown {
            pane.leads_to(&link, &daemon);
        }
    }

    /// A connection to the daemon the pane is on, for a request that names the
    /// pane by its number.
    ///
    /// It connects before it looks, so what it finds holds for the connection
    /// that the request goes out on: the daemon was the pane's before it was
    /// made and still is after that. What is left is the moment between the end
    /// of the pane's link and this side noticing, in which another daemon would
    /// have to start and give the number out.
    pub(super) fn connect(
        &self,
        dial: impl FnOnce() -> io::Result<Stream>,
    ) -> anyhow::Result<Stream> {
        Self::learn(std::slice::from_ref(self));
        let stream = remote::connected(dial())?;
        self.is_on(&DaemonNow::ask_within(ANSWER_WAIT))?;
        Ok(stream)
    }

    /// Whether `now` is the daemon the pane is on. For a connection that was
    /// made before `now` was asked, it says where that leads.
    pub(super) fn is_on(&self, now: &DaemonNow) -> Result<(), NotItsDaemon> {
        let known = {
            let current = self.link.current();
            if self.link.is_up(&current) {
                return Ok(());
            }
            current.daemon.clone()
        };
        let Some(known) = known else {
            return Err(NotItsDaemon::Unknown);
        };
        match now.instance() {
            Some(now) if now != known => Err(NotItsDaemon::Another),
            Some(_) if !known.is_empty() => Ok(()),
            _ => Err(NotItsDaemon::Unknown),
        }
    }
}

/// How long the daemon has to say which it is.
const ANSWER_WAIT: Duration = Duration::from_secs(1);

/// Which daemon takes connections here. Asked when the first pane needs it, and
/// not again, however many do.
pub(super) struct DaemonNow {
    wait: Duration,
    instance: OnceCell<Option<String>>,
}

impl DaemonNow {
    /// It has no longer than `wait` to answer, nor than it ever has.
    pub(super) fn ask_within(wait: Duration) -> Self {
        Self {
            wait: wait.min(ANSWER_WAIT),
            instance: OnceCell::new(),
        }
    }

    fn instance(&self) -> Option<&str> {
        let ask = || remote::instance_of_local_daemon(self.wait);
        self.instance.get_or_init(ask).as_deref()
    }
}

/// Why nothing was asked about a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotItsDaemon {
    /// The daemon is another process than the pane's, whose sessions ended
    /// with it.
    Another,
    /// Its link is down, and there is no telling which daemon that led to or
    /// which one is there now.
    Unknown,
}

impl std::fmt::Display for NotItsDaemon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(t(L10nKey::PaneSessionOver))
    }
}

impl std::error::Error for NotItsDaemon {}

/// Whether `err` is a request that was not made, since the daemon is not known
/// to be the one its pane is on.
pub(crate) fn pane_session_over(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.is::<NotItsDaemon>())
}
