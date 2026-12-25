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

/// A watcher that has room for so many directories, and lets something happen
/// just before it watches one.
struct Stand {
    room: usize,
    before: fn(&Path),
    watched: HashSet<PathBuf>,
}

impl Watcher for Stand {
    fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
        unimplemented!()
    }

    fn watch(&mut self, dir: &Path, _: RecursiveMode) -> notify::Result<()> {
        (self.before)(dir);
        if !dir.is_dir() {
            return Err(notify::Error::path_not_found());
        }
        if self.watched.len() == self.room {
            return Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
        }
        self.watched.insert(dir.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, dir: &Path) -> notify::Result<()> {
        self.watched.remove(dir);
        Ok(())
    }

    fn kind() -> notify::WatcherKind {
        notify::WatcherKind::NullWatcher
    }
}

/// What [`start_watch`] makes, without the thread that tries again by itself.
fn bare(room: usize, before: fn(&Path)) -> LocalWatchInner {
    LocalWatchInner {
        watcher: Box::new(Stand {
            room,
            before,
            watched: HashSet::new(),
        }),
        poller: None,
        handler: Arc::new(|_| {}),
        dirs: Default::default(),
        touched: false,
    }
}

impl LocalWatchInner {
    fn settle_for(&mut self, given: &[PathBuf]) -> Settled {
        lock(&self.dirs).give(given);
        self.settle()
    }

    fn held(&self) -> HashSet<PathBuf> {
        lock(&self.dirs).held.clone()
    }
}

/// The directories above are watched for word of the ones asked for, and are
/// not to cost one of those its own watch.
#[test]
fn the_directories_asked_for_come_before_those_above() {
    let (_tmp, [ax, by, cz]) = dirs(["a/x", "b/y", "c/z"]);
    let mut inner = bare(2, |_| {});
    let one = [ax.clone()];
    let two = [ax.clone(), by.clone()];
    assert!(inner.settle_for(&one).failed.is_none());
    assert_eq!(inner.held().len(), if WATCHES_ABOVE { 2 } else { 1 });

    let settled = inner.settle_for(&two);
    assert!(settled.failed.is_none(), "{:?}", settled.failed);
    assert!(!settled.retry);
    assert_eq!(inner.held(), two.iter().cloned().collect());

    let settled = inner.settle_for(&[ax, by, cz]);
    assert_eq!(settled.failed.unwrap().kind(), io::ErrorKind::QuotaExceeded);
    assert!(settled.retry);
    assert_eq!(inner.held().len(), 2);
}

/// Whether `new` is looked for before or after `a` is watched, it was not there
/// yet, and by then nobody told.
#[test]
fn a_directory_that_comes_while_the_one_above_gets_its_watch_is_seen() {
    let (_tmp, [dir]) = dirs(["src"]);
    let (a, new) = (dir.join("a"), dir.join("a").join("new"));
    // The order is another one each time.
    for _ in 0..20 {
        fs::create_dir(&a).unwrap();
        let mut inner = bare(9, |dir| {
            if dir.ends_with("a") {
                fs::create_dir(dir.join("new")).unwrap();
            }
        });
        inner.settle_for(&[dir.clone()]);
        inner.settle_for(&[dir.clone(), a.clone(), new.clone()]);
        assert!(inner.held().contains(&new));
        fs::remove_dir_all(&a).unwrap();
    }
}

/// A watch without the thread that tries again by itself, and what it has
/// reported since that was last asked.
fn unthreaded(before: fn(&Path)) -> (LocalWatch, impl Fn() -> Vec<PathBuf>) {
    let (raw_tx, raw_rx) = mpsc::channel();
    let watch = LocalWatch {
        inner: Arc::new(Mutex::new(bare(9, before))),
        raw_tx,
        batch_tx: smol::channel::unbounded().0,
    };
    let reported = move || {
        let (tx, rx) = mpsc::channel();
        raw_rx.try_iter().for_each(|raw| tx.send(raw).unwrap());
        drop(tx);
        let (batch_tx, batch_rx) = smol::channel::unbounded();
        coalesce(
            rx,
            batch_tx,
            Default::default(),
            Weak::new(),
            Default::default(),
        );
        batch_rx.try_recv().unwrap_or_default()
    };
    (watch, reported)
}

