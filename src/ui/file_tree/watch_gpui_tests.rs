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
        self.app.update(&mut self.vcx, |app, cx| {
            crate::ui::host_registry::HostRegistry::insert(cx, machine);
            cx.notify();
            app.file_tree.watch = None;
            app.file_tree.watched.clear();
        });
        let asked = watches.clone();
        self.until("it is asked to watch", move |app, _| {
            app.file_tree.watch.is_some() && asked.asked.load(Ordering::SeqCst) > 0
        });
        watches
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
    let asked = watches.asked.load(Ordering::SeqCst);
    for _ in 0..20 {
        tree.app.update(&mut tree.vcx, |_, cx| cx.notify());
        tree.vcx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(watches.asked.load(Ordering::SeqCst) <= asked + 2);

    // A folder that is opened does not wait for the next try.
    tree.until("no request is under way", |app, _| {
        !app.file_tree.watch_busy
    });
    let newer = tree.root.join("newer");
    tree.toggle("newer");
    tree.vcx.run_until_parked();
    let asked_for = (tree.app).read_with(&tree.vcx, |app, _| app.file_tree.watch_want.clone());
    assert!(asked_for.contains(&newer));

    // With both closed, the folders are those that were all watched before.
    tree.toggle("new");
    tree.until("no request is under way", |app, _| {
        !app.file_tree.watch_busy
    });
    *watches.refused.lock().unwrap() = None;
    tree.toggle("newer");
    tree.until("it is all watched", |app, cx| {
        !app.file_tree_watch_failing(cx)
    });
}

/// Its row says why it is not listed, and the rest of the tree is fine.
#[gpui::test]
fn a_folder_closed_to_the_user_is_not_a_tree_that_does_not_refresh(cx: &mut TestAppContext) {
    let _serial = serial();
    let mut tree = Tree::new(cx, "closed-folder");
    let watches = tree.watched_by(Some(std::io::ErrorKind::PermissionDenied));
    assert!(!tree.failing());
    let asked = watches.asked.load(Ordering::SeqCst);
    tree.vcx.executor().advance_clock(WATCH_RETRY_MAX);
    std::fs::write(tree.root.join("gen/b.txt"), "").unwrap();
    tree.shows(&["gen", "a.txt", "b.txt"]);
    assert_eq!(watches.asked.load(Ordering::SeqCst), asked);
}
