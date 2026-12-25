//! What a watch does when a directory of it cannot be watched, or is not the
//! one it was. The cases that hold on every host are in `conformance`.

use super::*;

const DEADLINE: Duration = Duration::from_secs(15);

/// Reads `dir` again on every batch that names it or something in it, until
/// that has shown exactly `want`.
fn follow(sub: &WatchSub, dir: &Path, want: &[&str]) {
    let deadline = Instant::now() + DEADLINE;
    let mut known = None;
    while Instant::now() < deadline {
        match sub.events().try_recv() {
            Ok(batch) if batch.iter().any(|p| p.starts_with(dir)) => {
                let names = names_in(dir);
                if names == want {
                    return;
                }
                known = Some(names);
            }
            Ok(_) => {}
            Err(smol::channel::TryRecvError::Empty) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(smol::channel::TryRecvError::Closed) => panic!("the watch closed"),
        }
    }
    panic!("{} holds {want:?}; last heard of: {known:?}", dir.display());
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    names.sort();
    names
}

fn dirs<const N: usize>(names: [&str; N]) -> (tempfile::TempDir, [PathBuf; N]) {
    let tmp = tempfile::TempDir::new().unwrap();
    let dirs = names.map(|name| {
        let dir = tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    });
    (tmp, dirs)
}

/// The system says nothing about a directory of its own going while something
/// still holds it: a shell that sits in it, for one.
#[cfg(unix)]
#[test]
fn a_directory_that_is_held_open_is_watched_again_too() {
    let (_tmp, [dir]) = dirs(["gen"]);
    let sub = LocalHost::new().watch(&[dir.clone()]).unwrap();
    let held = fs::File::open(&dir);
    fs::remove_dir(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a.txt"), b"x").unwrap();
    follow(&sub, &dir, &["a.txt"]);
    fs::write(dir.join("b.txt"), b"x").unwrap();
    follow(&sub, &dir, &["a.txt", "b.txt"]);
    drop(held);
    fs::write(dir.join("c.txt"), b"x").unwrap();
    follow(&sub, &dir, &["a.txt", "b.txt", "c.txt"]);
}

/// A build that swaps its output in: the directory that is there now arrived
/// whole, and the watch must not go along with the old one.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_that_another_took_the_place_of_is_watched() {
    let (tmp, [dir, new]) = dirs(["dist", "dist.new"]);
    fs::write(new.join("a.txt"), b"x").unwrap();
    let sub = LocalHost::new().watch(&[dir.clone()]).unwrap();
    fs::rename(&dir, tmp.path().join("dist.old")).unwrap();
    fs::rename(&new, &dir).unwrap();
    follow(&sub, &dir, &["a.txt"]);
    fs::write(dir.join("b.txt"), b"x").unwrap();
    follow(&sub, &dir, &["a.txt", "b.txt"]);
}

/// Nothing is written below it once it is there, so all there is to go by is
/// the word that its watch only starts now.
#[test]
fn a_directory_that_comes_back_whole_is_reported_itself() {
    let (tmp, [away]) = dirs(["away/gen"]);
    fs::write(away.join("a.txt"), b"x").unwrap();
    fs::write(away.join(".gitignore"), b"a.txt\n").unwrap();
    let root = tmp.path().join("src");
    let dir = root.join("gen");
    let rules: Arc<Mutex<GitignoreChain>> = Default::default();
    let (sub, _) = start_watch(&[dir.clone()], Arc::clone(&rules)).unwrap();
    // The rules of a directory are kept, also that it has none.
    let ignored = || lock(&rules).is_ignored(&dir.join("a.txt"), false, &root);
    assert!(!ignored());
    fs::rename(tmp.path().join("away"), &root).unwrap();
    follow(&sub, &dir, &[".gitignore", "a.txt"]);
    assert!(ignored());
}

