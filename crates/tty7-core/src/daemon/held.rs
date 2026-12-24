//! Threads that a filesystem holds, and that the exec of a handoff would wait
//! for.
//!
//! `execve` ends the other threads of the process first and waits until they
//! are gone. One that waits for a mount whose server is gone does not go, not
//! even for a SIGKILL. The calls made for a pane are counted
//! ([`crate::daemon::fs_calls`]); the file tree, git, the machine tree and
//! whatever is added next make theirs all over the daemon. So this asks the
//! system about the threads themselves, and there is no call to forget.
//!
//! It cannot ask whether a thread could be ended. A thread is taken for held
//! that sleeps in the filesystem and does not wake for as long as is waited:
//! a disk that is there has it awake again in milliseconds.

use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};

/// How long to wait before looking at the threads again.
const AGAIN: Duration = Duration::from_millis(10);

/// Why a handoff has to be refused over the daemon's own threads.
#[derive(Debug)]
pub(crate) enum Unready {
    /// A filesystem holds some of them: what those have asked about.
    Held(Vec<String>),
    /// There was nothing left to look at them with, so any may be held.
    Unseen(io::Error),
}

impl From<io::Error> for Unready {
    fn from(why: io::Error) -> Self {
        Self::Unseen(why)
    }
}

/// Waits until a filesystem holds no thread: until a look finds none in a
/// sleep that the look before had found it in. A thread that stays in one
/// sleep for `limit` is an error, also one that is caught only while others
/// are waited for.
///
/// With no thread held that is one look, of some milliseconds. It is over
/// after about twice the limit, and what the looks themselves take, though
/// with many threads at a slow disk there can always be one asleep: a sleep
/// that a look begun after `limit` is the first to see is not followed any
/// more, and by then each of the others has ended or is an error. So a thread caught that late, while others are still waited for,
/// goes unnoticed, as one does that is caught after the last look.
pub(crate) fn none_after(limit: Duration) -> Result<(), Unready> {
    let mut watch = Watch::begin(threads::asleep()?, Instant::now(), limit);
    while !watch.followed.is_empty() {
        std::thread::sleep(AGAIN);
        let begun = Instant::now();
        let asleep = threads::asleep()?;
        watch.saw(asleep, begun, Instant::now());
        let about = asked_in(watch.lasting(begun))?;
        if !about.is_empty() {
            return Err(Unready::Held(about));
        }
    }
    Ok(())
}

/// The sleeps that are followed from one look to the next.
struct Watch<Thread, Sleep> {
    /// By thread, with the time the sleep was first seen.
    followed: BTreeMap<Thread, (Sleep, Instant)>,
    limit: Duration,
    /// A sleep first seen from here on is not followed.
    closes: Instant,
}

impl<Thread: Ord, Sleep: PartialEq> Watch<Thread, Sleep> {
    /// With what a first look has found that was over at `over`.
    fn begin(asleep: BTreeMap<Thread, Sleep>, over: Instant, limit: Duration) -> Self {
        let first_seen = |(thread, sleep)| (thread, (sleep, over));
        Self {
            followed: asleep.into_iter().map(first_seen).collect(),
            limit,
            closes: over + limit,
        }
    }

    /// Takes in the next look. None is followed any more if it has found no
    /// thread where the one before had: what it has found then has only begun,
    /// as it always has on a busy disk.
    fn saw(&mut self, asleep: BTreeMap<Thread, Sleep>, begun: Instant, over: Instant) {
        let mut before = std::mem::take(&mut self.followed);
        let mut one_is_still_there = false;
        for (thread, sleep) in asleep {
            let since = match before.remove(&thread) {
                Some((same, since)) if same == sleep => {
                    one_is_still_there = true;
                    since
                }
                _ if begun < self.closes => over,
                _ => continue,
            };
            self.followed.insert(thread, (sleep, since));
        }
        if !one_is_still_there {
            self.followed.clear();
        }
    }

    /// Those that a look begun at `begun` still found after the whole limit.
    fn lasting(&self, begun: Instant) -> impl Iterator<Item = (&Thread, &Sleep)> {
        let lasts = move |since: Instant| begun.saturating_duration_since(since) >= self.limit;
        let followed = self.followed.iter();
        followed
            .filter_map(move |(thread, (sleep, since))| lasts(*since).then_some((thread, sleep)))
    }
}

/// What the threads in these sleeps have asked about. A thread that has woken
/// up by now is left out: what was read may be of its next request.
fn asked_in<'a>(
    sleeps: impl Iterator<Item = (&'a threads::Id, &'a threads::Sleep)>,
) -> io::Result<Vec<String>> {
    let mut about = Vec::new();
    for (thread, sleep) in sleeps {
        let asks = sleep.about();
        if threads::sleep_of(*thread)?.as_ref() == Some(sleep) {
            about.push(asks);
        }
    }
    Ok(about)
}

