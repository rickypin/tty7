//! A mount whose server can stop answering, seen by one process alone.
//!
//! A network mount whose server is gone cannot be had for a test, but a FUSE
//! one with no more than a few answers can, and a thread that asks it
//! something is past any signal just the same once the request has been read.
//! It is mounted in a user and a mount namespace of the process that is to see
//! it, so it needs no privileges, and nobody else ever sees it. The requests
//! come here, over a descriptor that process sends back.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Where the process that mounts has its descriptor, for the mount's options
/// to be written down before it forks.
const FUSE_FD: RawFd = 200;

/// Any path in it is a directory with nothing in it, until it falls silent.
/// Dropped, it is gone, and every request that waited for an answer fails.
pub struct SilentMount {
    state: Arc<State>,
    server: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct State {
    silent: AtomicBool,
    unanswered: AtomicUsize,
    over: AtomicBool,
}

/// Has the process `cmd` starts see a mount at `at`. What this returns is to be
/// called once it runs.
///
/// An error of the spawn itself can be that this machine does not let an
/// unprivileged process mount anything: see [`not_allowed_here`].
pub fn mounted_for(cmd: &mut Command, at: &Path) -> impl FnOnce() -> SilentMount + use<> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let text = |s: String| std::ffi::CString::new(s).unwrap();
    let at = text(at.to_str().expect("a plain path").to_string());
    let options = text(format!(
        "fd={FUSE_FD},rootmode=40000,user_id={uid},group_id={gid}"
    ));
    let ids = [
        (c"/proc/self/setgroups", "deny".to_string()),
        (c"/proc/self/uid_map", format!("{uid} {uid} 1")),
        (c"/proc/self/gid_map", format!("{gid} {gid} 1")),
    ];
    // SAFETY: between the fork and the exec, with what was made ready above:
    // system calls only, and nothing that allocates.
    unsafe {
        cmd.pre_exec(move || {
            let done = |result: libc::c_int| match result {
                0.. => Ok(result),
                _ => Err(std::io::Error::last_os_error()),
            };
            done(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
            for (file, line) in &ids {
                let fd = done(libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC))?;
                let wrote = libc::write(fd, line.as_ptr().cast(), line.len());
                done(wrote as libc::c_int)?;
                libc::close(fd);
            }
            let (none, slash) = (c"none".as_ptr(), c"/".as_ptr());
            let private = libc::MS_REC | libc::MS_PRIVATE;
            let null = std::ptr::null();
            done(libc::mount(none, slash, null, private, null.cast()))?;
            let fuse = done(libc::open(c"/dev/fuse".as_ptr(), libc::O_RDWR))?;
            done(libc::dup3(fuse, FUSE_FD, libc::O_CLOEXEC))?;
            libc::close(fuse);
            done(libc::mount(
                c"silent".as_ptr(),
                at.as_ptr(),
                c"fuse".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV,
                options.as_ptr().cast(),
            ))?;
            done(send_descriptor(theirs.as_raw_fd(), FUSE_FD))?;
            Ok(())
        });
    }
    move || {
        let fuse = receive_descriptor(&ours);
        let state = Arc::new(State::default());
        let server = std::thread::spawn({
            let state = state.clone();
            move || serve(std::fs::File::from(fuse), &state)
        });
        SilentMount {
            state,
            server: Some(server),
        }
    }
}

/// Whether a spawn failed because this machine lets nobody without privileges
/// mount anything, or has no FUSE.
pub fn not_allowed_here(why: &std::io::Error) -> bool {
    matches!(
        why.raw_os_error(),
        Some(libc::EPERM | libc::EACCES | libc::ENOSPC | libc::ENOENT | libc::ENODEV)
    )
}

impl SilentMount {
    /// From now on every request is taken, and none is answered.
    pub fn fall_silent(&self) {
        self.state.silent.store(true, Ordering::SeqCst);
    }

