//! What a file is besides its content: owner, group, mode, access control list
//! and extended attributes. A save that puts a new file in the old one's place
//! has to give it all of that (`local::write_replacing`).
//!
//! `libc` is enough to read them:
//!
//! - Linux lists the access control list with the extended attributes, as
//!   `system.posix_acl_access` (`system.nfs4_acl` over NFSv4), and SELinux's
//!   label as `security.selinux`. One set of calls reaches everything.
//! - macOS has the same calls with two more arguments, for Finder's tags,
//!   `com.apple.quarantine` and the resource fork. The access control list is
//!   not among those and has calls of its own.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{File, Metadata, Permissions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown};
use std::path::Path;

use libc::{c_char, c_int, c_void};

type Extended = BTreeMap<CString, Vec<u8>>;

/// Attributes the system keeps by itself, whatever anybody sets: macOS notes
/// here which app wrote a file, and does so on every file.
const KEPT_BY_THE_SYSTEM: &[&CStr] = &[c"com.apple.provenance"];

#[cfg(target_os = "macos")]
const NO_SUCH_ATTRIBUTE: c_int = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
const NO_SUCH_ATTRIBUTE: c_int = libc::ENODATA;

/// Makes `new`, an empty file just created beside the one at `p`, the same as
/// that one in everything but content. An error means that it is not, and then
/// `new` is closed to everybody else.
///
/// What a step returns does not decide, because a file system can take
/// something and not keep it: `new` is looked at again. That happens before the
/// step that opens it to others, not only at the end. Whoever has the file open
/// by then goes on reading what is written to it, also once it is closed again.
pub(super) fn take_on(p: &Path, new: &File) -> io::Result<()> {
    let taken = try_to_take_on(p, new);
    if taken.is_err() {
        let _ = new.set_permissions(Permissions::from_mode(0o600));
    }
    taken
}

fn try_to_take_on(p: &Path, new: &File) -> io::Result<()> {
    let old = File::options()
        .read(true)
        // Should something else have taken the path's place by now, neither
        // follow it nor wait for it.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(p)?;
    let unlike = || io::Error::other(format!("cannot make another file like {}", p.display()));
    let md = old.metadata()?;
    // First, because it takes setuid, setgid and capabilities off a file, and
    // because both the list and the mode are about the group the file is in.
    if new.metadata()?.gid() != md.gid() {
        let _ = fchown(new, None, Some(md.gid()));
    }
    if new.metadata()?.gid() != md.gid() {
        return Err(unlike());
    }
    // A new file is not always bare: a directory can have an access control
    // list for what is created in it, and SELinux labels everything.
    let (wanted, given) = (extended(&old)?, extended(new)?);
    for name in given.keys().filter(|name| !wanted.contains_key(*name)) {
        let _ = remove(new, name);
    }
    for (name, value) in &wanted {
        if given.get(name) != Some(value) {
            let _ = set(new, name, value);
        }
    }
    // The mode last, and not without the list that limits whom it is for.
    if !same_but_for_mode(&old, new)? {
        return Err(unlike());
    }
    let _ = new.set_permissions(md.permissions());
    if same(&old, new)? {
        Ok(())
    } else {
        Err(unlike())
    }
}

fn same(a: &File, b: &File) -> io::Result<bool> {
    // The mode can change the list, so that is compared again.
    Ok(a.metadata()?.mode() == b.metadata()?.mode() && same_but_for_mode(a, b)?)
}

fn same_but_for_mode(a: &File, b: &File) -> io::Result<bool> {
    let owners = |md: Metadata| (md.uid(), md.gid());
    Ok(owners(a.metadata()?) == owners(b.metadata()?)
        && extended(a)? == extended(b)?
        // Two that both have a list count as different, without looking into
        // them: such files are rare on macOS.
        && !has_acl(a)?
        && !has_acl(b)?)
}