/// Each has a watcher of its own, and one going is nothing to the other.
#[cfg(unix)]
#[test]
fn two_watches_of_one_directory_do_not_share_its_fate() {
    let (_tmp, [dir]) = dirs(["gen"]);
    let h = LocalHost::new();
    let (one, other) = (
        h.watch(&[dir.clone()]).unwrap(),
        h.watch(&[dir.clone()]).unwrap(),
    );
    fs::remove_dir(&dir).unwrap();
    drop(other);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a.txt"), b"x").unwrap();
    follow(&one, &dir, &["a.txt"]);
    fs::write(dir.join("b.txt"), b"x").unwrap();
    follow(&one, &dir, &["a.txt", "b.txt"]);
}

fn bare(given: &[PathBuf]) -> LocalWatchInner {
    let dirs = Arc::new(Mutex::new(WatchedDirs::default()));
    lock(&dirs).give(given);
    LocalWatchInner {
        watcher: notify::recommended_watcher(|_| {}).unwrap(),
        poller: None,
        handler: Arc::new(|_| {}),
        dirs,
    }
}

/// What the file tree remembers may never come back, and is not to wake
/// anything up for as long as the window is open.
#[test]
fn a_missing_directory_is_polled_for_only_where_nothing_would_tell() {
    let (tmp, [there]) = dirs(["there"]);
    let missing = tmp.path().join("src").join("gen");
    let mut inner = bare(&[there.clone(), missing.clone()]);
    let settled = inner.settle();
    assert!(settled.failed.is_none());
    assert_eq!(settled.late, [there.clone()]);
    assert_eq!(settled.retry, !WATCHES_ABOVE);

    fs::create_dir_all(&missing).unwrap();
    let settled = inner.settle();
    assert_eq!(settled.late, [missing]);
    assert!(!settled.retry);

    lock(&inner.dirs).give(&[there.clone()]);
    inner.settle();
    let held = lock(&inner.dirs).held.clone();
    let above = tmp.path().to_path_buf();
    let kept = [there, above];
    let kept = &kept[..if WATCHES_ABOVE { 2 } else { 1 }];
    assert_eq!(held, kept.iter().cloned().collect());
}

#[cfg(target_os = "linux")]
#[test]
fn one_directory_under_two_names_keeps_its_watch() {
    let (tmp, [real]) = dirs(["real/gen"]);
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(tmp.path().join("real"), &link).unwrap();
    let both = [link.clone(), real.clone()];
    let sub = LocalHost::new().watch(&both).unwrap();
    fs::remove_dir(&real).unwrap();
    fs::create_dir(&real).unwrap();
    fs::write(real.join("a.txt"), b"x").unwrap();
    follow(&sub, &real, &["a.txt"]);
    fs::write(real.join("b.txt"), b"x").unwrap();
    follow(&sub, &real, &["a.txt", "b.txt"]);

    sub.set_dirs(&[link.clone()]).unwrap();
    fs::write(link.join("c.txt"), b"x").unwrap();
    follow(&sub, &link, &["c.txt", "gen"]);
}

/// inotify wants to read a directory it watches, so one that is closed to us
/// stands in for every reason a watch can be refused.
#[cfg(target_os = "linux")]
mod refused {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn set_mode(dir: &Path, mode: u32) {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A directory that is closed to us, until it has to be deleted.
    struct Shut {
        tmp: tempfile::TempDir,
        dir: PathBuf,
    }

    impl Shut {
        fn new(mode: u32) -> Self {
            let (tmp, [dir]) = dirs(["shut"]);
            set_mode(&dir, mode);
            Shut { tmp, dir }
        }
    }

    impl Drop for Shut {
        fn drop(&mut self) {
            set_mode(&self.dir, 0o755);
        }
    }

