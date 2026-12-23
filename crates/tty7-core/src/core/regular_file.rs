//! Reading a file whole, when the path is not ours to vouch for.
//!
//! A link in a cloned repository can point at anything the user can open, and
//! an escape sequence can name anything at all. A length taken beforehand says
//! nothing about most of those: `/dev/zero` reports 0 and never ends, and a
//! named pipe with no writer does not even open.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::path::Path;

/// The content of the regular file at `p`, or `FileTooLarge` past `max_bytes`.
///
/// Symlinks are followed. On Unix whatever is not a regular file is
/// `InvalidInput`, and a directory is `IsADirectory` everywhere.
pub fn read(p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    read_with_metadata(p, max_bytes).map(|(bytes, _)| bytes)
}

/// [`read`], with the metadata of the very file the bytes came out of.
pub fn read_with_metadata(p: &Path, max_bytes: u64) -> io::Result<(Vec<u8>, Metadata)> {
    // Before the open, because opening a device can already set something off,
    // and again on what was opened, because the path may lead elsewhere by
    // then.
    check(p, &std::fs::metadata(p)?, max_bytes)?;
    let file = open(p)?;
    let md = file.metadata()?;
    check(p, &md, max_bytes)?;

    // The length only sizes the buffer: a file under `/proc` reports 0, and any
    // other can grow while it is read.
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(md.len().min(max_bytes) as usize)?;
    if !read_up_to(file, max_bytes, &mut bytes)? {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("{} is over the {max_bytes} limit", p.display()),
        ));
    }
    Ok((bytes, md))
}

/// Whether `from` ended within `max_bytes`. No more than one byte past that is
/// taken out of it to find out.
fn read_up_to(from: impl io::Read, max_bytes: u64, into: &mut Vec<u8>) -> io::Result<bool> {
    from.take(max_bytes.saturating_add(1)).read_to_end(into)?;
    Ok(into.len() as u64 <= max_bytes)
}

fn check(p: &Path, md: &Metadata, max_bytes: u64) -> io::Result<()> {
    if md.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!("{} is a directory", p.display()),
        ));
    }
    refuse_special(p, md)?;
    if md.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "{} is {} bytes, over the {max_bytes} limit",
                p.display(),
                md.len()
            ),
        ));
    }
    Ok(())
}

/// Fails if `md`, found at `p`, is a pipe, a socket or a device: something that
/// can hang whoever opens it. For a copy, which opens the file by itself.
pub fn refuse_special(p: &Path, md: &Metadata) -> io::Result<()> {
    if cfg!(unix) && !md.is_file() && !md.is_dir() && !md.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", p.display()),
        ));
    }
    Ok(())
}

/// `O_NONBLOCK` is for a pipe that took the path's place after it was checked,
/// whose open would wait for a writer. It means nothing to an ordinary file,
/// and is left set for the few under `/proc` that hold a read until there is
/// something to say.
fn open(p: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    options.open(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_never_ends_is_read_one_byte_past_the_limit() {
        let mut endless = io::repeat(0).take(1 << 20);
        let mut bytes = Vec::new();
        assert!(!read_up_to(&mut endless, 1024, &mut bytes).unwrap());
        assert_eq!(endless.limit(), (1 << 20) - 1025);

        bytes.clear();
        assert!(read_up_to(&[0; 1024][..], 1024, &mut bytes).unwrap());
        assert_eq!(bytes.len(), 1024);
    }

    /// What is left of the check when a pipe takes the path's place between it
    /// and the open.
    #[cfg(unix)]
    #[test]
    fn opening_a_pipe_does_not_wait_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(open(&pipe).map(|_| ())));
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the open waited for somebody to write to the pipe")
            .unwrap();
    }
}