/// Whether an error says nothing about the thread asked for, only that there
/// was no descriptor or no memory left to ask with.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_shortage(why: &io::Error) -> bool {
    let shortages = [libc::EMFILE, libc::ENFILE, libc::ENOMEM];
    why.raw_os_error().is_some_and(|n| shortages.contains(&n))
}

/// Makes a pipe at `path` and has a thread open it, which waits for the other
/// end: for a test, a file that nobody answers about. Returns once the thread
/// is held; [`let_go`] ends that.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn hold_by(path: &std::path::Path) -> std::thread::JoinHandle<()> {
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let opens = path.to_path_buf();
    let thread = std::thread::spawn(move || drop(std::fs::File::open(opens)));
    tests::await_held(path);
    thread
}

/// Has the thread of [`hold_by`] get its answer.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn let_go(path: &std::path::Path, thread: std::thread::JoinHandle<()>) {
    let _other_end = std::fs::File::options().read(true).write(true).open(path);
    thread.join().unwrap();
}

/// The state Linux gives a thread is no answer by itself, in either
/// direction. One that waits for a FUSE filesystem (sshfs, rclone) sleeps like
/// one that waits for a key, and turns out not to be reached by any signal
/// only once it has been sent one. One that starts a program is as
/// uninterruptible as one that waits for a disk, and is ended at once all the
/// same. What tells is the call that a thread sleeps in.
#[cfg(target_os = "linux")]
mod threads {
    use super::{BTreeMap, io, is_shortage};
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::FileExt as _;
    use std::path::{Path, PathBuf};

    pub(super) type Id = u32;

    /// One sleep of one thread, in the filesystem.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Sleep {
        /// How often the thread had gone to sleep, this time included: another
        /// call just like this one, as in a long copy, is another sleep.
        times: String,
        call: Option<Call>,
        name: String,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Call {
        number: libc::c_long,
        args: Vec<u64>,
    }

    /// What an argument of a call says it asks about.
    #[derive(Clone, Copy)]
    enum Arg {
        /// An open file.
        File(usize),
        Path(usize),
        /// An open directory, and the path from there.
        At(usize, usize),
    }

    #[cfg(target_arch = "x86_64")]
    const RENAMEAT: libc::c_long = libc::SYS_renameat;
    /// libc has no name for it on every system.
    #[cfg(target_arch = "aarch64")]
    const RENAMEAT: libc::c_long = 38;

    /// Without `/proc`, nobody: a daemon that cannot see its threads can still
    /// be replaced.
    pub(super) fn asleep() -> io::Result<BTreeMap<Id, Sleep>> {
        let threads = match std::fs::read_dir("/proc/self/task") {
            Ok(threads) => threads,
            Err(e) if is_shortage(&e) => return Err(e),
            Err(e) => {
                log::warn!("could not look for threads a filesystem holds: {e}");
                return Ok(BTreeMap::new());
            }
        };
        let mut asleep = BTreeMap::new();
        for thread in threads {
            let thread = unless_short(thread)?.map(|thread| thread.file_name());
            let id = thread.and_then(|id| id.to_str()?.parse().ok());
            let Some(id) = id else { continue };
            if let Some(sleep) = sleep_of(id)? {
                asleep.insert(id, sleep);
            }
        }
        Ok(asleep)
    }

    /// `None` as well for a thread that has ended, and for this one, which is
    /// awake.
    pub(super) fn sleep_of(thread: Id) -> io::Result<Option<Sleep>> {
        let read = |what: &str| {
            let read = std::fs::read(format!("/proc/self/task/{thread}/{what}"));
            let text = |text: Vec<u8>| String::from_utf8_lossy(&text).into_owned();
            Ok::<_, io::Error>(unless_short(read)?.map(text))
        };
        match read("status")? {
            Some(status) => Sleep::from(&status, read("syscall")?.as_deref()),
            None => Ok(None),
        }
    }

    /// `None` if there is nothing to read, as there is of a thread that has
    /// ended, or no leave to read it. An error is one that leaves open which.
    pub(super) fn unless_short<T>(read: io::Result<T>) -> io::Result<Option<T>> {
        match read {
            Ok(read) => Ok(Some(read)),
            Err(e) if is_shortage(&e) => Err(e),
            Err(_) => Ok(None),
        }
    }

