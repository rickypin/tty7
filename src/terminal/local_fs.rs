//! A pane's questions to this machine's own disk, asked away from the window's
//! thread.
//!
//! A path on a network mount whose server is gone does not fail, it does not
//! answer: a `stat` or a listing there lasts until the mount comes back, and
//! nothing can call it off. Made on the window's thread, one such question
//! stops every window of the app. So each is asked on a thread of its own, out
//! of a small number set aside for this, and not on the pool the rest of the
//! app's file work shares: that one has to stay free for the paths that do
//! answer.
//!
//! A key or a click that needs its answer waits [`patience`] for it, which a
//! working disk does not come near; after that the answer is used when it
//! arrives, if it is still wanted.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use smol::channel::{Receiver, Sender};

use super::link_probe::Existence;
use super::search::{Probe, local_probe};

/// How long the window may stand still for a key or a click that wants an
/// answer now. A Tab that ends in Return is typed faster than a frame, so on a
/// disk that answers the completion has to be in the line by then.
#[cfg(not(test))]
pub(super) fn patience() -> Duration {
    Duration::from_millis(100)
}

/// Long, so that a test that is not about waiting cannot fail on a busy
/// machine; the ones that are say how long.
#[cfg(test)]
pub(super) fn patience() -> Duration {
    dead::patience_here().unwrap_or(Duration::from_secs(20))
}

/// A path that has been read for this long is taken not to answer: no Tab
/// reads it again until the read that is out comes back.
pub(super) const STUCK_AFTER: Duration = match cfg!(test) {
    true => Duration::from_millis(300),
    false => Duration::from_secs(2),
};

/// When to make a second attempt that is to do without what the first is stuck
/// in: a little later than that, as the first took a moment to get there.
pub(super) const LOOK_AGAIN_AFTER: Duration =
    STUCK_AFTER.saturating_add(Duration::from_millis(200));

/// How many threads one kind of question may hold. Only paths that do not
/// answer ever hold one for longer than a moment, and a hunt for a clicked
/// path, which has [an end](super::link_hunt::time) to it.
pub(super) struct Room {
    what: &'static str,
    most: usize,
    taken: AtomicUsize,
}

pub(super) static LISTINGS: Room = Room::of("tty7-tab-listing", 8);
pub(super) static GENERATORS: Room = Room::of("tty7-tab-generator", 16);
pub(super) static HUNTS: Room = Room::of("tty7-link-hunt", 4);
static DIRECTORIES: Room = Room::of("tty7-dir-probe", 4);
const LINK_THREADS: usize = 8;

struct Place(&'static Room);

impl Room {
    const fn of(what: &'static str, most: usize) -> Self {
        Self {
            what,
            most,
            taken: AtomicUsize::new(0),
        }
    }

    fn enter(&'static self) -> Option<Place> {
        self.taken
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.most).then_some(n + 1)
            })
            .ok()
            .map(|_| Place(self))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.0.taken.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs `job` on a thread of its own and sends what it came to. `false` if
/// there is no room for one more, and then nothing was asked.
pub(super) fn ask<T: Send + 'static>(
    room: &'static Room,
    to: Sender<T>,
    job: impl FnOnce() -> T + Send + 'static,
) -> bool {
    let Some(place) = room.enter() else {
        log::warn!(
            "no thread left for one more {}: {} are out",
            room.what,
            room.most
        );
        return false;
    };
    std::thread::Builder::new()
        .name(room.what.into())
        .spawn(move || {
            let answer = job();
            drop(place);
            let _ = to.try_send(answer);
        })
        .is_ok()
}

/// The next answer, if it comes before `until`. This holds the thread, so
/// `until` is never more than [`patience`] away on the window's.
pub(super) fn wait<T>(from: &Receiver<T>, until: Instant) -> Option<T> {
    from.try_recv()
        .ok()
        .or_else(|| smol::block_on(next(from, until)))
}

/// The same for a task, which holds nothing while it waits.
pub(super) async fn next<T>(from: &Receiver<T>, until: Instant) -> Option<T> {
    smol::future::or(async { from.recv().await.ok() }, async {
        smol::Timer::at(until).await;
        None
    })
    .await
}

/// Whether `dir` is known not to be there. For the window's thread, which waits
/// [`patience`] for it; what has not answered by then is not known.
pub(crate) fn is_gone(dir: &Path) -> bool {
    let (to, answer) = smol::channel::bounded(1);
    let dir = dir.to_path_buf();
    let asked = ask(&DIRECTORIES, to, move || {
        #[cfg(test)]
        dead::wait_out(&dir);
        matches!(dir.try_exists(), Ok(false))
    });
    asked && wait(&answer, Instant::now() + patience()).unwrap_or(false)
}

