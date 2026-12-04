//! One server per config directory, decided by the kernel.
//!
//! Two servers against one config dir is not a degraded mode, it is a silent
//! one. They do not fight over both endpoints — they split them. The one that
//! keeps `control.sock` answers `MachineGet` out of its own pane registry,
//! which is empty because the panes are all in the *other* process, so every
//! pane in the machine tree reads as dead. Nothing logs an error; the window
//! just quietly rebuilds every session it was asked to restore.
//!
//! That split was reachable because "is a server already running?" was answered
//! by connecting to its socket and treating one failed connect as proof of
//! death — after which the newcomer unlinked the endpoint and bound its own.
//! A connect can fail for a server that is merely slow to reach `accept`, and
//! the loser of that race never learns it was replaced: it holds a listener on
//! an unlinked path and serves nobody, forever.
//!
//! An advisory lock has no such gap. Holding it is the definition of being the
//! server, the kernel drops it when the holder dies however it dies, and there
//! is no stale state to interpret — which is the property the socket probe
//! could never have.
//!
//! Take it *before* either endpoint. Then a stale endpoint can only ever be
//! removed by a process that already knows it is alone, and the removal is safe
//! by construction rather than by timing.

use std::fs::File;
use std::path::PathBuf;

/// Proof that this process is the server for its config directory.
///
/// Released when dropped, and by the kernel if the process never gets to drop
/// it. Hold it for as long as the server serves.
#[derive(Debug)]
pub struct Singleton {
    _file: File,
}