/// The extended attributes of `file`. None if the file system has no such
/// thing, which is not a failure to read them.
fn extended(file: &File) -> io::Result<Extended> {
    let names = match sized(|buf, size| list(file, buf, size)) {
        Err(e) if is_unsupported(&e) => return Ok(Extended::new()),
        names => names?,
    };
    let mut held = Extended::new();
    for name in names.split_inclusive(|byte| *byte == 0) {
        let name = CStr::from_bytes_with_nul(name).map_err(io::Error::other)?;
        if KEPT_BY_THE_SYSTEM.contains(&name) {
            continue;
        }
        match sized(|buf, size| get(file, name, buf, size)) {
            Ok(value) => {
                held.insert(name.to_owned(), value);
            }
            // Taken off since the names were listed, or a name some file
            // systems list for every file.
            Err(e) if is_unsupported(&e) || e.raw_os_error() == Some(NO_SUCH_ATTRIBUTE) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(held)
}

fn is_unsupported(e: &io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|code| code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
}

/// What `call` has to give, asked for its size first. More than that by the
/// time there is a buffer for it is an error like any other.
fn sized(call: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    let len = |answer| usize::try_from(answer).map_err(|_| io::Error::last_os_error());
    let mut buf = vec![0; len(call(std::ptr::null_mut(), 0))?];
    if !buf.is_empty() {
        let held = len(call(buf.as_mut_ptr(), buf.len()))?;
        buf.truncate(held);
    }
    Ok(buf)
}

fn done(status: c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// The four calls. `buf` is null or has room for `size` bytes, and a `size` of 0
// asks how many there are.

fn list(file: &File, buf: *mut u8, size: usize) -> isize {
    let (fd, buf) = (file.as_raw_fd(), buf.cast::<c_char>());
    // SAFETY: the descriptor is open for as long as `file` is borrowed, and at
    // most `size` bytes are written to `buf`.
    #[cfg(target_os = "linux")]
    return unsafe { libc::flistxattr(fd, buf, size) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return unsafe { libc::flistxattr(fd, buf, size, 0) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, buf, size);
        0
    }
}

fn get(file: &File, name: &CStr, buf: *mut u8, size: usize) -> isize {
    let (fd, name, buf) = (file.as_raw_fd(), name.as_ptr(), buf.cast::<c_void>());
    // SAFETY: the descriptor is open for as long as `file` is borrowed, `name`
    // ends in a NUL, and at most `size` bytes are written to `buf`.
    #[cfg(target_os = "linux")]
    return unsafe { libc::fgetxattr(fd, name, buf, size) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return unsafe { libc::fgetxattr(fd, name, buf, size, 0, 0) };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, name, buf, size);
        0
    }
}

fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
    let (fd, name) = (file.as_raw_fd(), name.as_ptr());
    let (from, size) = (value.as_ptr().cast::<c_void>(), value.len());
    // SAFETY: the descriptor is open for as long as `file` is borrowed, `name`
    // ends in a NUL, and `from` has `size` bytes.
    #[cfg(target_os = "linux")]
    return done(unsafe { libc::fsetxattr(fd, name, from, size, 0) });
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return done(unsafe { libc::fsetxattr(fd, name, from, size, 0, 0) });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, name, from, size);
        done(0)
    }
}

fn remove(file: &File, name: &CStr) -> io::Result<()> {
    let (fd, name) = (file.as_raw_fd(), name.as_ptr());
    // SAFETY: the descriptor is open for as long as `file` is borrowed, and
    // `name` ends in a NUL.
    #[cfg(target_os = "linux")]
    return done(unsafe { libc::fremovexattr(fd, name) });
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    return done(unsafe { libc::fremovexattr(fd, name, 0) });
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (fd, name);
        done(0)
    }
}

/// Whether `file` has an access control list that [`extended`] does not show.
#[cfg(target_os = "macos")]
fn has_acl(file: &File) -> io::Result<bool> {
    /// `ACL_TYPE_EXTENDED` in `sys/acl.h`, the only kind there is.
    const EXTENDED: c_int = 0x100;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> c_int;
    }
    // SAFETY: the descriptor is open for as long as `file` is borrowed. What
    // comes back is null or a list that is ours to free.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), EXTENDED) };
    if !acl.is_null() {
        // SAFETY: from the call above, and not used again.
        unsafe { acl_free(acl) };
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    // `ENOENT` is how it says that there is none.
    if e.raw_os_error() == Some(libc::ENOENT) || is_unsupported(&e) {
        Ok(false)
    } else {
        Err(e)
    }
}