    /// Whether an open file is a terminal, which waits for a key or a program.
    /// Each pane has one open here, by the name of `/dev/ptmx`. A filesystem
    /// can be mounted below `/dev` as well, as `/dev/shm` is.
    pub(super) fn is_a_terminal(file: &Path) -> bool {
        let Ok(name) = file.strip_prefix("/dev") else {
            return false;
        };
        name.starts_with("pts")
            || name == Path::new("ptmx")
            || name == Path::new("console")
            || name.to_str().is_some_and(|name| {
                // The virtual, the serial and one's own.
                name.starts_with("tty") && !name.contains('/')
            })
    }

    impl Sleep {
        /// From the `status` and the `syscall` that `/proc` has of a thread;
        /// `None` if it is awake, or sleeps for something else.
        pub(super) fn from(status: &str, call: Option<&str>) -> io::Result<Option<Self>> {
            let field = |name: &str| {
                let of = |line: &str| Some(line.strip_prefix(name)?.trim().to_string());
                status.lines().find_map(of).unwrap_or_default()
            };
            let call = call.and_then(Call::from);
            let held = match (field("State:").chars().next(), &call) {
                (Some('D'), Some(call)) => !call.starts_a_program(),
                // Without the call there is the state alone to go by.
                (Some('D'), None) => true,
                (Some('S'), Some(call)) => call.is_for_the_filesystem()?,
                _ => false,
            };
            Ok(held.then(|| Self {
                times: field("voluntary_ctxt_switches:"),
                call,
                name: field("Name:"),
            }))
        }

        /// The paths, or else the thread.
        pub(super) fn about(&self) -> String {
            let paths: Vec<String> = self
                .call
                .iter()
                .flat_map(Call::paths)
                .map(|path| path.display().to_string())
                .collect();
            if paths.is_empty() {
                format!("a request of its thread {}", self.name)
            } else {
                paths.join(", ")
            }
        }
    }

    impl Call {
        /// From what `/proc` says of a thread that sleeps: the number of the
        /// call, its arguments, and two addresses. Without arguments, and with
        /// a number of -1, if it sleeps outside of any call, on memory that is
        /// to be read from a file.
        fn from(text: &str) -> Option<Self> {
            let mut parts = text.split_whitespace();
            let number = parts.next()?.parse().ok()?;
            let args = parts
                .map(|part| u64::from_str_radix(part.trim_start_matches("0x"), 16).ok())
                .collect::<Option<_>>()?;
            Some(Self { number, args })
        }

        /// A thread that starts a program waits until that runs. It is ended at
        /// once when it is to be, also with the program held by a filesystem.
        fn starts_a_program(&self) -> bool {
            #[cfg(target_arch = "x86_64")]
            if self.number == libc::SYS_vfork {
                return true;
            }
            matches!(self.number, libc::SYS_clone | libc::SYS_clone3)
        }

