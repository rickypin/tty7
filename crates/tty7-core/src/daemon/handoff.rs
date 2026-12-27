//! Replacing the daemon's binary without replacing the daemon.
//!
//! Every other way of upgrading the daemon ends with the shells dead, and not
//! by oversight. A pty's master is a file descriptor held by this process; when
//! this process goes, the descriptor closes, the slave side raises `SIGHUP`,
//! and everything in the pane goes with it. Storing state does not help — see
//! `daemon::scrollback`, which stores a great deal of it and still cannot bring
//! back a single process.
//!
//! `execve` is the exception. It replaces the *image* while keeping the
//! *process*: same pid, same children, same open descriptors — anything without
//! `FD_CLOEXEC` — same file locks, same signal mask, same session and process
//! group. So the ptys stay open, the shells never see a hangup, and the thing
//! that changes is only which code is on the other end of the descriptor.
//!
//! What that costs is that nothing in memory survives. Threads, the pane
//! registry, the rings, the client connections: all of it is gone the instant
//! `execve` succeeds. Whatever the new image needs, this one has to write down
//! first and pass along by descriptor number.
//!
//! The blob is written to a file that is unlinked before a byte goes into it,
//! so it has no name for anything to read and the kernel frees it when the last
//! descriptor closes. That matters here: it holds every pane's ring, which is
//! the same terminal output `scrollback` makes people opt in to storing. A
//! handoff should not be a way to write it to disk behind their back.
//!
//! Panes go on writing all this while. Their readers are stopped before the
//! rings are written down, so what comes later waits in the terminals, and the
//! new image reads on from there. If the exec fails, this one does.
//!
//! Not everything can cross:
//!
//! - **Native SSH panes.** Their session is a cipher state and a set of tasks
//!   in this process's memory. The socket descriptor would survive, but nothing
//!   that knows how to speak on it would. They are hung up before the exec, so
//!   the far end sees a clean disconnect rather than a stalled connection, and
//!   only once what does cross has been written down.
//! - **Broken panes.** A pty pane whose state lock a panic poisoned may have
//!   its screen half written, and its shell may still run, so it can neither
//!   cross nor be closed unasked. While one is open the handoff is refused,
//!   before any pane is closed, and the daemon goes on serving. A broken
//!   native-SSH pane is hung up like any other.
//! - **A call the filesystem does not answer.** `execve` first waits for every
//!   other thread to end, and one asking about a directory on a mount whose
//!   server is gone may never do. While such a call made for a pane is out
//!   ([`crate::daemon::fs_calls`]), or a filesystem holds any other thread
//!   ([`crate::daemon::held`]), the handoff is refused in the same way.
//! - **What a reader is still busy with after half a second.** One pane does
//!   not hold up the others: the handoff goes ahead without that one read.
//! - **An image or a clipboard write that is not all there yet.** Only its
//!   opening crosses, so that the rest of it is not shown as text.
//! - **Client connections.** A window is holding a socket to us; that socket
//!   dies with the image. Clients reconnect and reattach by pane id, which is
//!   the path they already use after any restart — except that this time the
//!   attach finds the pane alive, with its ring and its running program.
//! - **Windows.** There is no `execve`, and a ConPTY's pseudoconsole handle
//!   cannot be handed to another process. There the daemon still stops and
//!   starts, and `scrollback` is what softens it.

use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::daemon::pane::{Carried, SessionOf};
use crate::daemon::protocol::{WinSize, path_bytes, path_from, path_text};

/// The flag that tells a starting daemon it is the far side of a handoff. Its
/// value is the descriptor number the blob can be read from.
pub const HANDOFF_FLAG: &str = "--handoff";

/// The descriptor holding this daemon's claim to be *the* daemon.
///
/// Passed rather than re-taken: the lock is still held, by this very process,
/// which is about to become the new one. Asking for it again from a second
/// descriptor would be refused by the kernel, and the new image would stand
/// down in favour of itself.
///
/// It travels on the command line rather than inside the blob because it is the
/// one thing that still matters when the blob cannot be read. A daemon that has
/// lost its panes is a bad afternoon; a daemon that exits because it cannot
/// tell that the lock in its way is its own leaves the machine with no daemon
/// at all.
pub const SEAT_FLAG: &str = "--handoff-seat";

#[derive(Serialize, Deserialize)]
struct Manifest {
    /// Where the new image resumes naming panes. Ids have to keep climbing:
    /// a client that reconnects is holding the old ones, and handing the same
    /// number to a different pane would attach a window to a stranger. First
    /// in the blob: [`Staged::seal`] writes it in place.
    next_pane_id: u64,
    panes: Vec<PaneRecord>,
}

