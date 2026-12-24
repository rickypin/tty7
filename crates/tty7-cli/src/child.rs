//! The program that `tty7 trace` wraps: waiting for it to end, and what
//! becomes of a signal that comes meanwhile.
//!
//! Whoever wants the work to stop tells `trace`, which is what they started.
//! With the default action that would end the wrapper and nothing else: the
//! session would be shown as running for good, and the caller would never hear
//! how the child ended. So the signals that ask a program to stop are caught,
//! from just before the child is started:
//!
//! - One that a process sent is passed on to the child. One that the terminal
//!   sent, for Ctrl-C, went to the child as well, and is not.
//! - `trace` goes on waiting, for as long as the child takes.
//! - A further one, a second or more after the first, says that the child does
//!   not stop. If it has not ended a second after that, `trace` ends without it.
//! - Once the child has ended, `trace` has five seconds for what is left to do,
//!   whatever the server does, and a further signal ends that too.
//!
//! One that was ignored when `trace` was started, as `nohup` has it, stays
//! ignored. Nothing is ever blocked, since a child would inherit that; what is
//! caught has its default action again in the child.
//!
//! Windows has no such signals. Ctrl-C ends `trace` at once there.

use std::process::ExitStatus;

pub(crate) use imp::{Signals, Watch};

/// How the wait for the child was over.
#[derive(Clone, Debug)]
pub(crate) enum Ended {
    With(ExitStatus),
    /// It cannot be waited for, for this reason.
    Unknown(String),
    /// It runs on, and `trace` was told once more to stop, by this signal.
    #[cfg_attr(not(unix), allow(dead_code))]
    NotYet {
        pid: u32,
        signal: i32,
    },
}