        /// Whether only the filesystem can have the thread sleep in this call.
        /// A read or a write can also wait for whoever is at the other end.
        fn is_for_the_filesystem(&self) -> io::Result<bool> {
            let Some(asks) = self.asks() else {
                return Ok(false);
            };
            for arg in asks {
                if let Arg::File(fd) = arg {
                    // A socket and a pipe have no path.
                    let file = self.open(*fd)?;
                    if !file.is_some_and(|file| file.is_absolute() && !is_a_terminal(&file)) {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }

        /// What it asks about, if it is a call for the filesystem or can be.
        /// The numbers differ from one architecture to the next; these are the
        /// two that tty7 is built for, and on any other the state alone tells.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        fn asks(&self) -> Option<&'static [Arg]> {
            use Arg::*;
            #[cfg(target_arch = "x86_64")]
            match self.number {
                libc::SYS_open
                | libc::SYS_creat
                | libc::SYS_stat
                | libc::SYS_lstat
                | libc::SYS_access
                | libc::SYS_readlink
                | libc::SYS_mkdir
                | libc::SYS_rmdir
                | libc::SYS_unlink
                | libc::SYS_mknod
                | libc::SYS_chmod
                | libc::SYS_chown
                | libc::SYS_lchown
                | libc::SYS_utime
                | libc::SYS_utimes => return Some(&[Path(0)]),
                libc::SYS_rename | libc::SYS_link => return Some(&[Path(0), Path(1)]),
                libc::SYS_symlink => return Some(&[Path(1)]),
                libc::SYS_getdents => return Some(&[File(0)]),
                _ => {}
            }
            Some(match self.number {
                libc::SYS_openat
                | libc::SYS_openat2
                | libc::SYS_newfstatat
                | libc::SYS_statx
                | libc::SYS_faccessat
                | libc::SYS_faccessat2
                | libc::SYS_readlinkat
                | libc::SYS_mkdirat
                | libc::SYS_mknodat
                | libc::SYS_unlinkat
                | libc::SYS_fchmodat
                | libc::SYS_fchownat
                | libc::SYS_utimensat => &[At(0, 1)],
                RENAMEAT | libc::SYS_renameat2 | libc::SYS_linkat => &[At(0, 1), At(2, 3)],
                libc::SYS_symlinkat => &[At(1, 2)],
                libc::SYS_truncate
                | libc::SYS_statfs
                | libc::SYS_chdir
                | libc::SYS_setxattr
                | libc::SYS_lsetxattr
                | libc::SYS_getxattr
                | libc::SYS_lgetxattr
                | libc::SYS_listxattr
                | libc::SYS_llistxattr
                | libc::SYS_removexattr
                | libc::SYS_lremovexattr => &[Path(0)],
                libc::SYS_inotify_add_watch => &[Path(1)],
                libc::SYS_read
                | libc::SYS_readv
                | libc::SYS_pread64
                | libc::SYS_preadv
                | libc::SYS_preadv2
                | libc::SYS_write
                | libc::SYS_writev
                | libc::SYS_pwrite64
                | libc::SYS_pwritev
                | libc::SYS_pwritev2
                | libc::SYS_lseek
                | libc::SYS_getdents64
                | libc::SYS_fstat
                | libc::SYS_fstatfs
                | libc::SYS_fsync
                | libc::SYS_fdatasync
                | libc::SYS_syncfs
                | libc::SYS_ftruncate
                | libc::SYS_fallocate
                | libc::SYS_fchmod
                | libc::SYS_fchown
                | libc::SYS_fchdir
                | libc::SYS_fsetxattr
                | libc::SYS_fgetxattr
                | libc::SYS_flistxattr
                | libc::SYS_fremovexattr
                | libc::SYS_ioctl => &[File(0)],
                libc::SYS_copy_file_range => &[File(0), File(2)],
                libc::SYS_sendfile => &[File(0), File(1)],
                // The number names nothing any more by the time it waits.
                libc::SYS_close => &[],
                _ => return None,
            })
        }

        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        fn asks(&self) -> Option<&'static [Arg]> {
            None
        }

        fn paths(&self) -> Vec<PathBuf> {
            let open = |fd| self.open(fd).ok().flatten();
            let path = |arg: &Arg| match *arg {
                Arg::File(fd) => open(fd),
                Arg::Path(at) => self.text(at),
                Arg::At(dir, at) => {
                    let dir = open(dir);
                    match (dir, self.text(at)) {
                        (Some(dir), Some(text)) => Some(dir.join(text)),
                        (dir, text) => text.or(dir),
                    }
                }
            };
            let asks = self.asks().unwrap_or_default();
            asks.iter().filter_map(path).collect()
        }

        /// The file open at the number that is the argument at `arg`. The
        /// kernel names it without asking the filesystem it is on.
        fn open(&self, arg: usize) -> io::Result<Option<PathBuf>> {
            let Some(fd) = self.args.get(arg).map(|fd| *fd as i32) else {
                return Ok(None);
            };
            unless_short(std::fs::read_link(format!("/proc/self/fd/{fd}")))
        }

        /// The text at the address that is the argument at `arg`; `None` if it
        /// is empty. Read as a file, which fails where there is no memory: the
        /// thread may be awake again, and have given it back.
        fn text(&self, arg: usize) -> Option<PathBuf> {
            let mut text = vec![0; 4096];
            let memory = std::fs::File::open("/proc/self/mem").ok()?;
            let len = memory.read_at(&mut text, *self.args.get(arg)?).ok()?;
            text.truncate(text[..len].iter().position(|byte| *byte == 0)?);
            let text = PathBuf::from(std::ffi::OsString::from_vec(text));
            (!text.as_os_str().is_empty()).then_some(text)
        }
    }
}

/// On macOS the state tells: what ends a thread there ends every wait but an
/// uninterruptible one. What the thread waits for is not to be had.
#[cfg(target_os = "macos")]
mod threads {
    use super::{BTreeMap, io, is_shortage};

    pub(super) type Id = u64;

    /// One uninterruptible wait of one thread.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Sleep {
        /// How long the thread had run: not at all since, if it is still the
        /// same wait.
        ran: u64,
        name: String,
    }

    impl Sleep {
        pub(super) fn about(&self) -> String {
            format!("a request of its thread {}", self.name)
        }
    }

    pub(super) fn asleep() -> io::Result<BTreeMap<Id, Sleep>> {
        let mut asleep = BTreeMap::new();
        for thread in list()? {
            if let Some(sleep) = sleep_of(thread)? {
                asleep.insert(thread, sleep);
            }
        }
        Ok(asleep)
    }