/// [`Manifest`] as it is read: the panes one by one, so that a record this
/// build cannot read costs that pane alone.
#[derive(Deserialize)]
struct ReadManifest {
    next_pane_id: u64,
    panes: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct PaneRecord {
    id: u64,
    owner: Option<String>,
    master_fd: RawFd,
    child_pid: u32,
    /// Deleted with all it holds when the pane ends, so the lossy copy of a
    /// name must not stand in for it: one that is not UTF-8 is left out here,
    /// and an image that does not read `integration_dir_bytes` leaves the
    /// directory behind.
    integration_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    integration_dir_bytes: Option<Vec<u8>>,
    size: WinSize,
    #[serde(serialize_with = "path_text")]
    cwd: Option<PathBuf>,
    /// `cwd` itself, when its text is only a copy of it ([`path_bytes`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd_bytes: Option<Vec<u8>>,
    #[serde(default)]
    osc_title: Option<String>,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    shell: Option<crate::daemon::protocol::ShellSpec>,
    shell_active: bool,
    at_prompt: bool,
    last_exit: Option<i32>,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    remote: Option<crate::daemon::protocol::RemoteContext>,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    agent: Option<crate::core::cli_agent::CLIAgent>,
    #[serde(default)]
    agent_pid: Option<u32>,
    agent_argv: Option<Vec<String>>,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    agent_session: Option<crate::core::cli_agent::AgentSessionState>,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    session_of: Option<SessionOf>,
    #[serde(default)]
    head_modes: Option<Vec<u8>>,
    /// Length of this pane's ring in the data section, which follows the
    /// manifest in pane order. [`adopt`] reads it before the record.
    #[serde(skip_deserializing)]
    ring_len: u32,
}

/// What this process was told on the command line, if it was started as the far
/// side of a handoff.
#[derive(Debug, PartialEq, Eq)]
pub struct Inheritance {
    pub blob_fd: RawFd,
    pub seat_fd: Option<RawFd>,
}

pub fn requested() -> Option<Inheritance> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    Some(Inheritance {
        blob_fd: fd_arg(&args, HANDOFF_FLAG)?,
        seat_fd: fd_arg(&args, SEAT_FLAG),
    })
}

fn fd_arg(args: &[std::ffi::OsString], flag: &str) -> Option<RawFd> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg.as_os_str() == std::ffi::OsStr::new(flag) {
            return args.next()?.to_str()?.parse().ok();
        }
        if let Some(value) = arg
            .to_str()
            .and_then(|a| a.strip_prefix(flag).and_then(|r| r.strip_prefix('=')))
        {
            return value.parse().ok();
        }
    }
    None
}

/// Everything the new image is handed.
pub struct Adopted {
    pub panes: Vec<Carried>,
    pub next_pane_id: u64,
}

/// Become the new daemon: `execve`, with what [`stage`] wrote down.
///
/// Returns only when the exec did not happen, and in that case nothing has been
/// broken — the descriptors are still open, the panes are still served, and the
/// caller can keep running as if it had never been asked. That ordering is the
/// whole safety argument: the state is staged first and the irreversible step
/// is last, so a failure anywhere before it costs a log line. The exception is
/// the panes that cannot cross: the caller closes them between the two steps,
/// when staging has nothing left to fail at.
pub fn take_over(
    exe: &Path,
    mut staged: Staged,
    next_pane_id: u64,
    seat_fd: Option<RawFd>,
) -> anyhow::Error {
    if let Err(e) = staged.seal(next_pane_id) {
        return anyhow::anyhow!("could not finish the staged handoff: {e}");
    }
    let Staged { file: blob, panes } = staged;

    // Past this point every descriptor the new image needs has to survive the
    // exec, and Rust opens everything close-on-exec. Returning without the exec
    // means putting every flag back: the daemon that keeps serving after a
    // failed handoff spawns children of its own — `lsof`, ssh transports — and
    // a pty master or the seat lock inherited by one of those outlives every
    // assumption this module makes. A child holding the seat keeps the flock
    // held after this daemon dies, and the next daemon would stand down in
    // favour of a process that is not a daemon at all.
    let blob_fd = std::os::fd::AsRawFd::as_raw_fd(&blob);
    let kept: Vec<RawFd> = std::iter::once(blob_fd)
        .chain(seat_fd)
        .chain(panes.iter().map(|(_, master_fd)| *master_fd))
        .collect();
    for (i, fd) in kept.iter().enumerate() {
        if let Err(e) = keep_across_exec(*fd) {
            for fd in &kept[..i] {
                let _ = close_on_exec_again(*fd);
            }
            return anyhow::anyhow!("descriptor {fd} would not survive the exec: {e}");
        }
    }

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--daemon");
    if let Some(dir) = crate::core::config::config_dir_path() {
        cmd.arg("--config-dir").arg(dir);
    }
    cmd.arg(HANDOFF_FLAG).arg(blob_fd.to_string());
    if let Some(seat) = seat_fd {
        cmd.arg(SEAT_FLAG).arg(seat.to_string());
    }

    log::info!(
        "handing {} pane(s) to {} in place; pids and ptys are kept",
        panes.len(),
        exe.display()
    );
    // The new image starts with this thread's signal mask, which `exec` keeps
    // (std has left the mask alone since Rust 1.66), and with every caught
    // signal back at its default. The caller holds SIGTERM off in this thread
    // for the crossing (`ending::begin_handoff`).
    //
    // std's `exec` also puts SIGPIPE back to its default before the attempt,
    // and a failed attempt does not undo it. A daemon that keeps serving with
    // SIGPIPE fatal dies on the first write to a client that hung up, which is
    // to say: soon. It comes back below if the exec fails.
    //
    // Last, as close to the `exec` as it gets: a SIGTERM caught since the
    // handoff began is a wake-up in a socket the `exec` closes, with its stop
    // waiting for this handoff to be over (`ending::claim_stop_for_sigterm`).
    // So the handoff gives way, and the stop has a daemon that is serving
    // again to stop.
    //
    // Only a wake-up already written is seen (`sigterm::waiting`). A SIGTERM
    // whose handler, on another thread, has not written its byte by now, or
    // one that comes after this look and before this thread is the last one
    // (std's `exec` still prepares the attempt, and the kernel then ends the
    // other threads), goes down with that thread, and is lost. One that
    // arrives once this thread is the last one waits for the new image.
    let refused = match crate::daemon::sigterm::waiting() {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "a SIGTERM came first; the daemon stops instead of becoming {}",
            exe.display()
        )),
        Err(e) => Some(format!(
            "could not tell whether a SIGTERM came first ({e}); not becoming {}",
            exe.display()
        )),
    };
    if let Some(why) = refused {
        for fd in &kept {
            let _ = close_on_exec_again(*fd);
        }
        return anyhow::anyhow!(why);
    }
    // Only ever returns an error: on success this process is already the new
    // program and this code no longer exists.
    let failure = std::os::unix::process::CommandExt::exec(&mut cmd);
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    for fd in &kept {
        let _ = close_on_exec_again(*fd);
    }
    anyhow::anyhow!("could not exec {}: {failure}", exe.display())
}