#[cfg(unix)]
mod imp {
    use std::io;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixDatagram;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Child, ExitStatus};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    use libc::{SIG_DFL, SIG_IGN, SIGCHLD, SIGHUP, SIGINT, SIGQUIT, SIGTERM, c_int, pid_t};
    use signal_hook::low_level::emulate_default_handler;
    use signal_hook_registry::register_sigaction;

    use super::Ended;

    /// A signal sooner than this after the first belongs to the same request:
    /// `timeout` signals its child and then the group of its child, and a
    /// terminal that closes can lead to three hangups in a row.
    const AGAIN_AFTER: Duration = Duration::from_secs(1);
    /// How long the child has to end after the further signal, which it may
    /// have been waiting for.
    const LAST_CHANCE: Duration = Duration::from_secs(1);
    /// How long the rest may take once the child has ended: as long as the
    /// server has to answer one report.
    const FINISH_WITHIN: Duration = Duration::from_secs(5);
    /// How long the output of a child that was told to stop is still read once
    /// the child has ended. What it started may hold its stdout open.
    const OUTPUT_WITHIN: Duration = Duration::from_secs(1);
    /// How often a child is looked at that no signal has told of.
    const LOOK_AGAIN: Duration = Duration::from_secs(1);

    /// What a handler hands on: the signal, and who sent it ([`sender`]).
    type Note = [c_int; 2];

    /// The signals of [`super`], caught. `None` if there is no way to hand them
    /// on; then they have the action that they had.
    pub(crate) struct Signals(Option<Caught>);

    struct Caught {
        notes: UnixDatagram,
        handler: Arc<UnixDatagram>,
        signals: Vec<c_int>,
    }

    impl Signals {
        pub(crate) fn catch() -> Signals {
            let Ok((notes, handler)) = pair() else {
                return Signals(None);
            };
            // The registry installs its handler before it knows the action
            // that goes with it, and would lose a signal in between.
            let held = Held::new(&[SIGINT, SIGTERM, SIGHUP, SIGQUIT]);
            let signals = [SIGINT, SIGTERM, SIGHUP, SIGQUIT]
                .into_iter()
                .filter(|signal| !is_ignored(*signal) && note(*signal, &handler).is_ok())
                .collect();
            drop(held);
            Signals(Some(Caught {
                notes,
                handler,
                signals,
            }))
        }

        /// There is no child after all: the signals have their default action
        /// again, one that has come already included.
        pub(crate) fn release(self) {
            let Some(caught) = self.0 else { return };
            for signal in &caught.signals {
                // SAFETY: the default action needs nothing of this process.
                unsafe { libc::signal(*signal, SIG_DFL) };
            }
            let _ = caught.notes.set_nonblocking(true);
            if let Some([signal, _]) = next_note(&caught.notes) {
                end_of(signal);
            }
        }
    }

    fn pair() -> io::Result<(UnixDatagram, Arc<UnixDatagram>)> {
        let (notes, handler) = UnixDatagram::pair()?;
        // A handler must not wait. With no room left there are hundreds of
        // signals to be read, and one more says nothing new.
        handler.set_nonblocking(true)?;
        Ok((notes, Arc::new(handler)))
    }

    /// Has every `signal` handed on to the reader of `handler` from here on.
    fn note(signal: c_int, handler: &Arc<UnixDatagram>) -> io::Result<()> {
        let handler = handler.clone();
        let action = move |info: &libc::siginfo_t| {
            let note: Note = [info.si_signo, sender(info)];
            // SAFETY: `note` outlives the call, and is as long as it says.
            unsafe {
                libc::send(
                    handler.as_raw_fd(),
                    note.as_ptr().cast(),
                    size_of::<Note>(),
                    0,
                )
            };
        };
        // SAFETY: the action reads its argument and calls `send`, which is
        // async-signal-safe. It allocates nothing and takes no lock.
        unsafe { register_sigaction(signal, action) }.map(drop)
    }

    /// The process that sent a signal. For one of the terminal that is 0 on
    /// Linux, and on macOS whoever wrote the Ctrl-C to it.
    fn sender(info: &libc::siginfo_t) -> pid_t {
        // SAFETY: a signal that a process sent has the field, and so has a
        // `SIGCHLD`. For any other it is read and then not used on Linux, and
        // macOS has it for every signal.
        let pid = unsafe { info.si_pid() };
        #[cfg(target_os = "linux")]
        match (info.si_code, pid) {
            (libc::SI_KERNEL, _) => return 0,
            // One outside of the pid namespace that this runs in.
            (_, 0) => return -1,
            _ => {}
        }
        pid
    }

    /// The next one there is, waited for as the socket is set to.
    fn next_note(notes: &UnixDatagram) -> Option<Note> {
        let mut bytes = [0; size_of::<Note>()];
        let read = notes.recv(&mut bytes).ok()?;
        let word = size_of::<c_int>();
        (read == bytes.len()).then(|| {
            [0, word].map(|at| c_int::from_ne_bytes(bytes[at..at + word].try_into().unwrap()))
        })
    }

    fn is_ignored(signal: c_int) -> bool {
        // SAFETY: only reads the action, into a structure of the right type.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(signal, std::ptr::null(), &mut action) == 0
                && action.sa_sigaction == SIG_IGN
        }
    }

    /// Signals held off in this thread for as long as this lives.
    struct Held(libc::sigset_t);

    impl Held {
        fn new(signals: &[c_int]) -> Held {
            // SAFETY: both sets are initialized before they are read.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                let mut before: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigemptyset(&mut before);
                for signal in signals {
                    libc::sigaddset(&mut set, *signal);
                }
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut before);
                Held(before)
            }
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: the mask is the one that this thread had.
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
        }
    }

    /// Ends this process as `signal` ends one that does not catch it.
    fn end_of(signal: c_int) -> ! {
        let _ = emulate_default_handler(signal);
        std::process::exit(128 + signal)
    }

    #[derive(Default)]
    struct State {
        ended: Option<(Ended, Instant)>,
        /// What came for `trace`, as far as it was caught.
        signals: Vec<c_int>,
    }

    #[derive(Default)]
    struct Shared {
        state: Mutex<State>,
        has_ended: Condvar,
    }

    impl Shared {
        fn state(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn came(&self, signal: c_int) {
            let mut state = self.state();
            if !state.signals.contains(&signal) {
                state.signals.push(signal);
            }
        }

        fn end(&self, ended: Ended) {
            self.state().ended = Some((ended, Instant::now()));
            self.has_ended.notify_all();
        }

        /// The signal that ended the child, if it came for `trace` as well:
        /// then `trace` ends of it too, and not with an exit code. A shell
        /// reports both alike, but a script that is run by bash stops at
        /// Ctrl-C only if what it waited for was ended by that signal.
        fn shared_end(&self, status: ExitStatus) -> Option<c_int> {
            status
                .signal()
                .filter(|signal| self.state().signals.contains(signal))
        }

        /// Ends this process as the thread that waits for the child would have
        /// it, whatever it is doing.
        fn leave(&self) -> ! {
            let ended = self.state().ended.clone();
            match ended {
                Some((Ended::With(status), _)) => match self.shared_end(status) {
                    Some(signal) => end_of(signal),
                    None => std::process::exit(crate::trace::exit_code(status)),
                },
                Some((Ended::NotYet { signal, .. }, _)) => end_of(signal),
                Some((Ended::Unknown(_), _)) | None => std::process::exit(1),
            }
        }
    }

    /// The child, in the hands of a thread that waits for it. A pid is safe to
    /// signal only until it is reaped, so the same thread does both.
    pub(crate) struct Watch(Arc<Shared>);

    impl Watch {
        pub(crate) fn new(child: Child, signals: Signals) -> Watch {
            let shared = Arc::new(Shared::default());
            let watch = Watch(shared.clone());
            std::thread::Builder::new()
                .name("tty7-trace-child".into())
                .spawn(move || match signals.0 {
                    Some(caught) => follow(child, &caught, &shared),
                    None => wait(child, &shared),
                })
                .expect("spawn the thread that waits for the child");
            watch
        }

        pub(crate) fn ended(&self) -> Option<Ended> {
            let state = self.0.state();
            state.ended.as_ref().map(|(ended, _)| ended.clone())
        }

        pub(crate) fn wait(&self) -> Ended {
            let mut state = self.0.state();
            loop {
                if let Some((ended, _)) = &state.ended {
                    return ended.clone();
                }
                state = self
                    .0
                    .has_ended
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }

        /// Whether to give up on output that may still come, although the
        /// child has ended.
        pub(crate) fn output_is_late(&self) -> bool {
            let state = self.0.state();
            !state.signals.is_empty()
                && matches!(&state.ended, Some((_, at)) if at.elapsed() >= OUTPUT_WITHIN)
        }

        /// Ends `trace` of a signal, if that is how it is to end. Otherwise it
        /// ends with the exit code of the child.
        pub(crate) fn end_of_signal(&self, ended: &Ended) {
            match ended {
                Ended::With(status) => {
                    if let Some(signal) = self.0.shared_end(*status) {
                        end_of(signal);
                    }
                }
                Ended::NotYet { signal, .. } => end_of(*signal),
                Ended::Unknown(_) => {}
            }
        }
    }

    fn wait(mut child: Child, shared: &Shared) {
        shared.end(match child.wait() {
            Ok(status) => Ended::With(status),
            Err(error) => Ended::Unknown(error.to_string()),
        });
    }

    fn follow(mut child: Child, caught: &Caught, shared: &Shared) {
        // Not before the child was started, which gets an ignored `SIGCHLD`
        // from whoever ran `trace`, but not a caught one.
        let _ = note(SIGCHLD, &caught.handler);
        unblock_sigchld();
        // When it was asked for the end of this first, and from the end of the
        // child on, when that was.
        let mut asked: Option<Instant> = None;
        // When the child that was told once more counts as one that runs on.
        let mut last_chance: Option<(Instant, c_int)> = None;
        // When this process ends, whether or not it has finished.
        let mut finish: Option<Instant> = None;
        let mut over = false;
        loop {
            if !over {
                let ended = match child.try_wait() {
                    Ok(Some(status)) => Some(Ended::With(status)),
                    Ok(None) => last_chance
                        .filter(|(until, _)| Instant::now() >= *until)
                        .map(|(_, signal)| Ended::NotYet {
                            pid: child.id(),
                            signal,
                        }),
                    Err(error) => {
                        let _ = child.kill();
                        Some(Ended::Unknown(error.to_string()))
                    }
                };
                if let Some(ended) = ended {
                    over = true;
                    shared.end(ended);
                    asked = asked.map(|_| Instant::now());
                    finish = asked.map(|at| at + FINISH_WITHIN);
                }
            }
            if finish.is_some_and(|by| Instant::now() >= by) {
                shared.leave();
            }
            let until = match (over, last_chance) {
                (true, _) => finish,
                (false, None) => Some(Instant::now() + LOOK_AGAIN),
                (false, Some((until, _))) => Some(until),
            };
            let left = until.map(|until| {
                let left = until.saturating_duration_since(Instant::now());
                // Zero is refused.
                left.max(Duration::from_millis(1))
            });
            let _ = caught.notes.set_read_timeout(left);
            let Some([signal, sender]) = next_note(&caught.notes) else {
                continue;
            };
            if signal == SIGCHLD {
                continue;
            }
            shared.came(signal);
            let again = asked.get_or_insert_with(Instant::now).elapsed() >= AGAIN_AFTER;
            if over {
                if again {
                    shared.leave();
                }
                finish.get_or_insert_with(|| Instant::now() + FINISH_WITHIN);
                continue;
            }
            let pid = child.id() as pid_t;
            if !has_it_already(signal, sender, pid) {
                // SAFETY: the child is not reaped, so the pid is its own.
                unsafe { libc::kill(pid, signal) };
            }
            if again {
                last_chance.get_or_insert_with(|| (Instant::now() + LAST_CHANCE, signal));
            }
        }
    }

    /// Whether the child knows of a signal that came for `trace`: one that it
    /// sent itself, and one of the terminal, which goes to every process of the
    /// group in front.
    fn has_it_already(signal: c_int, sender: pid_t, child: pid_t) -> bool {
        sender == child || is_of_the_terminal(signal, sender)
    }

    /// The exception is the hangup of a session's leader, which goes to nobody
    /// else.
    #[cfg(not(target_os = "macos"))]
    fn is_of_the_terminal(signal: c_int, sender: pid_t) -> bool {
        // SAFETY: neither call touches memory.
        let leads = || unsafe { libc::getsid(0) == libc::getpid() };
        sender == 0 && !(signal == SIGHUP && leads())
    }

    /// The sender is then the program that shows the terminal, the server for a
    /// pane. That is in a session of its own, unlike a program that is run in
    /// the terminal, and only the group in front gets such a signal. Somebody
    /// else outside who signals a `trace` in front cannot be told from it.
    ///
    /// SIGTERM never comes from a terminal, and a hangup, which can be for the
    /// session's leader alone, had better come twice than not at all.
    #[cfg(target_os = "macos")]
    fn is_of_the_terminal(signal: c_int, sender: pid_t) -> bool {
        // SAFETY: neither call touches memory.
        let (theirs, own) = unsafe { (libc::getsid(sender), libc::getsid(0)) };
        // The kernel has room for one sender, and says 0 for the second of two
        // signals that came at once.
        let outside = sender == 0 || (theirs != -1 && theirs != own);
        matches!(signal, SIGINT | SIGQUIT) && outside && is_in_front()
    }

    /// Whether this process is in the group in front of its terminal.
    #[cfg(target_os = "macos")]
    fn is_in_front() -> bool {
        let Ok(terminal) = std::fs::File::open("/dev/tty") else {
            return false;
        };
        // SAFETY: neither call touches memory.
        unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) == libc::getpgrp() }
    }

    /// In this thread, which starts nothing that would inherit it.
    fn unblock_sigchld() {
        // SAFETY: the set is initialized before it is read.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, SIGCHLD);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use std::cell::RefCell;
    use std::process::Child;

    use super::Ended;

    pub(crate) struct Signals;

    impl Signals {
        pub(crate) fn catch() -> Signals {
            Signals
        }

        pub(crate) fn release(self) {}
    }

    pub(crate) struct Watch(RefCell<Child>);

    impl Watch {
        pub(crate) fn new(child: Child, _: Signals) -> Watch {
            Watch(RefCell::new(child))
        }

        pub(crate) fn ended(&self) -> Option<Ended> {
            let mut child = self.0.borrow_mut();
            match child.try_wait() {
                Ok(status) => status.map(Ended::With),
                Err(error) => {
                    let _ = child.kill();
                    Some(Ended::Unknown(error.to_string()))
                }
            }
        }

        pub(crate) fn wait(&self) -> Ended {
            match self.0.borrow_mut().wait() {
                Ok(status) => Ended::With(status),
                Err(error) => Ended::Unknown(error.to_string()),
            }
        }

        pub(crate) fn output_is_late(&self) -> bool {
            false
        }

        pub(crate) fn end_of_signal(&self, _: &Ended) {}
    }
}