struct Out {
    id: u64,
    path: PathBuf,
    by: ThreadId,
    since: Instant,
}

static OUT: Mutex<Vec<Out>> = Mutex::new(Vec::new());

thread_local! {
    /// What this thread's look at the disk had to do without.
    static LEFT_OUT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Kept for as long as a path is being read.
pub(super) struct Reading(u64);

impl Drop for Reading {
    fn drop(&mut self) {
        hold(&OUT).retain(|out| out.id != self.0);
    }
}

/// To be asked before a directory is listed or a path in it is followed.
/// `None` if that, or a directory above it, has not answered an earlier
/// question for [`STUCK_AFTER`]: one more would only hold one more thread.
pub(super) fn read(path: &Path) -> Option<Reading> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let by = std::thread::current().id();
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    {
        let mut out = hold(&OUT);
        // A thread that is following an entry has been told about it by the
        // directory it is listing, so only the last thing it asked for is what
        // keeps it.
        let stuck = out.iter().enumerate().find(|(at, asked)| {
            asked.by != by
                && path.starts_with(&asked.path)
                && asked.since.elapsed() >= STUCK_AFTER
                && !out[at + 1..].iter().any(|later| later.by == asked.by)
        });
        if let Some((_, stuck)) = stuck {
            LEFT_OUT.with_borrow_mut(|left| {
                left.get_or_insert_with(|| stuck.path.clone());
            });
            return None;
        }
        out.push(Out {
            id,
            path: path.to_path_buf(),
            by,
            since: Instant::now(),
        });
    }
    let reading = Reading(id);
    #[cfg(test)]
    dead::wait_out(path);
    Some(reading)
}

/// Runs `look` and says which directory [`read`] refused it, if one did.
pub(super) fn noting_what_is_left_out<T>(look: impl FnOnce() -> T) -> (T, Option<PathBuf>) {
    LEFT_OUT.set(None);
    let found = look();
    (found, LEFT_OUT.take())
}

/// With when the path was looked for.
pub(super) type LinkAnswer = (PathBuf, Existence, Instant);

/// Where a pane is told what was found.
///
/// The bell is for the task that files the answers, which cannot run while a
/// click holds the window's thread for one. If both waited on the answers
/// themselves, one would wake that task and leave the click waiting.
#[derive(Clone)]
pub(super) struct Inbox {
    to: Sender<LinkAnswer>,
    bell: Sender<()>,
}

impl Inbox {
    /// With the answers, and what rings for each.
    pub(super) fn new() -> (Self, Receiver<LinkAnswer>, Receiver<()>) {
        let (to, answers) = smol::channel::unbounded();
        let (bell, rings) = smol::channel::bounded(1);
        (Self { to, bell }, answers, rings)
    }
}

type Line = VecDeque<(PathBuf, Inbox)>;

/// The questions about each directory's entries, one line and one thread per
/// directory. A pointer that crosses a listing of a mount that is gone asks
/// about every name in it, and all of those wait behind the first.
static LINES: LazyLock<Mutex<HashMap<PathBuf, Line>>> = LazyLock::new(Default::default);

const LONGEST_LINE: usize = 256;