/// The blob, written whole but for the id [`Self::seal`] puts in it.
pub struct Staged {
    file: std::fs::File,
    /// Each pane in the blob, and the terminal it names by number.
    pub panes: Vec<(u64, RawFd)>,
}

/// What stands before `next_pane_id` in the blob: the manifest's length and
/// the start of its JSON.
const BEFORE_NEXT_PANE_ID: u64 = (4 + r#"{"next_pane_id":"#.len()) as u64;

impl Staged {
    /// Puts in the id the new image resumes from, and leaves the file ready
    /// to be read.
    ///
    /// Apart from [`stage`], which runs while panes can still be opened: an id
    /// taken then could be the one a pane opened after it gets, and the new
    /// image would give that pane's id to another. It goes over a number of
    /// the full width, with spaces in front, which JSON skips, so nothing else
    /// moves and the file does not grow.
    fn seal(&mut self, next_pane_id: u64) -> std::io::Result<()> {
        self.file
            .seek(std::io::SeekFrom::Start(BEFORE_NEXT_PANE_ID))?;
        self.file
            .write_all(format!("{next_pane_id:>20}").as_bytes())?;
        self.file.flush()?;
        self.file.seek(std::io::SeekFrom::Start(0))?;
        Ok(())
    }
}

/// Write the blob into a file with no name.
///
/// Created and unlinked before anything is written, so the pane output it
/// carries is reachable only through this descriptor and is freed the moment
/// the last copy of it closes. A crash between here and the exec leaves nothing
/// behind on disk.
///
/// Everything about the blob that can fail, a state that cannot be encoded or
/// a full disk, fails here, so the caller stages before it closes the panes
/// that cannot cross.
pub fn stage(panes: &[Carried]) -> std::io::Result<Staged> {
    let mut records = Vec::with_capacity(panes.len());
    let mut data = Vec::new();
    for pane in panes {
        // The title travels in the record's own `osc_title` field, not in the
        // ring blob.
        let encoded = crate::daemon::scrollback::encode(&pane.ring, None);
        records.push(PaneRecord {
            id: pane.id,
            owner: pane.owner.clone(),
            master_fd: pane.master_fd,
            child_pid: pane.child_pid,
            integration_dir: pane
                .integration_dir
                .clone()
                .filter(|dir| dir.to_str().is_some()),
            integration_dir_bytes: path_bytes(pane.integration_dir.as_deref()),
            size: pane.size,
            cwd: pane.cwd.clone(),
            cwd_bytes: path_bytes(pane.cwd.as_deref()),
            osc_title: pane.osc_title.clone(),
            shell: pane.shell_spec.clone(),
            shell_active: pane.shell_active,
            at_prompt: pane.at_prompt,
            last_exit: pane.last_exit,
            remote: pane.remote.clone(),
            agent: pane.agent,
            agent_pid: pane.agent_pid,
            agent_argv: pane.agent_argv.clone(),
            agent_session: pane.agent_session.clone(),
            session_of: Some(pane.session_of),
            head_modes: pane.head_modes.clone(),
            ring_len: encoded.len() as u32,
        });
        data.extend_from_slice(&encoded);
    }

    let manifest = serde_json::to_vec(&Manifest {
        // As wide as an id gets.
        next_pane_id: u64::MAX,
        panes: records,
    })
    .map_err(std::io::Error::other)?;

    let mut file = anonymous_file()?;
    file.write_all(&(manifest.len() as u32).to_le_bytes())?;
    file.write_all(&manifest)?;
    file.write_all(&data)?;
    file.flush()?;
    Ok(Staged {
        file,
        panes: panes.iter().map(|p| (p.id, p.master_fd)).collect(),
    })
}

fn anonymous_file() -> std::io::Result<std::fs::File> {
    anonymous_file_in(&std::env::temp_dir())
}

fn anonymous_file_in(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    for attempt in 0..8 {
        let path = dir.join(format!("tty7-handoff-{}-{attempt}", std::process::id()));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                // Unlinked immediately: from here the bytes have no name, and
                // the only way to them is the descriptor we are about to pass.
                let _ = std::fs::remove_file(&path);
                return Ok(file);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(
        "no free name for the handoff file in the temp directory",
    ))
}

fn keep_across_exec(fd: RawFd) -> std::io::Result<()> {
    set_cloexec(fd, false)
}

/// Put close-on-exec back on a descriptor a failed handoff had cleared it from.
pub(crate) fn close_on_exec_again(fd: RawFd) -> std::io::Result<()> {
    set_cloexec(fd, true)
}

fn set_cloexec(fd: RawFd, on: bool) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let flags = if on {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Closes the terminal of a pane whose record could not be read: nobody would
/// ever read it again, and a program in it would hang on its next write.
///
/// Unless the number may be somebody else's, in a record there is no other
/// reason to believe. `named` are the descriptors of all the records.
fn close_lost_terminal(fd: Option<RawFd>, named: &[RawFd]) {
    let its_own = |fd: &RawFd| {
        *fd > libc::STDERR_FILENO
            && named.iter().filter(|other| *other == fd).count() == 1
            && unsafe { libc::isatty(*fd) } == 1
    };
    match fd.filter(its_own) {
        // SAFETY: a terminal, so not the seat or anything else this image has
        // opened since the exec; not one it was started on; and no pane that
        // is adopted has it.
        Some(fd) => {
            unsafe { libc::close(fd) };
        }
        None => log::error!(
            "its terminal is left open: {fd:?} is not surely that, so what runs in it is \
             neither served nor ended"
        ),
    }
}

/// Read back what the previous image left on `fd`.
///
/// A blob that cannot be read is not recoverable and not worth pretending
/// about: the descriptors are still open and the shells are still running, but
/// without the manifest there is no way to know which pane any of them is. The
/// daemon starts empty, the ptys are closed by the kernel when it exits, and
/// the panes read as gone — the same outcome as an ordinary restart.
pub fn adopt(fd: RawFd) -> Option<Adopted> {
    let mut file = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    let mut raw = Vec::new();
    if let Err(e) = file.read_to_end(&mut raw) {
        log::error!("could not read the handoff blob on fd {fd}: {e}");
        return None;
    }
    drop(file);

    if raw.len() < 4 {
        log::error!("the handoff blob on fd {fd} is empty");
        return None;
    }
    let manifest_len = u32::from_le_bytes(raw[..4].try_into().ok()?) as usize;
    let manifest: ReadManifest = match raw.get(4..4 + manifest_len).map(serde_json::from_slice) {
        Some(Ok(manifest)) => manifest,
        Some(Err(e)) => {
            log::error!("the handoff manifest does not parse: {e}");
            return None;
        }
        None => {
            log::error!("the handoff blob is shorter than its own manifest");
            return None;
        }
    };

    let master_fd = |record: &serde_json::Value| {
        let fd = record["master_fd"].as_i64();
        fd.and_then(|fd| RawFd::try_from(fd).ok())
    };
    let named: Vec<RawFd> = manifest.panes.iter().filter_map(master_fd).collect();

    // Where the next pane's ring begins, for as long as that is known.
    let mut next_ring = Some(4 + manifest_len);
    let mut panes = Vec::with_capacity(manifest.panes.len());
    for record in manifest.panes {
        let ring = next_ring.and_then(|start| {
            let len = usize::try_from(record["ring_len"].as_u64()?).ok()?;
            raw.get(start..start.checked_add(len)?)
        });
        if next_ring.is_some() && ring.is_none() {
            // Better no screen than another pane's.
            log::error!(
                "the handoff does not say where the screen of pane {} ends; it and those after \
                 it come up without theirs",
                record["id"]
            );
        }
        next_ring = next_ring.zip(ring).map(|(start, ring)| start + ring.len());
        let fd = master_fd(&record);
        let parsed = crate::core::newer::for_good(|| serde_json::from_value(record));
        let record: PaneRecord = match parsed {
            Ok(record) => record,
            Err(e) => {
                log::error!("the handoff's record of a pane does not parse: {e}");
                close_lost_terminal(fd, &named);
                continue;
            }
        };
        let ring = ring
            .and_then(crate::daemon::scrollback::decode)
            .map(|(segments, _)| segments)
            .unwrap_or_default();
        panes.push(Carried {
            id: record.id,
            owner: record.owner,
            master_fd: record.master_fd,
            child_pid: record.child_pid,
            integration_dir: path_from(record.integration_dir, record.integration_dir_bytes),
            size: record.size,
            ring,
            cwd: path_from(record.cwd, record.cwd_bytes),
            osc_title: record.osc_title,
            shell_spec: record.shell,
            shell_active: record.shell_active,
            at_prompt: record.at_prompt,
            last_exit: record.last_exit,
            remote: record.remote,
            agent: record.agent,
            agent_pid: record.agent_pid,
            agent_argv: record.agent_argv,
            agent_session: record.agent_session,
            // An older image does not say whose the session is. What it last saw in
            // front is, unless another agent of that kind was started right where
            // the last one ended and has not named its own session since. To go by
            // no process would hold up the input to every session that is idle.
            session_of: record.session_of.unwrap_or(SessionOf {
                pid: record.agent_pid,
                over: false,
            }),
            head_modes: record.head_modes,
        });
    }

    Some(Adopted {
        panes,
        next_pane_id: manifest.next_pane_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size() -> WinSize {
        WinSize {
            cols: 80,
            rows: 24,
            cell_w: 8,
            cell_h: 17,
        }
    }

    fn carried(id: u64, fd: RawFd, output: &[u8]) -> Carried {
        Carried {
            id,
            owner: Some("workspace".into()),
            master_fd: fd,
            child_pid: 4242,
            integration_dir: Some(PathBuf::from("/tmp/tty7-int")),
            size: size(),
            ring: vec![crate::daemon::scrollback::Segment {
                size: size(),
                bytes: output.to_vec(),
            }],
            cwd: Some(PathBuf::from("/work")),
            osc_title: Some("user@host:~/work".into()),
            shell_spec: None,
            shell_active: true,
            at_prompt: true,
            last_exit: Some(0),
            remote: None,
            agent: None,
            agent_pid: None,
            agent_argv: None,
            agent_session: None,
            session_of: SessionOf::default(),
            head_modes: None,
        }
    }

    /// What the new image reads of `panes`.
    fn cross(panes: &[Carried], next_pane_id: u64) -> Adopted {
        let mut staged = stage(panes).expect("stage the blob");
        staged.seal(next_pane_id).expect("finish the blob");
        adopt(std::os::fd::IntoRawFd::into_raw_fd(staged.file)).expect("read it back")
    }

    #[test]
    fn panes_cross_the_blob_with_their_descriptors_and_their_screens() {
        let adopted = cross(
            &[
                carried(7, 31, b"first pane"),
                carried(9, 32, b"second pane"),
            ],
            10,
        );
        assert_eq!(adopted.next_pane_id, 10, "ids must not be handed out twice");
        assert_eq!(adopted.panes.len(), 2);

        assert_eq!(adopted.panes[0].id, 7);
        assert_eq!(
            adopted.panes[0].master_fd, 31,
            "the descriptor number is the pty: without it the new image has a pane id and no pane"
        );
        assert_eq!(adopted.panes[0].child_pid, 4242);
        assert_eq!(adopted.panes[0].ring[0].bytes, b"first pane");
        assert_eq!(adopted.panes[0].cwd, Some(PathBuf::from("/work")));
        assert!(adopted.panes[0].at_prompt);
        assert_eq!(
            adopted.panes[1].ring[0].bytes, b"second pane",
            "each pane's ring has to be read back at its own offset, not the first one's"
        );
    }

    /// Names that are not UTF-8 cross as they are: the pane's directory, for
    /// the panes opened in it later, and the integration directory, which the
    /// pane deletes when it ends.
    #[test]
    fn directories_that_are_not_utf8_cross_the_blob_as_they_are() {
        use std::os::unix::ffi::OsStrExt as _;
        let odd = |bytes: &[u8]| Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        let mut pane = carried(7, 31, b"first pane");
        pane.cwd = odd(b"/work/d\xff");
        pane.integration_dir = odd(b"/tmp/t\xff/tty7-int");
        let adopted = cross(&[pane, carried(9, 32, b"second pane")], 10);
        assert_eq!(adopted.panes[0].cwd, odd(b"/work/d\xff"));
        assert_eq!(
            adopted.panes[0].integration_dir,
            odd(b"/tmp/t\xff/tty7-int")
        );
        assert_eq!(adopted.panes[0].ring[0].bytes, b"first pane");
        assert_eq!(adopted.panes[1].cwd, Some(PathBuf::from("/work")));
    }

    /// What the new image reads of `panes` once `change` has been at the
    /// manifest, as a build from another day would have written it.
    fn cross_as(panes: &[Carried], change: impl FnOnce(&mut serde_json::Value)) -> Adopted {
        let mut staged = stage(panes).expect("stage the blob");
        staged.seal(10).expect("finish the blob");
        let mut raw = Vec::new();
        staged.file.read_to_end(&mut raw).expect("read the blob");
        let (len, rest) = raw.split_at(4);
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let mut manifest = serde_json::from_slice(&rest[..len]).expect("a manifest is JSON");
        change(&mut manifest);
        let manifest = serde_json::to_vec(&manifest).unwrap();
        let mut file = anonymous_file().expect("temp file");
        for part in [
            &u32::try_from(manifest.len()).unwrap().to_le_bytes()[..],
            &manifest,
            &rest[len..],
        ] {
            file.write_all(part).expect("write");
        }
        file.seek(std::io::SeekFrom::Start(0)).expect("rewind");
        adopt(std::os::fd::IntoRawFd::into_raw_fd(file)).expect("read it back")
    }

    /// A handoff can go to an older build. What a newer one says about a pane
    /// that this one has never heard of, an agent say, is left out; the shell
    /// is carried like any other.
    #[test]
    fn a_pane_with_an_agent_this_build_does_not_know_is_still_carried() {
        let mut running = carried(7, 31, b"first pane");
        running.agent = Some(crate::core::cli_agent::CLIAgent::Pi);
        running.agent_pid = Some(5151);
        let adopted = cross_as(&[running, carried(9, 32, b"second pane")], |manifest| {
            let pane = &mut manifest["panes"][0];
            assert_eq!(pane["agent"], "Pi");
            pane["agent"] = "NotYetInvented".into();
            pane["agent_session"] = serde_json::json!({ "status": "dreaming", "turns": 3 });
            pane["remote"] = serde_json::json!({ "kind": "teleport" });
            pane["shell"] = "a shell".into();
        });
        assert_eq!(adopted.next_pane_id, 10);
        assert_eq!(adopted.panes.len(), 2);
        let first = &adopted.panes[0];
        assert_eq!((first.id, first.master_fd), (7, 31));
        assert_eq!(first.agent, None);
        assert_eq!(first.remote, None);
        assert_eq!(first.shell_spec, None);
        assert_eq!(
            first
                .agent_session
                .as_ref()
                .map(|state| (state.status, state.turns)),
            Some((crate::core::cli_agent::AgentStatus::Idle, 3)),
            "only the status is not known"
        );
        assert_eq!(first.ring[0].bytes, b"first pane");
        assert_eq!(adopted.panes[1].ring[0].bytes, b"second pane");
    }

    /// A record that cannot be read at all costs its own pane and no other,
    /// and its terminal is closed, so that what runs in it is hung up.
    #[test]
    fn a_pane_whose_record_does_not_parse_costs_no_other() {
        let (terminal, program) = terminal();
        let panes = [
            carried(7, 90_031, b"first pane"),
            carried(8, terminal, b"lost"),
            carried(9, 90_032, b"last pane"),
        ];
        let adopted = cross_as(&panes, |manifest| {
            manifest["panes"][1]["size"] = "huge".into();
        });
        let ids: Vec<u64> = adopted.panes.iter().map(|pane| pane.id).collect();
        assert_eq!(ids, [7, 9]);
        assert_eq!(adopted.panes[1].ring[0].bytes, b"last pane");
        assert!(hung_up(&program));
    }

    /// The master of a new terminal, for a pane to be carried with, and the
    /// side the pane's program has.
    fn terminal() -> (RawFd, std::fs::File) {
        let (mut master, mut slave) = (-1, -1);
        // `*const` on Linux and `*mut` on macOS.
        let (name, modes, size) = (
            std::ptr::null_mut(),
            std::ptr::null_mut::<libc::termios>(),
            std::ptr::null_mut::<libc::winsize>(),
        );
        let opened = unsafe { libc::openpty(&mut master, &mut slave, name, modes, size) };
        assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
        let program = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(slave) };
        (master, program)
    }

    /// Whether the master of the terminal `program` is on has been closed.
    fn hung_up(program: &std::fs::File) -> bool {
        let mut fd = libc::pollfd {
            fd: std::os::fd::AsRawFd::as_raw_fd(program),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut fd, 1, 0) } >= 0);
        fd.revents & libc::POLLHUP != 0
    }

    /// What a record that cannot be read says its terminal is may be wrong as
    /// well: only what is surely that pane's own is closed.
    #[test]
    fn a_record_that_does_not_parse_closes_nothing_of_anyone_else() {
        use std::os::fd::AsRawFd as _;
        let (terminal, program) = terminal();
        let file = std::fs::File::open("/dev/null").expect("something else that is open");
        let panes = [
            carried(7, terminal, b"first pane"),
            carried(8, terminal, b"claims the first one's"),
            carried(9, file.as_raw_fd(), b"claims no terminal"),
            carried(10, 90_032, b"has no terminal to claim"),
        ];
        let adopted = cross_as(&panes, |manifest| {
            for lost in 1..4 {
                manifest["panes"][lost]["size"] = "huge".into();
            }
            manifest["panes"][3]["master_fd"] = "none".into();
        });
        assert_eq!(adopted.panes.len(), 1);
        assert!(!hung_up(&program), "a served pane lost its terminal");
        file.metadata().expect("still open");
        unsafe { libc::close(terminal) };
    }

    /// The screens follow one another, so with the length of one the place of
    /// all after it is lost. None of them is given what may be another's.
    #[test]
    fn a_screen_of_unknown_length_leaves_no_pane_with_the_screen_of_another() {
        let panes = [
            carried(7, 31, b"first pane"),
            carried(8, 32, b"other pane"),
            carried(9, 33, b"third pane"),
        ];
        for len in [
            serde_json::Value::Null,
            "ten".into(),
            (-1).into(),
            1_000_000.into(),
            u64::MAX.into(),
        ] {
            let adopted = cross_as(&panes, |manifest| {
                manifest["panes"][1]["ring_len"] = len.clone();
            });
            let screens: Vec<_> = adopted
                .panes
                .iter()
                .map(|pane| (pane.id, pane.ring.first().map(|segment| &segment.bytes[..])))
                .collect();
            assert_eq!(
                screens,
                [(7, Some(&b"first pane"[..])), (8, None), (9, None)],
                "{len}"
            );
        }
    }

    /// The blob is read by whichever build comes next, an older one included:
    /// it has to find a directory's text where it always was, and never a name
    /// for the integration directory that is not its own.
    #[test]
    fn a_build_that_knows_only_the_text_of_a_directory_can_read_the_blob() {
        use std::os::unix::ffi::OsStrExt as _;
        let odd = |bytes: &[u8]| Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        let mut pane = carried(7, 31, b"");
        pane.cwd = odd(b"/work/d\xff");
        pane.integration_dir = odd(b"/tmp/t\xff/tty7-int");
        let panes = [pane, carried(9, 32, b"")];
        for next_pane_id in [10, u64::MAX] {
            let mut staged = stage(&panes).expect("stage the blob");
            staged.seal(next_pane_id).expect("finish the blob");
            let mut raw = Vec::new();
            staged.file.read_to_end(&mut raw).expect("read the blob");
            let len = u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize;
            let manifest: serde_json::Value =
                serde_json::from_slice(&raw[4..4 + len]).expect("a manifest is JSON");
            assert_eq!(manifest["next_pane_id"], next_pane_id);
            let (odd, plain) = (&manifest["panes"][0], &manifest["panes"][1]);
            assert_eq!(odd["cwd"], "/work/d\u{fffd}");
            assert_eq!(odd["integration_dir"], serde_json::Value::Null);
            assert_eq!(plain["cwd"], "/work");
            assert_eq!(plain["integration_dir"], "/tmp/tty7-int");
            for bytes in ["cwd_bytes", "integration_dir_bytes"] {
                assert!(odd.get(bytes).is_some());
                assert!(
                    plain.get(bytes).is_none(),
                    "a directory whose text says all of it needs no {bytes}"
                );
            }
        }
    }

    /// The next image cannot find out whose session it was handed.
    #[test]
    fn a_handed_off_session_keeps_the_process_it_belongs_to() {
        let mut pane = carried(7, 31, b"");
        pane.agent_pid = Some(5151);
        for session_of in [
            SessionOf::default(),
            SessionOf {
                pid: Some(6161),
                over: false,
            },
            SessionOf {
                pid: Some(5151),
                over: true,
            },
        ] {
            pane.session_of = session_of;
            let adopted = cross(std::slice::from_ref(&pane), 8);
            assert_eq!(adopted.panes[0].session_of, session_of);
        }
        let adopted = cross_as(std::slice::from_ref(&pane), |manifest| {
            let record = manifest["panes"][0].as_object_mut().unwrap();
            record
                .remove("session_of")
                .expect("what an older one lacks");
        });
        assert_eq!(adopted.panes[0].session_of.pid, Some(5151));
    }

    #[test]
    fn a_handed_off_pane_keeps_its_agent_pid_and_routes_the_first_child() {
        use crate::core::agent_hook_route::{
            ForegroundDetection, HookEventName, HookOwnershipInput, HookRoute, PaneHookFacts,
            route_hook,
        };
        use crate::core::cli_agent::{AgentSessionState, CLIAgent};

        let mut pane = carried(7, 31, b"");
        pane.agent = Some(CLIAgent::Pi);
        pane.agent_pid = Some(5151);
        pane.agent_session = Some(AgentSessionState {
            session_id: Some("main".into()),
            ..Default::default()
        });
        let adopted = cross(&[pane], 8);
        let restored = &adopted.panes[0];
        assert_eq!(
            restored.agent_pid,
            Some(5151),
            "the handoff must carry the cached foreground agent pid"
        );
        let facts = PaneHookFacts {
            pane: restored.id,
            pane_agent: restored.agent,
            pane_session_id: restored
                .agent_session
                .as_ref()
                .and_then(|session| session.session_id.clone()),
            cached_agent_pid: restored.agent_pid,
            pane_cwd: None,
            detection: ForegroundDetection::Unavailable,
        };
        let input = HookOwnershipInput {
            agent_key: "pi".into(),
            event: HookEventName::PromptSubmit,
            session_id: Some("child".into()),
            agent_pid: Some(6262),
            agent_id: None,
            agent_type: None,
            is_sidechain: false,
            cwd: None,
            agent_pid_descends_from_shell: false,
            agent_in_front: false,
            matched_virtual_session: None,
            known_parent: None,
        };
        assert!(
            matches!(route_hook(&facts, &input), HookRoute::Child(_)),
            "fallback routing after handoff must still use the restored cached pid"
        );
    }

    #[test]
    fn a_pane_keeps_the_modes_its_ring_no_longer_holds() {
        let mut tui = carried(5, 21, b"long after startup");
        tui.head_modes = Some(b"\x1b[>1u\x1b[?2031h".to_vec());
        let adopted = cross(&[tui], 6);
        assert_eq!(
            adopted.panes[0].head_modes.as_deref(),
            Some(&b"\x1b[>1u\x1b[?2031h"[..])
        );
    }

    #[test]
    fn a_pane_that_printed_nothing_still_crosses() {
        let mut empty = carried(3, 20, b"");
        empty.ring.clear();
        let adopted = cross(&[empty], 4);
        assert_eq!(
            adopted.panes.len(),
            1,
            "a silent pane is still a live shell"
        );
        assert!(adopted.panes[0].ring.is_empty());
    }

    #[test]
    fn a_blob_that_is_not_one_is_refused_rather_than_guessed_at() {
        let mut file = anonymous_file().expect("temp file");
        file.write_all(b"nothing like a manifest").expect("write");
        file.seek(std::io::SeekFrom::Start(0)).expect("rewind");
        assert!(
            adopt(std::os::fd::IntoRawFd::into_raw_fd(file)).is_none(),
            "without the manifest there is no way to say which shell is which pane"
        );
    }

    /// Listed in a directory of its own: the shared temp directory also holds
    /// the files other test processes are between creating and unlinking.
    #[test]
    fn the_staged_file_has_no_name_to_read_it_by() {
        let links = |file: &std::fs::File| {
            std::os::unix::fs::MetadataExt::nlink(&file.metadata().expect("fstat"))
        };
        let staged = anonymous_file().expect("temp file");
        assert_eq!(
            links(&staged),
            0,
            "the staged file is still linked under some name"
        );
        drop(staged);

        let dir = tempfile::tempdir().expect("a directory of its own");
        let file = anonymous_file_in(dir.path()).expect("temp file");
        assert_eq!(links(&file), 0, "the file is still linked under some name");
        // The names it could have been made under. A filesystem that keeps a
        // name of its own for an open, unlinked file (NFS) also leaves it a
        // link, so the checks above already fail there.
        let leaked: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read the directory")
            .flatten()
            .map(|e| e.file_name())
            .filter(|name| name.to_string_lossy().starts_with("tty7-handoff-"))
            .collect();
        assert!(
            leaked.is_empty(),
            "every pane's output is in this file; it must not be sitting in {} under a name \
             anyone can open: {leaked:?}",
            dir.path().display()
        );
        drop(file);
    }

    #[test]
    fn a_failed_exec_puts_close_on_exec_back_on_every_descriptor() {
        use std::os::fd::AsRawFd as _;

        let master = std::fs::File::open("/dev/null").expect("a stand-in master");
        let seat = std::fs::File::open("/dev/null").expect("a stand-in seat");
        let err = take_over(
            Path::new("/nonexistent/tty7-that-cannot-exec"),
            stage(&[carried(1, master.as_raw_fd(), b"output")]).expect("stage the blob"),
            2,
            Some(seat.as_raw_fd()),
        );
        assert!(
            err.to_string().contains("could not exec"),
            "the failure was {err}"
        );
        for (name, fd) in [("master", master.as_raw_fd()), ("seat", seat.as_raw_fd())] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(
                flags >= 0 && flags & libc::FD_CLOEXEC != 0,
                "the {name} descriptor is left inheritable: every child this daemon spawns \
                 from now on — a shell, `lsof`, an ssh transport — would hold it open past \
                 this daemon's death"
            );
        }
        // `exec` also put SIGPIPE back to fatal on its way to the attempt. A
        // daemon serving sockets with SIGPIPE fatal dies on the first client
        // that hangs up mid-write.
        let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut act) };
        assert_eq!(
            act.sa_sigaction,
            libc::SIG_IGN,
            "a failed exec must put SIGPIPE back to ignored, the state every Rust process runs in"
        );
    }

    #[test]
    fn the_flags_are_read_in_both_spellings_and_only_when_present() {
        let args = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert_eq!(
            fd_arg(&args(&["--daemon", "--handoff", "17"]), HANDOFF_FLAG),
            Some(17)
        );
        assert_eq!(
            fd_arg(&args(&["--daemon", "--handoff=17"]), HANDOFF_FLAG),
            Some(17)
        );
        assert_eq!(fd_arg(&args(&["--daemon"]), HANDOFF_FLAG), None);
        assert_eq!(
            fd_arg(&args(&["--handoff", "not-a-number"]), HANDOFF_FLAG),
            None,
            "a daemon that cannot tell which descriptor to read starts clean instead of guessing"
        );
        assert_eq!(
            fd_arg(
                &args(&["--handoff", "17", "--handoff-seat", "18"]),
                SEAT_FLAG
            ),
            Some(18),
            "the seat is read separately, so it is still readable when the blob is not"
        );
    }
}