    /// Root is refused nothing.
    fn root() -> bool {
        // SAFETY: `geteuid` takes nothing and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_directory_that_cannot_be_watched_is_an_error_until_it_can() {
        if root() {
            return;
        }
        let closed = Shut::new(0o000);
        let (open, shut) = (closed.tmp.path().join("open"), closed.dir.clone());
        fs::create_dir(&open).unwrap();
        let both = [open.clone(), shut.clone()];
        let sub = LocalHost::new().watch(&both).expect("one of them is");
        for _ in 0..2 {
            let refused = sub.set_dirs(&both).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
            assert!(refused.to_string().contains("shut"), "{refused}");
        }
        fs::write(open.join("a.txt"), b"x").unwrap();
        follow(&sub, &open, &["a.txt"]);

        set_mode(&shut, 0o755);
        sub.set_dirs(&both).unwrap();
        fs::write(shut.join("b.txt"), b"x").unwrap();
        follow(&sub, &shut, &["b.txt"]);
    }

    /// A missing directory below one that is closed to us: neither can be
    /// watched, so nothing tells when it is there.
    fn nothing_tells() -> (Shut, PathBuf) {
        let shut = Shut::new(0o300);
        let missing = shut.dir.join("gen");
        (shut, missing)
    }

    fn make_whole(dir: &Path) {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
    }

    #[test]
    fn a_directory_nothing_tells_of_is_tried_again() {
        if root() {
            return;
        }
        let (_shut, dir) = nothing_tells();
        let sub = LocalHost::new().watch(&[dir.clone()]).unwrap();
        // Until the first try is over, so that it takes another one.
        std::thread::sleep(REWATCH_FIRST * 3 / 2);
        make_whole(&dir);
        follow(&sub, &dir, &["a.txt"]);
        fs::write(dir.join("b.txt"), b"x").unwrap();
        follow(&sub, &dir, &["a.txt", "b.txt"]);
    }

    #[test]
    fn a_busy_directory_does_not_hold_the_others_up() {
        if root() {
            return;
        }
        let (shut, dir) = nothing_tells();
        let busy = shut.tmp.path().join("busy");
        fs::create_dir(&busy).unwrap();
        let sub = LocalHost::new()
            .watch(&[dir.clone(), busy.clone()])
            .unwrap();
        make_whole(&dir);
        let deadline = Instant::now() + DEADLINE;
        while !matches!(sub.events().try_recv(), Ok(batch) if batch.contains(&dir)) {
            assert!(Instant::now() < deadline, "it is never tried again");
            fs::write(busy.join("log"), b"x").unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The tree takes a folder that is closed to the user for no trouble of its
    /// watcher, so that must not be all it hears of.
    #[test]
    fn of_two_reasons_the_one_that_is_not_about_the_user_is_given() {
        if root() {
            return;
        }
        let shut = Shut::new(0o000);
        let circle = shut.tmp.path().join("circle");
        std::os::unix::fs::symlink(&circle, &circle).unwrap();
        for _ in 0..20 {
            let sub = LocalHost::new().watch(&[]).unwrap();
            let refused = sub
                .set_dirs(&[shut.dir.clone(), circle.clone()])
                .unwrap_err();
            assert_ne!(refused.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    /// The caller knows the directory as watched since long ago, and does not
    /// read it because it asked once more.
    #[test]
    fn asking_again_reports_what_was_missed() {
        if root() {
            return;
        }
        let (_shut, dir) = nothing_tells();
        let sub = LocalHost::new().watch(&[dir.clone()]).unwrap();
        make_whole(&dir);
        sub.set_dirs(&[dir.clone()]).unwrap();
        follow(&sub, &dir, &["a.txt"]);
    }

    #[test]
    fn the_thread_ends_with_the_watch() {
        if root() {
            return;
        }
        let (shut, waiting) = nothing_tells();
        for dir in [waiting, shut.tmp.path().to_path_buf()] {
            let (sub, thread) = start_watch(&[dir], Default::default()).unwrap();
            drop(sub);
            let deadline = Instant::now() + DEADLINE;
            while !thread.is_finished() {
                assert!(Instant::now() < deadline, "it is still there");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