#[cfg(not(target_os = "macos"))]
fn has_acl(_: &File) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::local::LocalHost;
    use std::path::PathBuf;

    const NOTE: &CStr = c"user.tty7.note";

    /// A file `doc.txt` with mode 0640, in a directory of its own.
    fn doc() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        (dir, path)
    }

    fn save(path: &Path) {
        LocalHost::new().write_file(path, b"new").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
        let beside = std::fs::read_dir(path.parent().unwrap()).unwrap();
        assert_eq!(beside.count(), 1, "nothing is left beside the file");
    }

    fn inode(path: &Path) -> u64 {
        std::fs::metadata(path).unwrap().ino()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn attributes(path: &Path) -> Extended {
        extended(&File::open(path).unwrap()).unwrap()
    }

    /// Whether the file at `path` could be given the attribute. Not every file
    /// system the tests may run on has them.
    fn mark(path: &Path, name: &CStr, value: &[u8]) -> bool {
        match set(&File::open(path).unwrap(), name, value) {
            Err(e) if is_unsupported(&e) => {
                eprintln!("skipped: no {name:?} here");
                false
            }
            set => {
                set.unwrap();
                true
            }
        }
    }

    fn is_root() -> bool {
        // SAFETY: `geteuid` takes nothing and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// A group we are in that is not the one of the file at `path`.
    fn another_group(path: &Path) -> Option<u32> {
        let mut groups = [0; 256];
        // SAFETY: there is room for as many as it is told.
        let n = unsafe { libc::getgroups(groups.len() as c_int, groups.as_mut_ptr()) };
        let own = std::fs::metadata(path).unwrap().gid();
        let groups = &groups[..usize::try_from(n).unwrap_or(0)];
        let other = groups.iter().copied().find(|gid| *gid != own);
        if other.is_none() {
            eprintln!("skipped: in no second group");
        }
        other
    }

    #[test]
    fn a_save_keeps_the_files_group() {
        let (_dir, path) = doc();
        let Some(gid) = another_group(&path) else {
            return;
        };
        std::os::unix::fs::chown(&path, None, Some(gid)).unwrap();
        let before = inode(&path);
        save(&path);
        let md = std::fs::metadata(&path).unwrap();
        assert_eq!(md.gid(), gid);
        assert_eq!(md.mode() & 0o7777, 0o640);
        assert_ne!(md.ino(), before, "and it is still replaced in one step");
    }

    #[test]
    fn a_save_keeps_extended_attributes() {
        let (_dir, path) = doc();
        if !mark(&path, NOTE, b"\0a \xff note") {
            return;
        }
        assert!(mark(&path, c"user.tty7.empty", b""));
        let (before, held) = (inode(&path), attributes(&path));
        assert!(held.len() >= 2);
        save(&path);
        assert_eq!(attributes(&path), held);
        assert_eq!(mode(&path), 0o640);
        assert_ne!(inode(&path), before, "and it is still replaced in one step");
    }

    /// `rw-` for the owner, `r--` for user 12345 and for the group, nothing for
    /// others, in the format the kernel keeps it in.
    #[cfg(target_os = "linux")]
    fn acl() -> Vec<u8> {
        let mut acl = 2u32.to_le_bytes().to_vec();
        let nobody = u32::MAX;
        for (tag, may, id) in [
            (0x01u16, 6u16, nobody),
            (0x02, 4, 12345),
            (0x04, 4, nobody),
            (0x10, 4, nobody),
            (0x20, 0, nobody),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(may.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        acl
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_keeps_an_access_control_list() {
        const ACL: &CStr = c"system.posix_acl_access";
        let (_dir, path) = doc();
        if !mark(&path, ACL, &acl()) {
            return;
        }
        let before = inode(&path);
        save(&path);
        assert_eq!(attributes(&path).get(ACL), Some(&acl()));
        assert_eq!(mode(&path), 0o640);
        assert_ne!(inode(&path), before, "and it is still replaced in one step");
    }

    /// What a directory gives to files created in it is for new files. One that
    /// was there without it does not get it by being saved.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_adds_no_access_control_list() {
        let (dir, path) = doc();
        if !mark(dir.path(), c"system.posix_acl_default", &acl()) {
            return;
        }
        let (before, held) = (inode(&path), attributes(&path));
        save(&path);
        assert_eq!(attributes(&path), held);
        assert_eq!(mode(&path), 0o640);
        assert_ne!(inode(&path), before, "and it is still replaced in one step");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_save_keeps_an_access_control_list() {
        let (_dir, path) = doc();
        let entry = "everyone allow read";
        let added = std::process::Command::new("/bin/chmod")
            .args(["+a", entry])
            .arg(&path)
            .status();
        assert!(added.unwrap().success());
        assert!(has_acl(&File::open(&path).unwrap()).unwrap());
        save(&path);
        let listed = std::process::Command::new("/bin/ls")
            .arg("-le")
            .arg(&path)
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        assert!(listed.contains(entry), "{listed}");
    }

    /// A file whose attributes cannot be read keeps them by staying the file it
    /// is.
    #[test]
    fn a_file_that_cannot_be_looked_at_is_written_in_place() {
        if is_root() {
            return; // Root reads through any mode.
        }
        let (_dir, path) = doc();
        let marked = mark(&path, NOTE, b"note");
        let allow = |mode| {
            std::fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        };
        allow(0o200);
        let before = inode(&path);
        LocalHost::new().write_file(&path, b"new").unwrap();
        assert_eq!(inode(&path), before);
        assert_eq!(mode(&path), 0o200);
        allow(0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(attributes(&path).contains_key(NOTE), marked);
    }

    /// Whatever kept a step from working, a difference that is left is found.
    #[test]
    fn files_that_differ_in_anything_but_content_are_not_the_same() {
        let (_dir, a) = doc();
        let (_other, b) = doc();
        let alike = || same(&File::open(&a).unwrap(), &File::open(&b).unwrap()).unwrap();
        std::fs::write(&b, "other content").unwrap();
        assert!(alike());

        std::fs::set_permissions(&b, Permissions::from_mode(0o644)).unwrap();
        assert!(!alike(), "the mode");
        std::fs::set_permissions(&b, Permissions::from_mode(0o640)).unwrap();
        assert!(alike());

        if let Some(gid) = another_group(&a) {
            std::os::unix::fs::chown(&b, None, Some(gid)).unwrap();
            assert!(!alike(), "the group");
            // Not back to what it was: on macOS a file gets the group of its
            // directory, which can be one that we are not in.
            std::os::unix::fs::chown(&a, None, Some(gid)).unwrap();
            assert!(alike());
        }

        if mark(&b, NOTE, b"one") {
            assert!(!alike(), "an attribute only one of them has");
            assert!(mark(&a, NOTE, b"two"));
            assert!(!alike(), "its value");
            assert!(mark(&a, NOTE, b"one"));
            assert!(alike());
        }
    }

    /// Closing the file again would come too late for whoever opened it, so
    /// this is about what `try_to_take_on` leaves, not `take_on`.
    #[test]
    fn a_file_that_did_not_get_the_group_is_never_opened_to_its_own() {
        if is_root() {
            return; // Root gives a file to any group.
        }
        let (_dir, path) = doc();
        std::fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let marked = mark(&path, NOTE, b"note");
        // Root's, with a mode that lets everybody read it.
        let somebody_elses = Path::new("/");
        let new = File::open(&path).unwrap();
        let its_group = std::fs::metadata(somebody_elses).unwrap().gid();
        if fchown(&new, None, Some(its_group)).is_ok() {
            return; // One can be in that group without being root.
        }
        assert!(try_to_take_on(somebody_elses, &new).is_err());
        assert_eq!(mode(&path), 0o600);
        // Nor is anything done that comes after the group. A list, which could
        // open the file as well, would be.
        assert_eq!(attributes(&path).contains_key(NOTE), marked);
    }

    /// Not on macOS, where a pipe takes attributes like any other file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_did_not_get_an_attribute_is_never_opened_to_others() {
        use std::os::unix::ffi::OsStrExt as _;
        let (dir, path) = doc();
        if !mark(&path, NOTE, b"note") {
            return;
        }
        // A pipe takes a group and a mode, but no attribute of that kind.
        let pipe = dir.path().join("pipe");
        let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name ends in a null and lives until the call is over.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Both ends, or it would wait for the other one.
        let new = File::options().read(true).write(true).open(&pipe).unwrap();
        assert!(try_to_take_on(&path, &new).is_err());
        assert_eq!(mode(&pipe), 0o600);
    }

    #[test]
    fn what_cannot_be_made_the_same_is_refused_and_closed_to_others() {
        let (dir, path) = doc();
        // A directory takes the group and the mode, and stays a directory.
        let new = File::open(dir.path()).unwrap();
        assert!(take_on(&path, &new).is_err());
        assert_eq!(new.metadata().unwrap().mode() & 0o7777, 0o600);
        // Or it cannot be entered to clear it away.
        new.set_permissions(Permissions::from_mode(0o700)).unwrap();
    }
}