/// Asks whether `path` is there. `false` if there is no room for the question,
/// and then no answer will come.
pub(super) fn ask_about(path: &Path, to: &Inbox) -> bool {
    let dir = path.parent().unwrap_or(path).to_path_buf();
    let mut lines = hold(&LINES);
    let question = (path.to_path_buf(), to.clone());
    if let Some(line) = lines.get_mut(&dir) {
        if line.len() < LONGEST_LINE {
            line.push_back(question);
            return true;
        }
        return false;
    }
    if lines.len() >= LINK_THREADS {
        log::warn!("no thread left to look for a link's file: {LINK_THREADS} directories are out");
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("tty7-link-probe".into())
        .spawn({
            let dir = dir.clone();
            move || answer_the_line(&dir)
        });
    if spawned.is_err() {
        return false;
    }
    lines.insert(dir, VecDeque::from([question]));
    true
}

fn answer_the_line(dir: &Path) {
    loop {
        let (path, inbox) = {
            let mut lines = hold(&LINES);
            match lines.get_mut(dir).and_then(VecDeque::pop_front) {
                Some(question) => question,
                None => {
                    lines.remove(dir);
                    return;
                }
            }
        };
        // The pane that asked may be gone by the time its turn comes.
        if inbox.to.is_closed() {
            continue;
        }
        let looked = Instant::now();
        let existence = match local_probe(&path, false) {
            Probe::Hit { is_dir: true } => Existence::Dir,
            Probe::Hit { is_dir: false } => Existence::File,
            Probe::Miss | Probe::Unknown => Existence::Missing,
        };
        let _ = inbox.to.try_send((path, existence, looked));
        let _ = inbox.bell.try_send(());
    }
}

/// Paths that do not answer, for tests: the calls that would hang on them do.
#[cfg(test)]
pub(crate) mod dead {
    use super::*;
    use std::cell::Cell;
    use std::sync::{Arc, Condvar};

    #[derive(Default)]
    struct Asked {
        /// Every question, answered since or not.
        ever: usize,
        /// Those that hold a thread.
        now: usize,
    }

    static MOUNTS: Mutex<Vec<(PathBuf, Arc<Mutex<Asked>>)>> = Mutex::new(Vec::new());
    static BACK: Condvar = Condvar::new();

    thread_local! {
        static PATIENCE: Cell<Option<Duration>> = const { Cell::new(None) };
        /// Whether this thread is the window's, and how often it was held up.
        static WINDOW: Cell<Option<usize>> = const { Cell::new(None) };
    }

    pub(crate) fn patience_here() -> Option<Duration> {
        PATIENCE.get()
    }

    /// A mount whose server is gone, until dropped.
    pub(crate) struct Mount {
        at: PathBuf,
        asked: Arc<Mutex<Asked>>,
    }

    impl Mount {
        /// The thread this is called on is taken for the window's: it waits
        /// `patience` for an answer it wants. If it asks the mount itself it is
        /// let go after a while, for [`Mount::held_the_window`] to tell.
        pub(crate) fn at(path: impl Into<PathBuf>, patience: Duration) -> Self {
            PATIENCE.set(Some(patience));
            WINDOW.set(Some(WINDOW.get().unwrap_or(0)));
            let mount = Self {
                at: path.into(),
                asked: Default::default(),
            };
            hold(&MOUNTS).push((mount.at.clone(), mount.asked.clone()));
            mount
        }

        /// How often the window has waited for one of these.
        pub(crate) fn held_the_window(&self) -> usize {
            WINDOW.get().unwrap_or(0)
        }

        pub(crate) fn asked(&self) -> usize {
            hold(&self.asked).ever
        }

        pub(crate) fn threads(&self) -> usize {
            hold(&self.asked).now
        }
    }

    impl Drop for Mount {
        fn drop(&mut self) {
            PATIENCE.set(None);
            hold(&MOUNTS).retain(|(_, asked)| !Arc::ptr_eq(asked, &self.asked));
            BACK.notify_all();
        }
    }

    pub(crate) fn wait_out(path: &Path) {
        let mut mounts = hold(&MOUNTS);
        let Some(asked) = (mounts.iter())
            .find(|(at, _)| path.starts_with(at))
            .map(|(_, asked)| asked.clone())
        else {
            return;
        };
        let gone = |mounts: &mut Vec<(PathBuf, Arc<Mutex<Asked>>)>| {
            mounts.iter().any(|(_, other)| Arc::ptr_eq(other, &asked))
        };
        hold(&asked).ever += 1;
        if let Some(times) = WINDOW.get() {
            WINDOW.set(Some(times + 1));
            let _ = BACK.wait_timeout_while(mounts, Duration::from_millis(500), gone);
            return;
        }
        hold(&asked).now += 1;
        while gone(&mut mounts) {
            mounts = BACK.wait(mounts).unwrap_or_else(PoisonError::into_inner);
        }
        hold(&asked).now -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eventually(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..2000 {
            if done() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("waited too long for {what}");
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    #[test]
    fn questions_about_one_dead_directory_hold_one_thread() {
        let mount = dead::Mount::at("/dead-links", Duration::ZERO);
        let (to, from, _rings) = Inbox::new();
        for i in 0..50 {
            assert!(ask_about(&PathBuf::from(format!("/dead-links/{i}")), &to));
        }
        eventually("the first question", || mount.threads() == 1);
        assert_eq!(mount.asked(), 1, "the others wait behind it");

        let here = std::env::temp_dir();
        assert!(ask_about(&here, &to), "another directory is another line");
        let (path, found, _) = wait(&from, soon()).expect("it is answered");
        assert_eq!((path, found), (here, Existence::Dir));

        let back = Instant::now();
        drop(mount);
        for i in 0..50 {
            let (path, found, looked) = wait(&from, soon()).expect("each is answered in the end");
            assert_eq!(found, Existence::Missing, "{}", path.display());
            assert_eq!(looked < back, i == 0, "the first had been looked for");
        }
    }

    #[test]
    fn dead_directories_hold_only_so_many_threads() {
        let mount = dead::Mount::at("/dead-links", Duration::ZERO);
        let (to, from, _rings) = Inbox::new();
        let asked = (0..LINK_THREADS + 5)
            .filter(|i| ask_about(&PathBuf::from(format!("/dead-links/{i}/a")), &to))
            .count();
        assert_eq!(asked, LINK_THREADS);
        eventually("all of them", || mount.threads() == LINK_THREADS);

        drop(mount);
        for _ in 0..asked {
            wait(&from, soon()).expect("each is answered in the end");
        }
        eventually("the threads", || hold(&LINES).is_empty());
        assert!(ask_about(&std::env::temp_dir(), &to), "there is room again");
    }

    #[test]
    fn a_question_nobody_waits_for_any_more_is_not_asked() {
        let mount = dead::Mount::at("/dead-links", Duration::ZERO);
        let (to, from, _rings) = Inbox::new();
        assert!(ask_about(Path::new("/dead-links/first"), &to));
        assert!(ask_about(Path::new("/dead-links/second"), &to));
        eventually("the first question", || mount.threads() == 1);
        drop(from);
        let second = dead::Mount::at("/dead-links/second", Duration::ZERO);
        drop(mount);
        eventually("the end of the line", || hold(&LINES).is_empty());
        assert_eq!(second.asked(), 0, "only the first was looked for");
    }

    #[test]
    fn a_directory_that_does_not_answer_is_left_alone_until_it_does() {
        let mount = dead::Mount::at("/dead-tab", Duration::ZERO);
        let (to, from) = smol::channel::unbounded();
        let look = |at: &str| {
            let at = PathBuf::from(at);
            move || noting_what_is_left_out(move || read(&at).is_some())
        };
        assert!(ask(&LISTINGS, to.clone(), look("/dead-tab/dir")));
        eventually("the first look", || mount.threads() == 1);
        std::thread::sleep(STUCK_AFTER);

        for below in ["/dead-tab/dir", "/dead-tab/dir/sub"] {
            assert!(ask(&LISTINGS, to.clone(), look(below)));
            assert_eq!(
                wait(&from, soon()),
                Some((false, Some(PathBuf::from("/dead-tab/dir")))),
                "{below}"
            );
        }
        assert_eq!(mount.asked(), 1, "nobody waits there a second time");

        drop(mount);
        assert_eq!(wait(&from, soon()), Some((true, None)));
        assert!(ask(&LISTINGS, to, look("/dead-tab/dir")));
        assert_eq!(wait(&from, soon()), Some((true, None)), "it is back");
    }

    #[test]
    fn a_look_is_not_held_up_by_its_own_reading() {
        let _dir = read(Path::new("/slow")).expect("the first");
        std::thread::sleep(STUCK_AFTER);
        assert!(read(Path::new("/slow/entry")).is_some());
    }

    #[test]
    fn looks_that_do_not_come_back_hold_only_so_many_threads() {
        static FEW: Room = Room::of("a-few", 2);
        let mount = dead::Mount::at("/dead-tab", Duration::ZERO);
        let (to, from) = smol::channel::unbounded();
        let look = |i: usize| move || read(&PathBuf::from(format!("/dead-tab/{i}"))).is_some();
        assert!(ask(&FEW, to.clone(), look(0)));
        assert!(ask(&FEW, to.clone(), look(1)));
        assert!(!ask(&FEW, to.clone(), look(2)));
        drop(mount);
        for _ in 0..2 {
            assert_eq!(wait(&from, soon()), Some(true));
        }
        assert!(ask(&FEW, to, look(3)));
        assert_eq!(wait(&from, soon()), Some(true));
    }

    #[test]
    fn a_directory_is_gone_only_if_the_disk_says_so() {
        let tree = tempfile::tempdir().unwrap();
        assert!(!is_gone(tree.path()));
        assert!(is_gone(&tree.path().join("gone")));

        let mount = dead::Mount::at(tree.path().join("mnt"), Duration::from_millis(50));
        assert!(!is_gone(&tree.path().join("mnt/gone")));
        eventually("it is asked", || mount.asked() == 1);
        assert_eq!(mount.held_the_window(), 0);
    }

    #[test]
    fn waiting_ends_when_the_time_is_up() {
        let (_to, from) = smol::channel::unbounded::<()>();
        assert_eq!(
            wait(&from, Instant::now() + Duration::from_millis(20)),
            None
        );
    }
}