#[cfg(unix)]
impl Drop for Singleton {
    fn drop(&mut self) {
        HELD.store(-1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The outcome of asking to be the server.
#[derive(Debug)]
pub enum Claim {
    /// This process holds it. Serve.
    Held(Singleton),
    /// Another live server holds it. Stand down and talk to that one.
    Taken,
    /// The lock could not be evaluated (no config dir, unwritable path). The
    /// caller carries on unprotected rather than refusing to start: a server
    /// that will not run is worse than one that might race.
    Unavailable(String),
}

fn lock_path() -> Option<PathBuf> {
    crate::core::config::config_path("daemon.lock")
}

/// The descriptor the seat is held on, for the one caller that needs it after
/// the fact: a handoff, which has to pass it to the image it is becoming.
///
/// Recorded rather than threaded through because the seat is deliberately owned
/// by `run_daemon`'s stack frame — it is released when the server stops serving,
/// and that is the property worth keeping. `-1` means no seat is held.
#[cfg(unix)]
static HELD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
pub fn held_fd() -> Option<std::os::fd::RawFd> {
    match HELD.load(std::sync::atomic::Ordering::Relaxed) {
        -1 => None,
        fd => Some(fd),
    }
}

#[cfg(unix)]
fn note_held(file: &File) {
    HELD.store(
        std::os::fd::AsRawFd::as_raw_fd(file),
        std::sync::atomic::Ordering::Relaxed,
    );
}

#[cfg(not(unix))]
fn note_held(_file: &File) {}

/// Take back a seat this process never gave up.
///
/// After `execve` the lock is still held — by this process, which is the same
/// process, wearing a new program. Calling [`claim`] here would open the file a
/// second time and ask the kernel for a lock the first descriptor still has, be
/// told `Taken`, and stand down in favour of itself: the one way to end up with
/// no daemon at all is to be too careful here.
///
/// # Safety
///
/// `fd` must be an open descriptor on the lock file, inherited across the exec
/// and not owned by anything else.
#[cfg(unix)]
pub unsafe fn adopt(fd: std::os::fd::RawFd) -> Singleton {
    // The exec this descriptor crossed required stripping close-on-exec; put it
    // back before anything is spawned. A child inheriting the seat holds the
    // flock as long as it lives — an ssh transport that outlives a killed
    // daemon would then keep every future daemon standing down in favour of a
    // process that is not serving anyone.
    if let Err(e) = crate::daemon::handoff::close_on_exec_again(fd) {
        log::warn!("could not restore close-on-exec on the seat descriptor {fd}: {e}");
    }
    let file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    note_held(&file);
    // The exec kept the pid, so this rewrites the same number — done anyway,
    // so the recorded pid stays an invariant of holding the seat rather than
    // a property of how the seat was acquired.
    record_holder_pid(&file);
    Singleton { _file: file }
}

/// Claims the right to be this machine's server.
pub fn claim() -> Claim {
    let Some(path) = lock_path() else {
        return Claim::Unavailable("no config directory".into());
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match open_exclusive(&path) {
        Ok(Some(file)) => {
            note_held(&file);
            record_holder_pid(&file);
            Claim::Held(Singleton { _file: file })
        }
        Ok(None) => Claim::Taken,
        Err(e) => Claim::Unavailable(format!("{} could not be locked: {e}", path.display())),
    }
}

/// Writes this process's pid into the lock file it holds.
///
/// The lock file is the one name for the server that nothing ever deletes, so
/// the pid in it is the handle of last resort: a daemon that unlinked its
/// endpoint and lost its pidfile (#667) is otherwise unfindable — `flock` can
/// say the seat is taken but not by whom — and every later launch stands down
/// against a process nobody can name or reap.
fn record_holder_pid(file: &File) {
    use std::io::{Seek as _, Write as _};

    let mut f = file;
    let write = file
        .set_len(0)
        .and_then(|()| f.seek(std::io::SeekFrom::Start(0)))
        .and_then(|_| f.write_all(std::process::id().to_string().as_bytes()))
        .and_then(|()| f.sync_data());
    if let Err(e) = write {
        log::warn!("could not record this server's pid in its lock file: {e}");
    }
}

/// Who holds this config directory's server seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seat {
    /// Nobody: no server serves this directory.
    Free,
    /// This process holds it, as far as the kernel can say: the seat is held
    /// and the process has this directory's lock file open. See [`seat`].
    HeldBy(u32),
    /// It is held, by a process none of the records name — or the question
    /// could not be put. Nothing can be done to it safely.
    HeldByUnnamed,
}

/// Who holds this config directory's server seat.
///
/// A pid written down is not proof. The lock file says who claimed the seat
/// last, but only builds since 2026-08-17 write it, so a daemon of an older
/// build can hold the seat over a number left by whoever held it before —
/// and the OS may since have given that number to another directory's
/// daemon, which is called `tty7-server` too. A daemon that has only just
/// claimed has not written its pid yet. The pidfile is staler still. So each
/// number on record is a candidate only, and the holder is the candidate
/// that has this directory's lock file open while the seat is held: a
/// daemon of this directory holds it open for as long as it serves, and
/// anything else only for a moment (a probe like this one, a claim that
/// failed). On Linux the kernel's own table of `flock` locks, `/proc/locks`,
/// says who holds the lock, and where it lists a holder at all, only that
/// holder is a candidate.
///
/// Probing takes the lock for a moment when it turns out to be free, so a
/// server claiming in exactly that window is told `Taken` and stands down.
/// On the reap paths a spawn follows and serves instead, so the outcome is
/// the same either way; on the error-message paths nothing follows, and a
/// claimant colliding with the probe would be lost — accepted, because that
/// claimant is a stray arriving microseconds after its launcher already gave
/// up a multi-second wait on it.
#[cfg(unix)]
pub fn seat() -> Seat {
    seat_among(&[])
}

/// [`seat`], with `known` as candidates besides the ones on record: pids the
/// caller found holding the seat earlier, whose records may since be gone.
#[cfg(unix)]
pub fn seat_among(known: &[u32]) -> Seat {
    use std::os::unix::io::AsRawFd as _;

    let Some(path) = lock_path() else {
        return Seat::Free;
    };
    // No `create`: a lock file that does not exist has never had a holder.
    // One that exists and cannot be opened may well have one.
    let file = match File::options().read(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Seat::Free,
        Err(_) => return Seat::HeldByUnnamed,
    };
    loop {
        // LOCK_SH is enough to conflict with a holder's LOCK_EX while keeping
        // the probe as weak as possible.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return Seat::Free;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EWOULDBLOCK) => break,
            Some(libc::EINTR) => continue,
            _ => return Seat::HeldByUnnamed,
        }
    }
    let me = std::process::id();
    // This process has the file open too, to probe it; it holds the seat
    // only if it claimed it.
    if held_fd().is_some() {
        return Seat::HeldBy(me);
    }
    let Ok(lock) = file.metadata() else {
        return Seat::HeldByUnnamed;
    };
    let mut asked = Vec::new();
    for pid in candidates(known, &path, &lock) {
        if pid <= 1 || pid == me || asked.contains(&pid) {
            continue;
        }
        asked.push(pid);
        if holds_open(pid, &lock) == Some(true) {
            return Seat::HeldBy(pid);
        }
    }
    Seat::HeldByUnnamed
}

/// The pid of the process holding this config dir's server seat ([`seat`]),
/// or `None` when the seat is free or its holder cannot be named.
#[cfg(unix)]
pub fn holder_pid() -> Option<u32> {
    match seat() {
        Seat::HeldBy(pid) => Some(pid),
        Seat::Free | Seat::HeldByUnnamed => None,
    }
}

/// Run `cleanup` while the seat is free, and keep it free until `cleanup` is
/// done: for removing what a daemon that is gone left behind. A daemon claims
/// the seat before it writes anything, so nothing `cleanup` finds can belong
/// to a daemon that is serving, and none can claim the seat and write
/// meanwhile — it is told `Taken` instead, as by any probe. `None`, without
/// running `cleanup`, when the seat is held, or is still held after
/// [`SEAT_RELEASE_GRACE`]: a seat whose holder has just died is not free the
/// same instant (see [`clear_record_if_free`]).
///
/// Held shared, like the probe in [`seat_among`], so that `/proc/locks` never
/// lists a cleaner as the seat's holder. `cleanup` is given the lock file,
/// open for writing.
#[cfg(unix)]
pub fn with_seat_free<R>(cleanup: impl FnOnce(&File) -> R) -> Option<R> {
    use std::os::unix::io::AsRawFd as _;

    let path = lock_path()?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .ok()?;
    let deadline = std::time::Instant::now() + SEAT_RELEASE_GRACE;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            let done = cleanup(&file);
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return Some(done);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) if std::time::Instant::now() < deadline => {
                std::thread::sleep(RETRY_INTERVAL);
            }
            _ => return None,
        }
    }
}

