//! What the tree shows when a folder in it is deleted and made again, and when
//! a folder in it cannot be watched.
#![cfg(test)]

use std::sync::atomic::Ordering;

use gpui::{Entity, TestAppContext, VisualTestContext};

use super::render_idle_gpui_tests::{files_panel_on, scratch, serial};
use super::*;
use crate::ui::mute_host::{MuteHost, Watches};

struct Tree {
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    root: PathBuf,
    _pane: crate::daemon::transport::Stream,
}

impl Tree {
    /// A tree of a folder with `gen` in it, which is open.
    fn new(cx: &mut TestAppContext, name: &str) -> Self {
        let root = scratch(name);
        std::fs::create_dir(root.join("gen")).unwrap();
        std::fs::write(root.join("gen/a.txt"), "").unwrap();
        let (app, vcx, pane) = files_panel_on(cx, &root);
        let mut tree = Tree {
            app,
            vcx,
            root,
            _pane: pane,
        };
        tree.toggle("gen");
        tree.shows(&["gen", "a.txt"]);
        tree
    }

    fn toggle(&mut self, name: &str) {
        let dir = self.root.join(name);
        self.app.update_in(&mut self.vcx, |app, _, cx| {
            app.file_tree_toggle_expand(&dir, cx)
        });
    }