/// The caller knows the directory as watched since long ago, and does not read
/// it because it asked once more.
#[test]
fn asking_again_reports_what_was_missed() {
    let (tmp, []) = dirs([]);
    let dir = tmp.path().join("gen");
    let (watch, reported) = unthreaded(|_| {});
    watch.set_dirs(&[dir.clone()]).unwrap();
    assert!(reported().is_empty());
    fs::create_dir(&dir).unwrap();
    watch.set_dirs(&[dir.clone()]).unwrap();
    assert_eq!(reported(), [dir]);
}

/// Where one stream tells of all directories, it starts over for each that is
/// added or taken away, and what happens in the others meanwhile is lost.
#[test]
fn those_that_another_one_interrupts_are_reported() {
    let (_tmp, [kept, other]) = dirs(["kept", "other"]);
    let both = [kept.clone(), other];
    let interrupted: &[PathBuf] = if WATCHES_GO_BY_PATH { &both[..1] } else { &[] };
    let (watch, reported) = unthreaded(|_| {});
    watch.set_dirs(&[kept.clone()]).unwrap();
    assert!(reported().is_empty());
    watch.set_dirs(&both).unwrap();
    assert_eq!(reported(), interrupted);
    watch.set_dirs(&both).unwrap();
    assert!(reported().is_empty(), "nothing was added or taken away");
    watch.set_dirs(&[kept]).unwrap();
    assert_eq!(reported(), interrupted);
}

/// The stream has started over by the time the other one turns out to be gone.
#[test]
fn those_that_a_failed_watch_interrupts_are_reported() {
    let (_tmp, [kept, gone]) = dirs(["kept", "gone"]);
    let both = [kept.clone(), gone];
    let interrupted: &[PathBuf] = if WATCHES_GO_BY_PATH { &both[..1] } else { &[] };
    let (watch, reported) = unthreaded(|dir| {
        if dir.ends_with("gone") {
            fs::remove_dir(dir).unwrap();
        }
    });
    watch.set_dirs(&[kept]).unwrap();
    assert!(reported().is_empty());
    watch.set_dirs(&both).unwrap();
    assert_eq!(reported(), interrupted);
    watch.set_dirs(&both).unwrap();
    assert!(reported().is_empty(), "it is known to be gone");
}

#[test]
fn nothing_is_missed_while_another_directory_comes_and_goes() {
    let (_tmp, [kept, other]) = dirs(["kept", "other"]);
    let both = [kept.clone(), other];
    let sub = LocalHost::new().watch(&both[..1]).unwrap();
    let mut names = Vec::new();
    for round in 0..20 {
        names.push(format!("{round:02}"));
        std::thread::scope(|s| {
            s.spawn(|| sub.set_dirs(&both[..1 + (round + 1) % 2]).unwrap());
            fs::write(kept.join(&names[round]), b"x").unwrap();
        });
        let want: Vec<&str> = names.iter().map(String::as_str).collect();
        follow(&sub, &kept, &want);
    }
}

/// What the file tree remembers may never come back, and is not to wake
/// anything up for as long as the window is open.
#[test]
fn a_missing_directory_is_polled_for_only_where_nothing_would_tell() {
    let (tmp, [there]) = dirs(["there"]);
    let missing = tmp.path().join("src").join("gen");
    let mut inner = bare(9, |_| {});
    let settled = inner.settle_for(&[there.clone(), missing.clone()]);
    assert!(settled.failed.is_none());
    assert_eq!(settled.late, [there.clone()]);
    assert_eq!(settled.retry, !WATCHES_ABOVE);

    fs::create_dir_all(&missing).unwrap();
    let settled = inner.settle();
    assert_eq!(settled.late, [missing]);
    assert!(!settled.retry);

    inner.settle_for(&[there.clone()]);
    let kept = [there, fs::canonicalize(tmp.path()).unwrap()];
    let kept = &kept[..if WATCHES_ABOVE { 2 } else { 1 }];
    assert_eq!(inner.held(), kept.iter().cloned().collect());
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

/// The two directories are below the same one, and neither name of that is
/// asked for. It has one watch, which must not go along with one of the two.
#[cfg(target_os = "linux")]
#[test]
fn one_directory_above_under_two_names_keeps_its_watch() {
    let (tmp, [real]) = dirs(["real"]);
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    for kept in [real.join("a"), link.join("b"), real.clone()] {
        let _ = (
            fs::remove_dir(real.join("a")),
            fs::remove_dir(real.join("b")),
        );
        let both = [real.join("a"), link.join("b")];
        let sub = LocalHost::new().watch(&both).unwrap();
        sub.set_dirs(&[kept.clone()]).unwrap();
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("a.txt"), b"x").unwrap();
        follow(&sub, &kept, &["a.txt"]);
        fs::remove_file(kept.join("a.txt")).unwrap();
    }
}