    /// Waits until `n` requests have gone unanswered: whoever made them cannot
    /// be ended by a signal any more.
    pub fn await_unanswered(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.state.unanswered.load(Ordering::SeqCst) < n {
            assert!(Instant::now() < deadline, "nobody asked the mount");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for SilentMount {
    fn drop(&mut self) {
        self.state.over.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// Answers until told to be over; the descriptor then closes, which is what
/// ends the mount's requests.
fn serve(mut fuse: std::fs::File, state: &State) {
    let mut request = vec![0u8; 1 << 17];
    while !state.over.load(Ordering::SeqCst) {
        let mut wait = libc::pollfd {
            fd: fuse.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one entry, which is `wait`.
        if unsafe { libc::poll(&mut wait, 1, 20) } <= 0 {
            continue;
        }
        let Ok(len) = fuse.read(&mut request) else {
            // Taken back before it was read, or the process is gone.
            if wait.revents & libc::POLLERR != 0 {
                return;
            }
            continue;
        };
        let number = |at: usize, len: usize| {
            let mut bytes = [0u8; 8];
            bytes[..len].copy_from_slice(&request[at..at + len]);
            u64::from_ne_bytes(bytes)
        };
        assert!(len >= 40, "half a request");
        let (opcode, unique, node) = (number(4, 4), number(8, 8), number(16, 8));
        let answer = match opcode {
            // FORGET, INTERRUPT, BATCH_FORGET: nobody waits for an answer.
            2 | 36 | 42 => continue,
            _ if state.silent.load(Ordering::SeqCst) => {
                state.unanswered.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            // INIT: version 7.31, what it reads ahead, how much is written.
            26 => Ok([
                words(&[7, 31, number(48, 4) as u32, 0, 16 | 12 << 16, 65536, 1]),
                vec![0; 36],
            ]
            .concat()),
            // LOOKUP: node 2 whatever the name, and nothing to be remembered.
            1 => Ok([longs(&[2, 0, 0, 0, 0]), directory(2)].concat()),
            // GETATTR
            3 => Ok([longs(&[0, 0]), directory(node)].concat()),
            // OPENDIR
            27 => Ok(longs(&[0, 0])),
            // READDIR, READDIRPLUS: the end; RELEASEDIR, FLUSH, ACCESS.
            28 | 44 | 29 | 25 | 34 => Ok(Vec::new()),
            _ => Err(libc::ENOSYS),
        };
        let (errno, body) = match answer {
            Ok(body) => (0, body),
            Err(errno) => (-errno, Vec::new()),
        };
        let head = words(&[16 + body.len() as u32, errno as u32]);
        // One write: an answer is taken whole. It fails if the request was
        // taken back meanwhile, or the process is gone.
        let _ = fuse.write(&[head, longs(&[unique]), body].concat());
    }
}

/// `struct fuse_attr` of a directory.
fn directory(node: u64) -> Vec<u8> {
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let rest = [0, 0, 0, libc::S_IFDIR | 0o755, 2, uid, gid, 0, 4096, 0];
    [longs(&[node, 0, 0, 0, 0, 0]), words(&rest)].concat()
}

fn words(of: &[u32]) -> Vec<u8> {
    of.iter().flat_map(|n| n.to_ne_bytes()).collect()
}

fn longs(of: &[u64]) -> Vec<u8> {
    of.iter().flat_map(|n| n.to_ne_bytes()).collect()
}

/// Room for one descriptor beside a message, aligned as the kernel wants it.
#[repr(C, align(8))]
struct Beside([u8; 64]);

/// `msg` for one byte in `byte`, with room for a descriptor in `beside`.
///
/// # Safety
/// What it points into has to outlive its use.
unsafe fn message(byte: &mut libc::iovec, beside: &mut Beside) -> libc::msghdr {
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = byte;
    msg.msg_iovlen = 1;
    msg.msg_control = beside.0.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(4) } as _;
    msg
}

/// Runs between a fork and an exec: system calls only.
fn send_descriptor(over: RawFd, fd: RawFd) -> libc::c_int {
    let (mut byte, mut beside) = ([1u8], Beside([0; 64]));
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: the message and what it points to live until it is sent, and the
    // one header has room for the one descriptor.
    unsafe {
        let msg = message(&mut iov, &mut beside);
        let head = libc::CMSG_FIRSTHDR(&msg);
        (*head).cmsg_level = libc::SOL_SOCKET;
        (*head).cmsg_type = libc::SCM_RIGHTS;
        (*head).cmsg_len = libc::CMSG_LEN(4) as _;
        libc::CMSG_DATA(head).cast::<RawFd>().write_unaligned(fd);
        libc::sendmsg(over, &msg, 0) as libc::c_int
    }
}

fn receive_descriptor(over: &std::os::unix::net::UnixStream) -> OwnedFd {
    let (mut byte, mut beside) = ([0u8], Beside([0; 64]));
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: as in `send_descriptor`; the descriptor that came is nobody
    // else's.
    unsafe {
        let mut msg = message(&mut iov, &mut beside);
        let got = libc::recvmsg(over.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        assert_eq!(got, 1, "{}", std::io::Error::last_os_error());
        let head = libc::CMSG_FIRSTHDR(&msg);
        assert!(!head.is_null(), "no descriptor came");
        OwnedFd::from_raw_fd(libc::CMSG_DATA(head).cast::<RawFd>().read_unaligned())
    }
}

/// A directory for the mount to go over, in `dir`.
pub fn place_in(dir: &Path) -> PathBuf {
    let at = dir.join("mnt");
    std::fs::create_dir(&at).expect("a place for the mount");
    at
}
