//! Whether a pane's program has left the directory the pane is said to be in.
//!
//! The reader asks the system for the program's directory every so often, and
//! compares it with what the shell reported last. Most of the time the two are
//! the same text. When they are not, they can still be one directory by two
//! names, and only the filesystem can tell. A filesystem can also not answer:
//! a mount whose server is gone keeps whoever asks for good. Asked under the
//! pane's lock, that took the pane's whole state away, and with it every list
//! of the panes, the saving of their screens, a stop and a handoff; asked on
//! the reader, it would still take the pane's output.
//!
//! So a thread of its own asks, one a pane, started when there is something to
//! ask and gone when there is not. If it never comes back, the pane goes on
//! under the directory it last had.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::{PaneState, facts_changed, notify, observed_facts, publish_facts, same_dir_while};
use crate::daemon::fs_calls::ask;
use crate::daemon::protocol::DaemonMsg;

/// What the filesystem is asked: `(known, names, wanted)`, answered with the
/// directory the program is in, when that is another than `known`. `wanted`
/// says whether anybody still waits for the answer.
type Look = dyn Fn(Option<&Path>, &[PathBuf], &dyn Fn() -> bool) -> Option<PathBuf> + Send + Sync;

pub(super) struct CwdCheck {
    state: Weak<Mutex<PaneState>>,
    shutting_down: Arc<AtomicBool>,
    look: Box<Look>,
    asked: Mutex<Asked>,
}

#[derive(Default)]
struct Asked {
    /// What came of the reader's last look, until it is answered. An answer to
    /// anything else is thrown away.
    question: Option<Arc<Question>>,
    /// Whether the thread is there to take it up.
    running: bool,
}

#[derive(PartialEq)]
struct Question {
    known: Option<PathBuf>,
    /// [`PaneState::cwd_reports`] when it was asked.
    reports: u64,
    names: Vec<PathBuf>,
}

impl CwdCheck {
    pub(super) fn new(state: &Arc<Mutex<PaneState>>, shutting_down: &Arc<AtomicBool>) -> Arc<Self> {
        Self::looking_with(state, shutting_down, Box::new(moved_to))
    }

    pub(super) fn looking_with(
        state: &Arc<Mutex<PaneState>>,
        shutting_down: &Arc<AtomicBool>,
        look: Box<Look>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Arc::downgrade(state),
            shutting_down: shutting_down.clone(),
            look,
            asked: Mutex::default(),
        })
    }

    /// Never held while a pane's state is locked, except by those who took the
    /// state first.
    fn asked(&self) -> MutexGuard<'_, Asked> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the names the reader just got for the directory of the pane's
    /// program, the likeliest first, with the pane's state locked. Touches no
    /// filesystem. Says whether [`Self::start`] is to be called, once the
    /// state is unlocked.
    #[must_use]
    pub(super) fn probed(&self, st: &PaneState, names: Vec<PathBuf>) -> bool {
        let mut asked = self.asked();
        // What a pane on another machine runs here is its `ssh`.
        if st.remote.is_some() || names.is_empty() || names.first() == st.cwd.as_ref() {
            asked.question = None;
            return false;
        }
        let question = Question {
            known: st.cwd.clone(),
            reports: st.cwd_reports,
            names,
        };
        // The one being asked already is left to be answered: a slow filesystem
        // would never be done with it if every look of the reader began anew.
        if asked.question.as_deref() != Some(&question) {
            asked.question = Some(Arc::new(question));
        }
        !std::mem::replace(&mut asked.running, true)
    }

    pub(super) fn start(self: &Arc<Self>) {
        let check = self.clone();
        let spawned = std::thread::Builder::new()
            .name("tty7-daemon-pane-cwd".to_string())
            .spawn(move || check.run());
        if let Err(e) = spawned {
            log::warn!("no thread to look at a pane's directory: {e}");
            self.asked().running = false;
        }
    }

    pub(super) fn run(&self) {
        loop {
            let question = {
                let mut asked = self.asked();
                let Some(question) = &asked.question else {
                    asked.running = false;
                    return;
                };
                question.clone()
            };
            let wanted = || self.wanted(&question);
            if wanted()
                && let Some(dir) = (self.look)(question.known.as_deref(), &question.names, &wanted)
            {
                self.apply(&question, dir);
            }
            let mut asked = self.asked();
            if asked.is_at(&question) {
                asked.question = None;
            }
        }
    }

    /// Whether an answer to `question` would still be taken. A handoff is
    /// refused for a call that does not come back, so none is to be made for
    /// nothing, least of all for a pane that is closed.
    fn wanted(&self, question: &Arc<Question>) -> bool {
        !self.shutting_down.load(Ordering::SeqCst)
            && self
                .state
                .upgrade()
                .is_some_and(|state| state.lock().is_ok_and(|st| self.would_take(&st, question)))
    }

    /// An answer takes a while: the shell may have named a directory since,
    /// the same one again included, or the reader have seen the program
    /// somewhere else.
    fn would_take(&self, st: &PaneState, question: &Arc<Question>) -> bool {
        st.alive && st.cwd_reports == question.reports && self.asked().is_at(question)
    }

    fn apply(&self, question: &Arc<Question>, dir: PathBuf) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(mut st) = state.lock() else {
            return;
        };
        if !self.would_take(&st, question) {
            return;
        }
        let before = observed_facts(&st);
        notify(&mut st, DaemonMsg::Cwd(dir.clone()));
        st.cwd = Some(dir);
        let after = observed_facts(&st);
        drop(st);
        if !self.shutting_down.load(Ordering::SeqCst) && facts_changed(&before, &after) {
            publish_facts(&state);
        }
    }
}

impl Asked {
    fn is_at(&self, question: &Arc<Question>) -> bool {
        self.question
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, question))
    }
}

pub(super) fn moved_to(
    known: Option<&Path>,
    names: &[PathBuf],
    wanted: &dyn Fn() -> bool,
) -> Option<PathBuf> {
    let mut there = None;
    for name in names {
        if ask(name, wanted, is_here)? {
            there = Some(name);
            break;
        }
    }
    let dir = there?;
    match known {
        Some(known) if same_dir_while(known, dir, wanted)? => None,
        _ => Some(dir.clone()),
    }
}

/// Whether `name` leads to a directory on this machine's filesystem as the
/// daemon sees it. Linux still names one that was deleted, or that is in a
/// container of the program's.
#[cfg(target_os = "linux")]
fn is_here(name: &Path) -> bool {
    name.is_dir()
}

#[cfg(not(target_os = "linux"))]
fn is_here(_name: &Path) -> bool {
    true
}
