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
use std::time::{Duration, Instant};

/// How long to wait before looking at the threads again.
const AGAIN: Duration = Duration::from_millis(10);

/// Waits up to `limit` for the threads a filesystem holds now to have its
/// answer. An error says what those that still wait have asked about.
///
/// With no thread held that is one look, of some milliseconds. A thread that
/// asks after that look is not seen.
pub(crate) fn none_after(limit: Duration) -> Result<(), Vec<String>> {
    let mut held = threads::asleep();
    let deadline = Instant::now() + limit;
    while !held.is_empty() {
        std::thread::sleep(AGAIN);
        let late = Instant::now() >= deadline;
        let now = threads::asleep();
        held.retain(|thread, sleep| now.get(thread) == Some(sleep));
        if late && !held.is_empty() {
            return Err(held.values().map(threads::Sleep::about).collect());
        }
    }
    Ok(())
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
    use super::BTreeMap;
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::FileExt as _;
    use std::path::{Path, PathBuf};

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

    pub(super) fn asleep() -> BTreeMap<u32, Sleep> {
        let threads = match std::fs::read_dir("/proc/self/task") {
            Ok(threads) => threads,
            Err(e) => {
                log::warn!("could not look for threads a filesystem holds: {e}");
                return BTreeMap::new();
            }
        };
        threads
            .flatten()
            .filter_map(|thread| {
                let id = thread.file_name().to_str()?.parse().ok()?;
                Some((id, sleep_of(&thread.path())?))
            })
            .collect()
    }

    /// `None` as well for a thread that has ended, and for this one, which is
    /// awake.
    fn sleep_of(thread: &Path) -> Option<Sleep> {
        let status = std::fs::read(thread.join("status")).ok()?;
        let call = std::fs::read_to_string(thread.join("syscall")).ok();
        Sleep::from(&String::from_utf8_lossy(&status), call.as_deref())
    }

    impl Sleep {
        /// From the `status` and the `syscall` that `/proc` has of a thread;
        /// `None` if it is awake, or sleeps for something else.
        pub(super) fn from(status: &str, call: Option<&str>) -> Option<Self> {
            let field = |name: &str| {
                let of = |line: &str| Some(line.strip_prefix(name)?.trim().to_string());
                status.lines().find_map(of)
            };
            let call = call.and_then(Call::from);
            let held = match (field("State:")?.chars().next()?, &call) {
                ('D', Some(call)) => !call.starts_a_program(),
                // Without the call there is the state alone to go by.
                ('D', None) => true,
                ('S', Some(call)) => call.is_for_the_filesystem(),
                _ => false,
            };
            Some(Self {
                times: field("voluntary_ctxt_switches:")?,
                call,
                name: field("Name:")?,
            })
            .filter(|_| held)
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
        fn is_for_the_filesystem(&self) -> bool {
            self.asks().is_some_and(|asks| {
                asks.iter().all(|arg| match arg {
                    Arg::File(fd) => self.open(*fd).is_some_and(|file| {
                        // Not a socket or a pipe, which have no path, nor a
                        // terminal.
                        file.is_absolute() && !file.starts_with("/dev")
                    }),
                    Arg::Path(_) | Arg::At(..) => true,
                })
            })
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
            let path = |arg: &Arg| match *arg {
                Arg::File(fd) => self.open(fd),
                Arg::Path(at) => self.text(at),
                Arg::At(dir, at) => {
                    let dir = self.open(dir);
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
        fn open(&self, arg: usize) -> Option<PathBuf> {
            let fd = *self.args.get(arg)? as i32;
            std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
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
    use super::BTreeMap;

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

    pub(super) fn asleep() -> BTreeMap<u64, Sleep> {
        let threads = list();
        threads
            .into_iter()
            .filter_map(|thread| Some((thread, sleep_of(thread)?)))
            .collect()
    }

    /// `PROC_PIDLISTTHREADS` of `sys/proc_info.h`, which libc leaves out.
    const LIST_THREADS: libc::c_int = 6;

    fn list() -> Vec<u64> {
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
                let e = std::io::Error::last_os_error();
                log::warn!("could not look for threads a filesystem holds: {e}");
                return Vec::new();
            }
            // Full: there may be more than had room.
            if got < room {
                threads.truncate(got as usize / std::mem::size_of::<u64>());
                return threads;
            }
            threads.resize(threads.len() * 2, 0);
        }
    }

    fn sleep_of(thread: u64) -> Option<Sleep> {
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
        if got != size || info.pth_run_state != libc::TH_STATE_UNINTERRUPTIBLE {
            return None;
        }
        let name = info.pth_name.iter().map(|c| *c as u8);
        let name: Vec<u8> = name.take_while(|byte| *byte != 0).collect();
        Some(Sleep {
            ran: info.pth_user_time + info.pth_system_time,
            name: String::from_utf8_lossy(&name).into_owned(),
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod threads {
    use super::BTreeMap;

    #[derive(PartialEq, Eq)]
    pub(super) struct Sleep;

    impl Sleep {
        pub(super) fn about(&self) -> String {
            String::new()
        }
    }

    pub(super) fn asleep() -> BTreeMap<u32, Sleep> {
        BTreeMap::new()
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
        let mut program = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let program_id = program.id() as libc::pid_t;
        let (_sender, received) = std::sync::mpsc::channel::<()>();
        let byte = || [0u8; 1];
        std::thread::spawn(move || drop(socket.read(&mut byte())));
        std::thread::spawn(move || drop(pipe.read(&mut byte())));
        std::thread::spawn(move || drop(terminal.read(&mut byte())));
        std::thread::spawn(move || received.recv());
        let waits = std::thread::spawn(move || drop(program.wait()));
        std::thread::sleep(Duration::from_millis(50));

        let held = none_after(Duration::from_millis(300));
        unsafe { libc::kill(program_id, libc::SIGKILL) };
        waits.join().unwrap();
        assert_eq!(held, Ok(()));
    }

    #[cfg(target_os = "linux")]
    pub(super) fn await_held(path: &std::path::Path) {
        let by = path.to_str().unwrap();
        let held = || threads::asleep().values().any(|sleep| sleep.about() == by);
        await_that(held);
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
            let held = none_after(Duration::from_millis(50));
            assert_eq!(held, Err(vec![path.to_str().unwrap().into()]), "{way}");

            std::io::Write::write_all(&mut open_it(&path), b"x").unwrap();
            let got = thread.join().unwrap();
            assert!(got >= 0, "{way}");
            if !is_read {
                unsafe { libc::close(got as libc::c_int) };
            }
            assert_eq!(none_after(AMPLE), Ok(()), "{way}");
        }
    }

    /// A long copy sleeps in one call after another, each just like the last,
    /// and each a while.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_that_gets_its_answers_is_not_held() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("slow");
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut slow = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut copies = slow.try_clone().unwrap();
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut byte = [0u8; 1];
                while byte != *b"." {
                    copies.read_exact(&mut byte).unwrap();
                }
            });
            await_held(&path);
            scope.spawn(|| {
                while !over.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                    slow.write_all(b"x").unwrap();
                }
                slow.write_all(b".").unwrap();
            });
            let held = none_after(Duration::from_secs(5));
            over.store(true, Ordering::SeqCst);
            assert_eq!(held, Ok(()));
        });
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

        let held = none_after(Duration::from_millis(300));
        let_go(&path, starts);
        assert_eq!(held, Ok(()));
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
            threads::Sleep::from(&status, call.as_deref())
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