/// The pids that might be holding the lock at `path`, best first: the
/// holders the kernel lists, where it lists any, and otherwise `known` and
/// the records.
#[cfg(unix)]
fn candidates(known: &[u32], path: &std::path::Path, lock: &std::fs::Metadata) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    if let Some(holders) = flock_holders(lock)
        && !holders.is_empty()
    {
        // A pid of 0 is a holder this pid namespace cannot see: listed, so
        // no record is to be believed over it, and not nameable.
        return holders;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = lock;
    let mut pids = known.to_vec();
    // Every holder writes its pid here the moment it claims (since
    // 2026-08-17); see `record_holder_pid`.
    if let Some(pid) = std::fs::read_to_string(path)
        .ok()
        .and_then(|contents| contents.trim().parse::<u32>().ok())
    {
        pids.push(pid);
    }
    pids.extend(crate::daemon::pidfile::read());
    pids
}

/// Whether `/proc` shows this process's own pid namespace. A container can
/// mount an ancestor's `/proc`, and then a pid read there names another
/// process than the one the same number reaches with `kill`.
#[cfg(target_os = "linux")]
fn proc_is_ours() -> bool {
    std::fs::read_link("/proc/self")
        .ok()
        .and_then(|link| link.to_str()?.parse::<u32>().ok())
        == Some(std::process::id())
}

/// The pids `/proc/locks` lists as holding an exclusive `flock` on the file
/// `lock` describes: `<n>: FLOCK  ADVISORY  WRITE <pid> <major>:<minor>:<inode> 0 EOF`,
/// the device numbers in hex. A line with `->` after the ordinal is a request
/// waiting for the lock, not one holding it, and does not match. Where the
/// kernel and `stat` disagree on a file's device (btrfs subvolumes), nothing
/// matches, and the other candidates are all there is. `None` when the
/// table cannot be read, or is not this pid namespace's.
#[cfg(target_os = "linux")]
fn flock_holders(lock: &std::fs::Metadata) -> Option<Vec<u32>> {
    use std::os::unix::fs::MetadataExt as _;

    if !proc_is_ours() {
        return None;
    }
    let table = std::fs::read_to_string("/proc/locks").ok()?;
    let file = format!(
        "{:02x}:{:02x}:{}",
        libc::major(lock.dev()),
        libc::minor(lock.dev()),
        lock.ino()
    );
    table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            let (kind, _, mode) = (fields.next()?, fields.next()?, fields.next()?);
            let pid = fields.next()?.parse::<u32>().ok()?;
            (kind == "FLOCK" && mode == "WRITE" && fields.next()? == file).then_some(pid)
        })
        .collect::<Vec<_>>()
        .into()
}

/// Whether `pid` has the file `lock` describes open: `None` when that cannot
/// be found out (the process is gone, or is not this user's).
#[cfg(target_os = "linux")]
fn holds_open(pid: u32, lock: &std::fs::Metadata) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;

    if !proc_is_ours() {
        return None;
    }
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(fds.flatten().any(|fd| {
        // Follows the link to the open file itself, which is there to stat
        // even if its name has since been unlinked.
        std::fs::metadata(fd.path()).is_ok_and(|m| m.dev() == lock.dev() && m.ino() == lock.ino())
    }))
}