/// The one above is watched by its real path, and the link is what is asked for.
/// What is told of either is about both.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_above_that_goes_is_watched_again_under_its_other_name() {
    let (tmp, [x]) = dirs(["real/x"]);
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(tmp.path().join("real"), &link).unwrap();
    let dir = link.join("x").join("gen");
    for given in [vec![dir.clone()], vec![dir.clone(), link.clone()]] {
        let sub = LocalHost::new().watch(&given).unwrap();
        // With the link watched too, there is word of it even if it is held.
        let held = (given.len() > 1).then(|| fs::File::open(&x));
        fs::remove_dir(&x).unwrap();
        fs::create_dir(&x).unwrap();
        std::thread::sleep(COALESCE_WINDOW * 3);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        follow(&sub, &dir, &["a.txt"]);
        drop(held);
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(target_os = "linux")]
mod refused {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct Logger;

    impl log::Log for Logger {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            lock(&LOGGED).push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    /// A link to itself is there, and nobody can say what it is. It stands in for
    /// whatever else keeps a directory from being watched.
    #[test]
    fn a_directory_that_cannot_be_watched_is_an_error_until_it_can() {
        log::set_logger(&Logger).unwrap();
        log::set_max_level(log::LevelFilter::Warn);
        let (tmp, [open]) = dirs(["open"]);
        let (dir, new) = (tmp.path().join("circle"), tmp.path().join("new"));
        let circle = |at: &Path| std::os::unix::fs::symlink(&dir, at).unwrap();
        circle(&dir);
        let both = [open.clone(), dir.clone()];
        let sub = LocalHost::new().watch(&both).expect("one of them is");
        for _ in 0..2 {
            let refused = sub.set_dirs(&both).unwrap_err();
            assert!(refused.to_string().contains("circle"), "{refused}");
        }
        fs::write(open.join("a.txt"), b"x").unwrap();
        follow(&sub, &open, &["a.txt"]);

        // Each time it is another one, the watch is tried again. The log has the
        // error once.
        for _ in 0..3 {
            circle(&new);
            fs::rename(&new, &dir).unwrap();
            follow(&sub, &dir, &[]);
        }
        let logged = lock(&LOGGED).clone();
        let of_it = logged.iter().filter(|line| line.contains("circle"));
        assert_eq!(of_it.count(), 1, "{logged:?}");

        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        sub.set_dirs(&both).unwrap();
        fs::write(dir.join("b.txt"), b"x").unwrap();
        follow(&sub, &dir, &["b.txt"]);
    }

    fn set_mode(dir: &Path, mode: u32) {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A directory that is closed to us, until it has to be deleted. inotify
    /// wants to read what it watches, so it has no watch.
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
    fn a_directory_that_is_closed_to_the_user_is_no_error() {
        if root() {
            return;
        }
        let closed = Shut::new(0o000);
        let (open, shut) = (closed.tmp.path().join("open"), closed.dir.clone());
        let settled = bare(9, |_| {}).settle_for(&[shut.join("gen")]);
        assert!(settled.failed.is_none(), "{:?}", settled.failed);
        assert!(settled.retry);

        fs::create_dir(&open).unwrap();
        let both = [open.clone(), shut.clone()];
        let sub = LocalHost::new().watch(&both).unwrap();
        sub.set_dirs(&both).unwrap();
        fs::write(open.join("a.txt"), b"x").unwrap();
        follow(&sub, &open, &["a.txt"]);
        set_mode(&shut, 0o755);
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