    fn until(&mut self, what: &str, done: impl Fn(&mut Tty7App, &App) -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        loop {
            self.vcx.executor().advance_clock(REFRESH_DEBOUNCE);
            self.vcx.run_until_parked();
            if self.app.update(&mut self.vcx, |app, cx| done(app, cx)) {
                return;
            }
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn shows(&mut self, want: &[&str]) {
        self.until(&format!("it shows {want:?}"), |app, _| {
            let code = app.tab_code().expect("panel state");
            let rows = (app.file_tree).visible_rows(HostId::LOCAL, &code.roots, &code.expanded);
            let rows = rows.iter().filter(|r| r.note.is_none() && !r.is_root);
            rows.map(|r| r.entry.name.clone()).collect::<Vec<_>>() == want
        });
    }

    /// Goes over to a machine that watches the folders, but says that one of
    /// them could not be if there is a reason why.
    fn watched_by(&mut self, refused: Option<std::io::ErrorKind>) -> Arc<Watches> {
        let machine = MuteHost::new(HostId::LOCAL);
        let watches = machine.watches(refused);
        self.goes_to(machine);
        let asked = watches.clone();
        self.until("it is asked to watch", move |app, _| {
            app.file_tree.watch.is_some() && !asked.asked.lock().unwrap().is_empty()
        });
        watches
    }

    fn goes_to(&mut self, machine: Arc<MuteHost>) {
        self.app.update(&mut self.vcx, |_, cx| {
            crate::ui::host_registry::HostRegistry::insert(cx, machine);
            cx.notify();
        });
    }

    fn idle(&mut self) {
        self.until("no request is under way", |app, _| {
            !app.file_tree.watch_busy
        });
    }

    fn failing(&mut self) -> bool {
        let app = &self.app;
        app.update(&mut self.vcx, |app, cx| app.file_tree_watch_failing(cx))
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The folder stays open in the tree while it is gone, and nothing in it
/// changes once it is back.
#[gpui::test]
fn a_folder_that_was_made_again_is_listed_again(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "made-again");
    let (dir, aside) = (tree.root.join("gen"), scratch("made-again-aside"));
    std::fs::write(aside.join("b.txt"), "").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    tree.shows(&[]);
    std::fs::rename(&aside, &dir).unwrap();
    tree.shows(&["gen", "b.txt"]);
    std::fs::write(dir.join("c.txt"), "").unwrap();
    tree.shows(&["gen", "b.txt", "c.txt"]);
}

#[gpui::test]
fn a_folder_that_gets_no_watch_costs_the_others_nothing(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "no-watch");
    for name in ["new", "newer"] {
        std::fs::create_dir(tree.root.join(name)).unwrap();
    }
    tree.shows(&["gen", "a.txt", "new", "newer"]);
    let watches = tree.watched_by(None);
    assert!(!tree.failing());

    *watches.refused.lock().unwrap() = Some(std::io::ErrorKind::Other);
    tree.toggle("new");
    tree.until("it says that something is not refreshed", |app, cx| {
        app.file_tree_watch_failing(cx)
    });
    std::fs::write(tree.root.join("gen/b.txt"), "").unwrap();
    tree.shows(&["gen", "a.txt", "b.txt", "new", "newer"]);

    // It does not ask again with every frame.
    let asked = || watches.asked.lock().unwrap().len();
    let before = asked();
    for _ in 0..20 {
        tree.app.update(&mut tree.vcx, |_, cx| cx.notify());
        tree.vcx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(asked() <= before + 2);

    // A folder that is opened does not wait for the next try, not even one that
    // is opened before the answer to the last.
    tree.idle();
    let failures =
        |tree: &Tree| (tree.app).read_with(&tree.vcx, |app, _| app.file_tree.watch_retry.failures);
    let before = failures(&tree);
    let answers = watches.answers.lock().unwrap();
    (tree.app).update(&mut tree.vcx, |app, cx| app.file_tree_retry_watch(cx));
    tree.toggle("newer");
    tree.vcx.run_until_parked();
    assert_eq!(failures(&tree), before);
    drop(answers);
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    while failures(&tree) == before {
        assert!(Instant::now() < deadline, "never: it is refused");
        std::thread::sleep(std::time::Duration::from_millis(5));
        tree.vcx.run_until_parked();
    }
    let newer = tree.root.join("newer");
    let known = (watches.asked.lock().unwrap().iter()).any(|dirs| dirs.contains(&newer));
    assert!(known || (tree.app).read_with(&tree.vcx, |app, _| app.file_tree.watch_busy));

    // With both closed, the folders are those that were all watched before.
    tree.toggle("new");
    tree.idle();
    *watches.refused.lock().unwrap() = None;
    tree.toggle("newer");
    tree.until("it is all watched", |app, cx| {
        !app.file_tree_watch_failing(cx)
    });
}

/// Which it may watch still, though it did not say so when it refused another.
#[gpui::test]
fn a_tree_with_no_folder_left_gives_up_those_it_had(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "none-left");
    let watches = tree.watched_by(None);
    *watches.refused.lock().unwrap() = Some(std::io::ErrorKind::Other);
    tree.toggle("gen");
    tree.until("it says that something is not refreshed", |app, cx| {
        app.file_tree_watch_failing(cx)
    });
    tree.idle();
    tree.app.update(&mut tree.vcx, |app, cx| {
        app.tabs.iter_mut().for_each(|tab| tab.code = None);
        let host = app.active_host(cx).unwrap();
        app.file_tree_sync_watch(host, cx);
    });
    tree.until("it is asked to watch nothing", |_, _| {
        watches.asked.lock().unwrap().iter().any(Vec::is_empty)
    });
}

/// The folders have the same paths on both machines, so nothing but the machine
/// tells the answer of the one from that of the other.
#[gpui::test]
fn an_answer_of_the_machine_before_is_not_one_of_this(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "other-machine");
    let before = tree.watched_by(None);
    tree.idle();
    let watch = (tree.app).read_with(&tree.vcx, |app, _| app.file_tree.watch.clone().unwrap());
    // Whoever waits for an answer of it knows it by one of these.
    let waiting = Arc::weak_count(&watch);
    let late = before.answers.lock().unwrap();
    let asked = before.asked.lock().unwrap().len();
    tree.toggle("gen");
    tree.until("the one before is asked", |_, _| {
        before.asked.lock().unwrap().len() > asked
    });

    // This one is asked whatever the other does, and refuses.
    let now = tree.watched_by(Some(std::io::ErrorKind::Other));
    tree.until("it says that something is not refreshed", |app, cx| {
        app.file_tree_watch_failing(cx)
    });
    assert_eq!(Arc::weak_count(&watch), waiting + 1);
    drop(late);
    tree.until("the answer of the one before is in", |_, _| {
        Arc::weak_count(&watch) == waiting
    });
    assert!(tree.failing(), "the one before did not refuse");
    // Another refusal of this one can have come in since, but not undo this.
    let watched = (tree.app).read_with(&tree.vcx, |app, _| app.file_tree.watched.clone());
    assert_eq!(watched, HashSet::new(), "this one has watched nothing yet");
    *now.refused.lock().unwrap() = None;
    let root = HashSet::from([tree.root.clone()]);
    tree.until("this one watches", |app, cx| {
        app.file_tree.watched == root && !app.file_tree_watch_failing(cx)
    });
}

/// Nor does the one there is now have to wait because that one refused.
#[gpui::test]
fn a_refusal_of_the_connection_before_is_not_one_of_this(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "other-connection");
    let (before, now) = (MuteHost::new(HostId::LOCAL), MuteHost::new(HostId::LOCAL));
    let (refusing, watches) = (before.watches(None), now.watches(None));
    let mut unopened = refusing.unopened.lock().unwrap();
    tree.goes_to(before);
    tree.until("the one before is asked", |_, _| {
        refusing.opens.load(Ordering::SeqCst) > 0
    });
    tree.goes_to(now);
    tree.vcx.run_until_parked();
    *unopened = Some(std::io::ErrorKind::Other);
    drop(unopened);
    tree.until("this one watches", |app, cx| {
        assert!(!app.file_tree_watch_failing(cx), "this one did not refuse");
        app.file_tree.watch.is_some() && !watches.asked.lock().unwrap().is_empty()
    });
}

/// What came to be in it between its listing and its watch is told by nobody.
#[gpui::test]
fn a_folder_is_listed_again_once_it_is_watched(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "listed-before");
    let watches = tree.watched_by(None);
    tree.toggle("gen");
    let (root, gen_dir) = (tree.root.clone(), tree.root.join("gen"));
    tree.until("only the root is watched", |app, _| {
        app.file_tree.watched == HashSet::from([root.clone()])
    });

    let answers = watches.answers.lock().unwrap();
    tree.toggle("gen");
    tree.shows(&["gen", "a.txt"]);
    tree.until("it is asked to watch the folder", |_, _| {
        let asked = watches.asked.lock().unwrap();
        asked.last().is_some_and(|dirs| dirs.contains(&gen_dir))
    });
    // One under way would put the listing right by itself.
    tree.until("no listing is under way", |app, _| {
        app.file_tree.loads.is_empty()
    });
    tree.app.update(&mut tree.vcx, |app, _| {
        let children = &mut app.file_tree.children;
        children.insert(HostId::LOCAL, gen_dir.clone(), Vec::new());
    });
    drop(answers);
    tree.shows(&["gen", "a.txt"]);
}