/// [`holds_open`] through libproc, which is what `lsof` asks on macOS.
#[cfg(target_os = "macos")]
fn holds_open(pid: u32, lock: &std::fs::Metadata) -> Option<bool> {
    use std::os::unix::fs::MetadataExt as _;

    /// `struct proc_fileinfo` and `struct vnode_fdinfo` from
    /// `<sys/proc_info.h>`, which the libc crate does not carry.
    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: libc::off_t,
        fi_type: i32,
        fi_guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfo {
        pfi: ProcFileInfo,
        pvi: libc::vnode_info,
    }
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;

    let pid = libc::c_int::try_from(pid).ok()?;
    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    let size =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if size <= 0 {
        return None;
    }
    // Room for a few opened since the size was asked.
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(size as usize / entry + 16);
    let filled = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.capacity() * entry) as libc::c_int,
        )
    };
    if filled <= 0 {
        return None;
    }
    unsafe { fds.set_len((filled as usize / entry).min(fds.capacity())) };
    Some(fds.iter().any(|fd| {
        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
            return false;
        }
        let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
        let got = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEINFO,
                (&raw mut info).cast(),
                std::mem::size_of::<VnodeFdInfo>() as libc::c_int,
            )
        };
        got as usize == std::mem::size_of::<VnodeFdInfo>()
            && info.pvi.vi_stat.vst_dev == lock.dev() as u32
            && info.pvi.vi_stat.vst_ino == lock.ino()
    }))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn holds_open(_pid: u32, _lock: &std::fs::Metadata) -> Option<bool> {
    None
}

/// Truncates the recorded pid — only when nobody holds the seat.
///
/// For the reap, after it confirms the recorded process is gone: the content
/// would otherwise keep naming the dead holder forever, and a later
/// pre-recording build holding the seat over it would make that number — by
/// then possibly reused for an unrelated process — read as the holder. A
/// claim that lands before this does wins the flock, and the truncation is
/// skipped rather than erasing the new holder's record.
///
/// Like [`holder_pid`]'s probe, this holds the lock for a moment, so a claim
/// colliding with it is told `Taken` — accepted for the same reason: every
/// caller is a reap that has just confirmed the seat's holder dead, and a
/// spawn follows on each of those paths.
///
/// It waits [`SEAT_RELEASE_GRACE`] for the seat rather than reading one
/// `EWOULDBLOCK` as "still held", because a seat whose holder has just died is
/// not free the same instant the reap sees the death. The kernel releases the
/// lock while tearing the process down, and any descriptor a `fork` in that
/// process left behind — every `Command::spawn` duplicates them, and BSD
/// `flock` counts an inherited descriptor as another reference to the one lock
/// rather than a second lock — keeps it referenced until that child execs.
/// Giving up on the first refusal left the dead holder's pid in the file for
/// good: nothing revisits it, and the next pre-recording build to hold the
/// seat would make that number — by then possibly reused — read as the holder.
/// The same patience `a_reference_a_forking_neighbour_left_behind_does_not_lose_the_seat`
/// records for the claim side.
#[cfg(unix)]
pub fn clear_record_if_free() {
    // A live holder that outlasts the grace keeps its record, which is the
    // whole point of asking the kernel rather than the caller.
    let _ = with_seat_free(|file| file.set_len(0));
}

/// How long the seat gets to come back after its holder was confirmed dead.
/// Long enough for a teardown and a neighbour's `fork`/`exec` window, short
/// enough to sit on a reap path that runs before the first window exists.
#[cfg(unix)]
const SEAT_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(unix)]
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

#[cfg(not(unix))]
pub fn clear_record_if_free() {}

/// The Windows seat is `share_mode(0)`: while it is held the file cannot even
/// be opened to read a pid out of, so this cannot tell, and says `Free`. The
/// Windows reap therefore still has only the pidfile to act on — a
/// seat-holding survivor whose pidfile is gone stays unfindable there, so the
/// #667 recovery is unix-only for now.
#[cfg(not(unix))]
pub fn seat() -> Seat {
    Seat::Free
}

#[cfg(not(unix))]
pub fn holder_pid() -> Option<u32> {
    None
}

#[cfg(not(unix))]
pub fn seat_among(_known: &[u32]) -> Seat {
    Seat::Free
}

/// `Ok(Some(file))` when the lock is ours, `Ok(None)` when someone else holds
/// it, `Err` when the question could not be put to the kernel at all.
#[cfg(unix)]
fn open_exclusive(path: &std::path::Path) -> std::io::Result<Option<File>> {
    use std::os::unix::io::AsRawFd as _;

    let file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    loop {
        // LOCK_NB so a running server answers "taken" instead of parking this
        // process on a lock it will hold until it exits.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(file));
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(None),
            // A signal arriving mid-call says nothing about the lock. Reporting
            // it as "could not be evaluated" would start a second server beside
            // the first — the split machine this module exists to prevent —
            // for no better reason than a `SIGCHLD` landing at the wrong
            // microsecond.
            Some(libc::EINTR) => continue,
            _ => return Err(e),
        }
    }
}

#[cfg(windows)]
fn open_exclusive(path: &std::path::Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt as _;

    // share_mode(0) is the whole mechanism: the file stays open for as long as
    // the server runs, and every other open of it fails until this handle is
    // closed — by `drop`, or by Windows when the process ends.
    match File::options()
        .create(true)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(32) => Ok(None), // ERROR_SHARING_VIOLATION
        Err(e) => Err(e),
    }
}