    /// `PROC_PIDLISTTHREADS` of `sys/proc_info.h`, which libc leaves out.
    const LIST_THREADS: libc::c_int = 6;

    /// None if they cannot be listed at all: the daemon can still be replaced.
    fn list() -> io::Result<Vec<Id>> {
        let mut threads = vec![0u64; 256];
        loop {
            let room = std::mem::size_of_val(&threads[..]) as libc::c_int;
            // SAFETY: the buffer is writable for the length given.
            let got = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    LIST_THREADS,
                    0,
                    threads.as_mut_ptr().cast(),
                    room,
                )
            };
            if got <= 0 {
                let e = io::Error::last_os_error();
                if is_shortage(&e) {
                    return Err(e);
                }
                log::warn!("could not look for threads a filesystem holds: {e}");
                return Ok(Vec::new());
            }
            // Full: there may be more than had room.
            if got < room {
                threads.truncate(got as usize / std::mem::size_of::<u64>());
                return Ok(threads);
            }
            threads.resize(threads.len() * 2, 0);
        }
    }

    /// `None` as well for a thread that has ended.
    pub(super) fn sleep_of(thread: Id) -> io::Result<Option<Sleep>> {
        let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
        // SAFETY: `info` is a correctly sized, writable `proc_threadinfo`.
        let got = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTHREADINFO,
                thread,
                (&raw mut info).cast(),
                size,
            )
        };
        if got <= 0 {
            let e = io::Error::last_os_error();
            return if is_shortage(&e) { Err(e) } else { Ok(None) };
        }
        if got != size || info.pth_run_state != libc::TH_STATE_UNINTERRUPTIBLE {
            return Ok(None);
        }
        let name = info.pth_name.iter().map(|c| *c as u8);
        let name: Vec<u8> = name.take_while(|byte| *byte != 0).collect();
        Ok(Some(Sleep {
            ran: info.pth_user_time + info.pth_system_time,
            name: String::from_utf8_lossy(&name).into_owned(),
        }))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod threads {
    use super::{BTreeMap, io};

    pub(super) type Id = u32;

    #[derive(PartialEq, Eq)]
    pub(super) struct Sleep;

    impl Sleep {
        pub(super) fn about(&self) -> String {
            String::new()
        }
    }

    pub(super) fn asleep() -> io::Result<BTreeMap<Id, Sleep>> {
        Ok(BTreeMap::new())
    }

    pub(super) fn sleep_of(_thread: Id) -> io::Result<Option<Sleep>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    /// Longer than a thread that is not held takes to be seen awake, however
    /// busy the machine.
    #[cfg(target_os = "linux")]
    const AMPLE: Duration = Duration::from_secs(20);

    /// The daemon's threads wait for clients, programs and each other, and a
    /// handoff ends them all.
    #[test]
    fn a_thread_that_waits_for_somebody_is_not_held() {
        let (mut socket, _its_peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (mut pipe, _its_writer) = std::io::pipe().unwrap();
        let mut terminal = std::fs::File::options()
            .read(true)
            .write(true)
            .open("/dev/ptmx")
            .unwrap();
        let mut program = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // The program ends when this does.
        let its_input = program.stdin.take();
        let (_sender, received) = std::sync::mpsc::channel::<()>();
        let byte = || [0u8; 1];
        std::thread::spawn(move || drop(socket.read(&mut byte())));
        std::thread::spawn(move || drop(pipe.read(&mut byte())));
        std::thread::spawn(move || drop(terminal.read(&mut byte())));
        std::thread::spawn(move || received.recv());
        let waits = std::thread::spawn(move || drop(program.wait()));
        std::thread::sleep(Duration::from_millis(50));

        let held = held_for(Duration::from_millis(300));
        drop(its_input);
        waits.join().unwrap();
        assert_eq!(held, [""; 0]);
    }

    /// What the threads that are held for `limit` ask about: nothing if there
    /// are none.
    fn held_for(limit: Duration) -> Vec<String> {
        match none_after(limit) {
            Ok(()) => Vec::new(),
            Err(Unready::Held(about)) => about,
            Err(Unready::Unseen(why)) => panic!("{why}"),
        }
    }

    /// The looks of a [`Watch`] with a limit of 500 ms, each with the sleeps
    /// it finds, by thread; `None` if it is over with nobody held.
    fn watch(looks: &[(u64, &[(char, u32)])]) -> Option<Vec<char>> {
        let limit = Duration::from_millis(500);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let (first, rest) = looks.split_first().unwrap();
        let mut watch = Watch::begin(first.1.iter().copied().collect(), at(first.0), limit);
        for (ms, asleep) in rest {
            assert!(!watch.followed.is_empty(), "over before the look at {ms}");
            watch.saw(asleep.iter().copied().collect(), at(*ms), at(*ms));
            let held: Vec<char> = watch.lasting(at(*ms)).map(|(thread, _)| *thread).collect();
            if !held.is_empty() {
                return Some(held);
            }
        }
        assert!(watch.followed.is_empty(), "still waiting");
        None
    }

    /// `a` waits for a slow disk, and `b` is caught for good before that has
    /// answered.
    #[test]
    fn a_thread_caught_while_another_is_waited_for_is_held() {
        let looks: &[(u64, &[(char, u32)])] = &[
            (0, &[('a', 1)]),
            (100, &[('a', 1), ('b', 1)]),
            (390, &[('a', 1), ('b', 1)]),
            (400, &[('b', 1)]),
            (590, &[('b', 1)]),
            (600, &[('b', 1)]),
        ];
        assert_eq!(watch(looks), Some(vec!['b']));
    }

    /// A sleep that is new in each look is what a busy disk is like, and is
    /// not waited for. With several threads at it one of them may always be
    /// asleep still; that is over soon after the limit.
    #[test]
    fn threads_that_get_their_answers_do_not_hold_a_handoff_up() {
        assert_eq!(watch(&[(0, &[('a', 1)]), (10, &[('a', 2)])]), None);
        assert_eq!(watch(&[(0, &[('a', 1)]), (10, &[('b', 1)])]), None);

        // Each look finds one asleep that the look before has found too.
        let turns: &[(u64, &[(char, u32)])] = &[
            (0, &[('a', 1), ('b', 1)]),
            (100, &[('a', 1), ('b', 2)]),
            (200, &[('a', 2), ('b', 2)]),
            (300, &[('a', 2), ('b', 3)]),
            (400, &[('a', 3), ('b', 3)]),
            (500, &[('a', 3), ('b', 4)]),
            (600, &[('a', 4), ('b', 4)]),
        ];
        assert_eq!(watch(turns), None);
        // Unless it is caught for good by one that began before the limit.
        let mut caught = turns[..5].to_vec();
        caught.push((890, &[('a', 3), ('b', 9)]));
        caught.push((900, &[('a', 3), ('b', 9)]));
        assert_eq!(watch(&caught), Some(vec!['a']));
    }

    /// Without descriptors to look at the threads with, they may be held, and
    /// the handoff cannot go ahead. This has the process to itself, as every
    /// test has: see `scripts/test.sh`.
    #[cfg(target_os = "linux")]
    #[test]
    fn threads_that_cannot_be_looked_at_are_not_taken_for_free() {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limits` is a writable `rlimit`, then a readable one.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits), 0);
            limits.rlim_cur = 64;
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limits), 0);
        }
        let mut all: Vec<std::fs::File> = Vec::new();
        while let Ok(one) = std::fs::File::open("/dev/null") {
            all.push(one);
        }
        // With none left the threads cannot be listed, with one left they can
        // be listed and not looked at.
        for left in [0, 1] {
            let looked = none_after(Duration::ZERO);
            let Err(Unready::Unseen(why)) = looked else {
                panic!("with {left} left: {looked:?}");
            };
            assert_eq!(why.raw_os_error(), Some(libc::EMFILE), "with {left} left");
            all.pop();
        }
        assert_eq!(held_for(Duration::ZERO), [""; 0]);
    }

    /// What says nothing about a thread is an error. What says that there is
    /// none, or that nobody is to know, is not: a daemon on a system without
    /// `/proc`, or with one that is closed to it, can still be replaced.
    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_shortage_keeps_a_thread_from_being_looked_at() {
        let read = |n| threads::unless_short(Err::<(), _>(io::Error::from_raw_os_error(n)));
        for shortage in [libc::EMFILE, libc::ENFILE, libc::ENOMEM] {
            assert_eq!(read(shortage).unwrap_err().raw_os_error(), Some(shortage));
        }
        for none in [libc::ENOENT, libc::ESRCH, libc::EACCES, libc::EPERM] {
            assert_eq!(read(none).unwrap(), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_filesystem_below_dev_is_not_taken_for_a_terminal() {
        let is = |file: &str| threads::is_a_terminal(std::path::Path::new(file));
        for terminal in [
            "/dev/ptmx",
            "/dev/pts/ptmx",
            "/dev/pts/7",
            "/dev/pts/7 (deleted)",
            "/dev/tty",
            "/dev/tty1",
            "/dev/ttyS0",
            "/dev/console",
        ] {
            assert!(is(terminal), "{terminal}");
        }
        for file in [
            "/dev/shm/mnt/project",
            "/dev/shm/tty",
            "/dev/ttys/project",
            "/dev/mapper",
            "/dev",
            "/home/dev/pts/7",
            "/home/me/tty",
        ] {
            assert!(!is(file), "{file}");
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn await_held(path: &std::path::Path) {
        let by = path.to_str().unwrap();
        await_that(|| {
            let asleep = threads::asleep().unwrap();
            asleep.values().any(|sleep| sleep.about() == by)
        });
    }

    #[cfg(target_os = "linux")]
    fn await_that(holds: impl Fn() -> bool) {
        let deadline = Instant::now() + AMPLE;
        while !holds() {
            assert!(Instant::now() < deadline, "never came");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Every way there is to ask about a file is held by one that does not
    /// answer, and named as what it asked about.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_waits_for_a_file_is_held_until_it_is_answered() {
        use std::os::fd::AsRawFd as _;
        let tmp = tempfile::tempdir().unwrap();
        let dir = std::fs::File::open(tmp.path()).unwrap();
        let (dir_fd, here) = (dir.as_raw_fd() as i64, libc::AT_FDCWD as i64);
        let open_it = |path: &std::path::Path| {
            let both_ends = std::fs::File::options().read(true).write(true).open(path);
            both_ends.unwrap()
        };
        type Asks<'a> = &'a dyn Fn(&std::path::Path, i64, *const u8) -> [i64; 4];
        let ways: &[(&str, Asks)] = &[
            ("openat", &|_, _, path| {
                [libc::SYS_openat, here, path as i64, 0]
            }),
            ("openat from a directory", &|_, _, path| {
                // The path past the directory's own, and the slash.
                let name = path.wrapping_add(tmp.path().as_os_str().len() + 1);
                [libc::SYS_openat, dir_fd, name as i64, 0]
            }),
            #[cfg(target_arch = "x86_64")]
            ("open", &|_, _, path| [libc::SYS_open, path as i64, 0, 0]),
            ("read", &|_, open, _| [libc::SYS_read, open, 0, 1]),
        ];
        for (n, (way, asks)) in ways.iter().enumerate() {
            let path = tmp.path().join(format!("unanswered {n}"));
            let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            // A read has it open for itself; an open must find it closed.
            let reads = way.starts_with("read").then(|| open_it(&path));
            let fd = reads.as_ref().map_or(-1, |file| file.as_raw_fd() as i64);
            let [number, a, b, c] = asks(&path, fd, name.as_ptr().cast());
            let is_read = reads.is_some();
            let thread = std::thread::spawn(move || {
                let mut byte = [0u8; 1];
                let b = if is_read { byte.as_mut_ptr() as i64 } else { b };
                // SAFETY: the name, the byte and the descriptors outlive it.
                unsafe { libc::syscall(number, a, b, c) }
            });
            await_held(&path);
            let held = held_for(Duration::from_millis(50));
            assert_eq!(held, [path.to_str().unwrap()], "{way}");

            io::Write::write_all(&mut open_it(&path), b"x").unwrap();
            let got = thread.join().unwrap();
            assert!(got >= 0, "{way}");
            if !is_read {
                unsafe { libc::close(got as libc::c_int) };
            }
            assert_eq!(held_for(AMPLE), [""; 0], "{way}");
        }
    }

    /// A pipe at `path`, with a thread that reads it byte by byte. What is
    /// returned are both ends; `.` is the last byte that is read.
    #[cfg(target_os = "linux")]
    fn read_slowly(path: &std::path::Path) -> std::fs::File {
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let both_ends = std::fs::File::options().read(true).write(true).open(path);
        let both_ends = both_ends.unwrap();
        let mut reads = both_ends.try_clone().unwrap();
        // Nobody waits for it, so that a test that fails is over.
        std::thread::spawn(move || {
            let mut byte = [0u8; 1];
            while byte != *b"." {
                reads.read_exact(&mut byte).unwrap();
            }
        });
        await_held(path);
        both_ends
    }

    /// A long copy sleeps in one call after another, each just like the last,
    /// and each a while.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_gets_its_answers_is_not_held() {
        use std::io::Write as _;
        use std::sync::mpsc::RecvTimeoutError;
        let tmp = tempfile::tempdir().unwrap();
        let mut slow = read_slowly(&tmp.path().join("slow"));
        let (looked, is_over) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let pause = Duration::from_millis(200);
            while is_over.recv_timeout(pause) == Err(RecvTimeoutError::Timeout) {
                slow.write_all(b"x").unwrap();
            }
            slow.write_all(b".").unwrap();
        });
        let held = held_for(Duration::from_secs(5));
        drop(looked);
        assert_eq!(held, [""; 0]);
    }

    /// Nothing is said about a sleep that is over once it has been read: the
    /// thread may have asked about something else since.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_wakes_up_at_the_last_moment_is_not_named() {
        use std::io::Write as _;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("slow");
        let mut slow = read_slowly(&path);
        let asleep = || {
            let asleep = threads::asleep().unwrap();
            let by = path.to_str().unwrap();
            asleep.into_iter().find(|(_, sleep)| sleep.about() == by)
        };
        let (thread, sleep) = asleep().unwrap();
        let named = || asked_in([(&thread, &sleep)].into_iter()).unwrap();
        assert_eq!(named(), [path.to_str().unwrap()]);

        slow.write_all(b"x").unwrap();
        // In the next sleep, about the same file.
        await_that(|| asleep().is_some_and(|(_, next)| next != sleep));
        assert_eq!(named(), [""; 0]);
        slow.write_all(b".").unwrap();
    }

    /// As when git is started in a directory nobody answers about: the program
    /// is held, and what waits for it in the daemon can be ended.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_starts_a_program_is_not_held() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("unanswered");
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (told, its_id) = std::sync::mpsc::channel();
        let starts = std::thread::spawn(move || {
            told.send(unsafe { libc::gettid() }).unwrap();
            // SAFETY: all of it is made here, and outlives the call.
            unsafe {
                let mut actions = std::mem::zeroed();
                libc::posix_spawn_file_actions_init(&mut actions);
                // Before the program runs, its standard input is opened.
                let (from, how) = (name.as_ptr(), libc::O_RDONLY);
                libc::posix_spawn_file_actions_addopen(&mut actions, 0, from, how, 0);
                let (mut child, program) = (0, c"/bin/true".as_ptr());
                let argv = [program.cast_mut(), std::ptr::null_mut()];
                let none = std::ptr::null();
                let args = argv.as_ptr();
                let env = &argv[1];
                let failed = libc::posix_spawn(&mut child, program, &actions, none, args, env);
                assert_eq!(failed, 0);
                libc::posix_spawn_file_actions_destroy(&mut actions);
                libc::waitpid(child, std::ptr::null_mut(), 0);
            }
        });
        let id = its_id.recv().unwrap();
        let status = move || std::fs::read_to_string(format!("/proc/self/task/{id}/status"));
        // PRECONDITION: by its state alone it could be one that waits for a
        // disk.
        await_that(|| status().unwrap().contains("State:\tD"));

        let held = held_for(Duration::from_millis(300));
        let_go(&path, starts);
        assert_eq!(held, [""; 0]);
    }

    /// What cannot be had for a test, as `/proc` puts it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_is_held_or_not_by_what_proc_says_of_it() {
        let sleep = |state: &str, call: Option<String>, times: u32| {
            let status = format!(
                "Name:\ttty7-some-thread\nUmask:\t0002\nState:\t{state}\nTgid:\t1\n\
                 voluntary_ctxt_switches:\t{times}\nnonvoluntary_ctxt_switches:\t0\n"
            );
            threads::Sleep::from(&status, call.as_deref()).unwrap()
        };
        let says = |state, call| sleep(state, call, 7).map(|sleep| sleep.about());
        let in_call = |number: libc::c_long| {
            let args = "0xffffffffffffffff 0x0 0x0 0x0 0x0 0x0";
            Some(format!("{number} {args} 0x7ffe0000 0x7f000000\n"))
        };
        let (asleep, uninterruptible) = ("S (sleeping)", "D (disk sleep)");
        let held = Some("a request of its thread tty7-some-thread".to_string());
        // Memory that is read from a file, and a call that is not in the list.
        let fault = || Some("-1 0x7ffe0000 0x7f000000\n".to_string());
        assert_eq!(says(uninterruptible, fault()), held);
        assert_eq!(says(uninterruptible, in_call(libc::SYS_munmap)), held);
        assert_eq!(says(uninterruptible, None), held);
        assert_eq!(says(uninterruptible, in_call(libc::SYS_clone)), None);
        assert_eq!(says(uninterruptible, in_call(libc::SYS_clone3)), None);
        assert_eq!(says(asleep, in_call(libc::SYS_close)), held);
        assert_eq!(says(asleep, in_call(libc::SYS_futex)), None);
        assert_eq!(says(asleep, in_call(libc::SYS_read)), None, "no such file");
        assert_eq!(says(asleep, None), None);
        assert_eq!(says("R (running)", Some("running\n".into())), None);
        assert_eq!(says("R (running)", in_call(libc::SYS_close)), None);

        let once = sleep(asleep, in_call(libc::SYS_close), 7);
        assert_eq!(once, sleep(asleep, in_call(libc::SYS_close), 7));
        let again = sleep(asleep, in_call(libc::SYS_close), 8);
        assert_ne!(once, again, "it has been awake in between");
    }
}