#[cfg(not(any(unix, windows)))]
fn open_exclusive(_path: &std::path::Path) -> std::io::Result<Option<File>> {
    // No lock primitive here. `Ok(None)` would read as "taken" and stop the
    // server from ever starting; not being able to ask is `Unavailable`.
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no single-server lock on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `set_config_dir` is process-wide, so these cases cannot run beside each
    /// other: one would be claiming the very seat the other is asserting is
    /// free, and which failed would depend on the scheduler.
    static CONFIG_DIR: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn pin_dir(name: &str) -> (PathBuf, std::sync::MutexGuard<'static, ()>) {
        let guard = CONFIG_DIR.lock().unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("tty7-singleton-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        crate::core::config::set_config_dir(dir);
        // `set_config_dir` is first-wins, so the directory in force may be one
        // an earlier test in this process pinned. Hand back the one the seat
        // will actually be taken in — a case that writes to the directory it
        // asked for instead would be testing a file nothing ever reads.
        let path = lock_path().expect("a config directory is pinned");
        let dir = path.parent().expect("the lock lives in a directory");
        (dir.to_path_buf(), guard)
    }

    /// [`claim`], allowing for a seat some neighbour is still holding a
    /// reference to.
    ///
    /// A `Command::spawn` anywhere in this process forks every descriptor this
    /// one has open, and BSD `flock` counts an inherited descriptor as another
    /// reference to the same lock rather than a second lock — so between a
    /// neighbour's `fork` and its `exec`, a seat this thread has already
    /// dropped still reads as taken. The suite forks constantly. What these
    /// cases are about is that the seat comes back, not the microsecond it
    /// comes back in.
    fn claim_within(patience: std::time::Duration) -> Claim {
        let deadline = std::time::Instant::now() + patience;
        loop {
            match claim() {
                Claim::Taken if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                other => return other,
            }
        }
    }

    const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);

    #[test]
    fn the_second_claim_is_refused_while_the_first_is_held() {
        let _pinned = pin_dir("basic");
        let first = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the first claim must be granted, got {other:?}"),
        };
        assert!(
            matches!(claim(), Claim::Taken),
            "a second server must be told the seat is taken, not race for the endpoints"
        );
        drop(first);
        assert!(
            matches!(claim_within(PATIENCE), Claim::Held(_)),
            "releasing it hands the seat to the next server — no stale file to interpret"
        );
    }

    /// A neighbour that forks while the seat is held keeps the seat alive past
    /// the holder's `drop`, and this suite forks constantly.
    #[cfg(unix)]
    #[test]
    fn a_reference_a_forking_neighbour_left_behind_does_not_lose_the_seat() {
        let _pinned = pin_dir("inherited");
        let seat = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the first claim must be granted, got {other:?}"),
        };
        // What a `Command::spawn` on another thread does to this descriptor
        // between `fork` and `exec`, done deterministically: BSD `flock` counts
        // an inherited descriptor as a second reference to one lock, not a
        // second lock, so the seat is not free the instant this process drops
        // it.
        // CLOEXEC: a plain `dup` leaks into any child a parallel test spawns
        // meanwhile, which then holds the seat for its whole life.
        let inherited = unsafe {
            libc::fcntl(
                held_fd().expect("the seat records its descriptor"),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        assert!(inherited >= 0, "dup the seat descriptor");
        drop(seat);
        let released = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            unsafe { libc::close(inherited) };
        });
        let again = claim_within(PATIENCE);
        // Joined before the assertion so a failure leaves nothing referencing
        // the seat for the next case to trip over.
        released.join().expect("the reference is let go");
        assert!(
            matches!(again, Claim::Held(_)),
            "the seat comes back once the last reference to it is gone, got {again:?}"
        );
    }

    /// The pid in the lock file is the reap's handle of last resort (#667):
    /// held means it names the holder, free means it names nobody.
    #[cfg(unix)]
    #[test]
    fn the_held_seat_names_its_holder_and_a_free_seat_names_nobody() {
        let (dir, _guard) = pin_dir("holder-pid");
        let seat = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the claim must be granted, got {other:?}"),
        };
        assert_eq!(
            std::fs::read_to_string(dir.join("daemon.lock"))
                .unwrap()
                .trim(),
            std::process::id().to_string(),
            "claiming records the holder's pid in the lock file"
        );
        assert_eq!(
            holder_pid(),
            Some(std::process::id()),
            "while the seat is held, the probe names the holder"
        );
        drop(seat);
        // A forked neighbour can keep the released seat referenced for a
        // moment (see `claim_within`); what matters is that the answer
        // becomes "nobody", not the microsecond it does.
        let deadline = std::time::Instant::now() + PATIENCE;
        while holder_pid().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "a released seat must stop naming a holder"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Clearing the record is fenced by the seat itself: a live holder's pid
    /// must survive it, a dead holder's must not — stale content is what
    /// could one day send a reap after a reused pid.
    #[cfg(unix)]
    #[test]
    fn clearing_the_record_spares_a_live_holder_and_erases_a_dead_one() {
        let (dir, _guard) = pin_dir("clear-record");
        let path = dir.join("daemon.lock");
        let seat = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the claim must be granted, got {other:?}"),
        };
        clear_record_if_free();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().trim(),
            std::process::id().to_string(),
            "a held seat's record must survive the clear"
        );
        drop(seat);
        // A forked neighbour can keep the seat referenced briefly; keep
        // asking until the clear lands.
        let deadline = std::time::Instant::now() + PATIENCE;
        loop {
            clear_record_if_free();
            if std::fs::read_to_string(&path).unwrap().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a free seat's stale record must be cleared"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// The reap's half of the patience the claim side already has: a seat
    /// whose holder has just been killed is not free the same instant the
    /// reap sees the death, and one refusal used to end the attempt for good
    /// — nothing revisits the file, so the dead holder's pid stayed in it.
    ///
    /// The 50ms reference here is what a `Command::spawn` on another thread
    /// does between `fork` and `exec`, done deterministically; a real teardown
    /// spends the same kind of moment releasing the descriptor.
    #[cfg(unix)]
    #[test]
    fn clearing_the_record_waits_out_a_seat_that_is_about_to_come_back() {
        let (dir, _guard) = pin_dir("clear-waits");
        let path = dir.join("daemon.lock");
        let seat = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the claim must be granted, got {other:?}"),
        };
        // CLOEXEC: a plain `dup` leaks into any child a parallel test spawns
        // meanwhile, which then holds the seat for its whole life.
        let inherited = unsafe {
            libc::fcntl(
                held_fd().expect("the seat records its descriptor"),
                libc::F_DUPFD_CLOEXEC,
                0,
            )
        };
        assert!(inherited >= 0, "dup the seat descriptor");
        drop(seat);
        let released = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            unsafe { libc::close(inherited) };
        });
        // One call, no retry loop of its own: waiting is the function's job.
        clear_record_if_free();
        let cleared = std::fs::read_to_string(&path).unwrap();
        released.join().expect("the reference is let go");
        assert_eq!(
            cleared, "",
            "a record whose seat comes back within the grace must be cleared"
        );
    }

    /// Another process, forked off this one: it holds the seat at `lock`,
    /// or waits for it, or merely lives, until dropped. Forked rather than
    /// run, so the suite needs no `flock(1)`, which macOS lacks; the child
    /// calls nothing but what is safe after a `fork` in a threaded process.
    ///
    /// Fork these before this process opens the lock file itself: a child
    /// inherits every descriptor open here, and one on the lock file would
    /// make it a process that has the file open.
    #[cfg(unix)]
    struct Elsewhere {
        pid: libc::pid_t,
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq)]
    enum Doing {
        Living,
        Holding,
        Waiting,
    }

    #[cfg(unix)]
    impl Elsewhere {
        fn start(lock: &std::path::Path, doing: Doing) -> Elsewhere {
            use std::os::unix::ffi::OsStrExt as _;

            // Everything the child needs, made before the fork: it must not
            // allocate.
            let path = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
            let mut ready = [0; 2];
            assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0, "a pipe");
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork");
            if pid == 0 {
                unsafe {
                    if doing != Doing::Living {
                        let fd = libc::open(path.as_ptr(), libc::O_RDONLY);
                        if fd < 0 {
                            libc::_exit(2);
                        }
                        if doing == Doing::Waiting {
                            libc::write(ready[1], b"w".as_ptr().cast(), 1);
                        }
                        // Blocking for the holder too: a seat a forked
                        // neighbour still references comes back shortly.
                        if libc::flock(fd, libc::LOCK_EX) != 0 {
                            libc::_exit(3);
                        }
                    }
                    if doing != Doing::Waiting {
                        libc::write(ready[1], b"r".as_ptr().cast(), 1);
                    }
                    loop {
                        libc::pause();
                    }
                }
            }
            let elsewhere = Elsewhere { pid };
            let mut byte = 0u8;
            let got = unsafe {
                libc::close(ready[1]);
                let got = libc::read(ready[0], (&raw mut byte).cast(), 1);
                libc::close(ready[0]);
                got
            };
            assert_eq!(got, 1, "the child got as far as it was told to go");
            elsewhere
        }

        fn pid(&self) -> u32 {
            self.pid as u32
        }
    }

    #[cfg(unix)]
    impl Drop for Elsewhere {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.pid, libc::SIGKILL);
                libc::waitpid(self.pid, std::ptr::null_mut(), 0);
            }
        }
    }

    /// A pid written down is a candidate, never the answer. A record naming a
    /// live process that does not have the lock file open — another
    /// directory's daemon, or whatever the OS gave the number to since — is
    /// passed over. Taking it for the holder is what would send a stop's
    /// reap after a process of another directory.
    #[cfg(unix)]
    #[test]
    fn a_record_naming_a_process_without_the_lock_open_is_not_the_holder() {
        let (dir, _guard) = pin_dir("stale-record");
        let path = dir.join("daemon.lock");
        std::fs::write(&path, b"").unwrap();
        let bystander = Elsewhere::start(&path, Doing::Living);
        let holder = Elsewhere::start(&path, Doing::Holding);
        // Written over the holder's lock, as an older build that never
        // records itself leaves it: naming whoever held the seat before.
        std::fs::write(&path, bystander.pid().to_string()).unwrap();

        let seat = seat();
        assert_ne!(
            seat,
            Seat::HeldBy(bystander.pid()),
            "a live process is not the holder for being named"
        );
        // Where the kernel's own table lists the holder, it names it; where
        // it does not, nothing on record names it, and that is all that can
        // be said.
        let expected = if kernel_lists_a_holder(&path) {
            Seat::HeldBy(holder.pid())
        } else {
            Seat::HeldByUnnamed
        };
        assert_eq!(seat, expected);
        drop(holder);
        drop(bystander);
    }

    /// The other half: a record naming the process that has the lock file
    /// open while the seat is held names the holder — on macOS through
    /// libproc, which no other test reaches.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_record_naming_a_process_with_the_lock_open_is_the_holder() {
        let (dir, _guard) = pin_dir("named-record");
        let path = dir.join("daemon.lock");
        std::fs::write(&path, b"").unwrap();
        let holder = Elsewhere::start(&path, Doing::Holding);
        std::fs::write(&path, holder.pid().to_string()).unwrap();
        assert_eq!(seat(), Seat::HeldBy(holder.pid()));
        assert_eq!(holder_pid(), Some(holder.pid()));
        drop(holder);
    }

    /// `/proc/locks` names the holder with nothing written down at all — and
    /// only the holder: a process queued for the lock has the file open too,
    /// and its line differs by a `->` alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_names_the_holder_and_not_a_process_waiting_for_it() {
        let (dir, _guard) = pin_dir("proc-locks");
        let path = dir.join("daemon.lock");
        std::fs::write(&path, b"").unwrap();
        let holder = Elsewhere::start(&path, Doing::Holding);
        let waiter = Elsewhere::start(&path, Doing::Waiting);
        let lock = std::fs::metadata(&path).unwrap();
        // The waiter said so just before it asked; the kernel lists it once
        // it is queued.
        let deadline = std::time::Instant::now() + PATIENCE;
        while !std::fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| {
                line.contains("->")
                    && line
                        .split_whitespace()
                        .any(|f| f == waiter.pid().to_string())
            })
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the waiter never queued"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(flock_holders(&lock), Some(vec![holder.pid()]));
        // Even with the waiter on record, the kernel's word comes first.
        std::fs::write(&path, waiter.pid().to_string()).unwrap();
        assert_eq!(seat(), Seat::HeldBy(holder.pid()));
        drop(waiter);
        drop(holder);
    }

    /// The test `seat` puts to every candidate, against this process's own
    /// descriptors, a file it does not have open, and a process that is gone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn holds_open_tells_an_open_file_from_a_closed_one_and_a_gone_process() {
        let dir = tempfile::TempDir::new().unwrap();
        let open = std::fs::File::create(dir.path().join("open")).unwrap();
        std::fs::write(dir.path().join("closed"), b"").unwrap();
        let closed = std::fs::metadata(dir.path().join("closed")).unwrap();
        let me = std::process::id();
        assert_eq!(holds_open(me, &open.metadata().unwrap()), Some(true));
        assert_eq!(holds_open(me, &closed), Some(false));
        let gone = Elsewhere::start(&dir.path().join("closed"), Doing::Living);
        let pid = gone.pid();
        drop(gone);
        assert_eq!(holds_open(pid, &closed), None);
    }

    /// Whether the kernel's lock table lists a holder of `path` that this
    /// process can read. Not on macOS, and not on a Linux whose `/proc`
    /// belongs to another pid namespace or whose filesystem reports another
    /// device to `stat` than the table prints (a btrfs subvolume): there the
    /// holder can only be named from a record or from what the caller knows.
    #[cfg(unix)]
    fn kernel_lists_a_holder(path: &std::path::Path) -> bool {
        #[cfg(target_os = "linux")]
        {
            std::fs::metadata(path)
                .ok()
                .and_then(|lock| flock_holders(&lock))
                .is_some_and(|holders| !holders.is_empty())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            false
        }
    }

    /// A holder the caller found earlier stays nameable once every record
    /// of it is gone. That is what lets a stop that found its daemon by the
    /// pidfile still reap it after the daemon removed the pidfile on its way
    /// out and then hung (as builds that record nothing in the lock file do).
    /// A pid the caller passes is a candidate like any other, though: one
    /// that does not have the lock file open is not named.
    #[cfg(unix)]
    #[test]
    fn a_holder_found_earlier_is_still_named_once_its_records_are_gone() {
        let (dir, _guard) = pin_dir("known-holder");
        let path = dir.join("daemon.lock");
        std::fs::write(&path, b"").unwrap();
        let bystander = Elsewhere::start(&path, Doing::Living);
        let holder = Elsewhere::start(&path, Doing::Holding);
        // Nothing on record: the lock file is empty and no pidfile was
        // written.
        assert_eq!(seat_among(&[holder.pid()]), Seat::HeldBy(holder.pid()));
        assert_ne!(
            seat_among(&[bystander.pid()]),
            Seat::HeldBy(bystander.pid()),
            "a pid the caller knows is not the holder for being known"
        );
        let unprompted = if kernel_lists_a_holder(&path) {
            Seat::HeldBy(holder.pid())
        } else {
            Seat::HeldByUnnamed
        };
        assert_eq!(seat(), unprompted);
        drop(holder);
        drop(bystander);
    }

    /// What a reap removes once its daemon is gone, it removes under the
    /// free seat, and holds the seat free meanwhile: nothing runs while the
    /// seat is held, and a claim made in the middle is told `Taken`. A daemon
    /// cannot claim the seat in that moment and have its fresh records or its
    /// endpoint removed from under it.
    #[cfg(unix)]
    #[test]
    fn cleanup_runs_only_on_a_free_seat_and_keeps_it_free_meanwhile() {
        let (_dir, _guard) = pin_dir("seat-free");
        let seat = match claim_within(PATIENCE) {
            Claim::Held(s) => s,
            other => panic!("the claim must be granted, got {other:?}"),
        };
        let mut ran = false;
        assert_eq!(with_seat_free(|_| ran = true), None);
        assert!(!ran, "nothing is cleaned up while the seat is held");
        drop(seat);
        // A forked neighbour can keep the released seat referenced past the
        // grace (see `claim_within`).
        let deadline = std::time::Instant::now() + PATIENCE;
        let meanwhile = loop {
            if let Some(meanwhile) = with_seat_free(|_| claim()) {
                break meanwhile;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a released seat must come free for the cleanup"
            );
        };
        assert!(
            matches!(meanwhile, Claim::Taken),
            "a claim during the cleanup must be refused, got {meanwhile:?}"
        );
        assert!(
            matches!(claim_within(PATIENCE), Claim::Held(_)),
            "the seat is free again once the cleanup is done"
        );
    }

    /// A lock file that cannot be opened is not a free seat: it may well have
    /// a holder. Reading it as free is what let a stop remove a live daemon's
    /// endpoint and report success.
    #[cfg(unix)]
    #[test]
    fn a_lock_file_that_cannot_be_opened_is_held_by_someone_unnamed() {
        use std::os::unix::fs::PermissionsExt as _;

        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root opens the lock file whatever its mode");
            return;
        }
        let (dir, _guard) = pin_dir("unopenable");
        let path = dir.join("daemon.lock");
        std::fs::write(&path, b"4242").unwrap();

        struct Readable<'a>(&'a std::path::Path);
        impl Drop for Readable<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o600));
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = Readable(&path);
        assert_eq!(seat(), Seat::HeldByUnnamed);
        assert_eq!(
            with_seat_free(|lock| lock.set_len(0).is_ok()),
            None,
            "nothing is cleaned up under a seat that cannot be asked about"
        );
        drop(readable);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4242");
    }

    /// The pid namespace check that every `/proc` lookup depends on, in the
    /// ordinary case: this process's own `/proc`.
    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_sees_its_own_proc() {
        assert!(proc_is_ours());
    }

    #[test]
    fn a_lock_left_behind_by_a_dead_holder_is_claimable() {
        let (dir, _guard) = pin_dir("stale");
        let path = dir.join("daemon.lock");
        // The file surviving is exactly what a killed server leaves. It must
        // not read as "taken" — that was the old socket probe's failure mode,
        // in reverse.
        std::fs::write(&path, b"").unwrap();
        assert!(
            matches!(claim_within(PATIENCE), Claim::Held(_)),
            "an unlocked file is not a holder, however it came to exist"
        );
    }
}
