//! What the editor calls saved, against a machine that holds one file in
//! memory: the bytes a save writes, whether the buffer is clean after it, what
//! a close that waited for it does, and what a file read again may replace.

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui::{ClipboardItem, Entity, TestAppContext, VisualTestContext};
use gpui_component::input::{Paste, Redo, SelectAll, Undo};
use tty7_core::host::{
    ContentLimits, ContentQuery, ContentResults, Entry, Host, Meta, Output, SearchHit,
    ShellInventory,
};

use super::*;
use crate::ui::app::quit_gpui_tests::{Win, launch, left, open_window};
use crate::ui::windows::ServerAtQuit;

const PATH: &str = "/disk/notes.txt";

/// The machine. Not this one, so nothing but the test looks at the file; and
/// every write has a time of its own.
#[derive(Default)]
struct OneFileHost {
    file: Mutex<(Vec<u8>, i64)>,
    /// Something else writes this right after the next read, or write.
    after_read: Mutex<Option<&'static [u8]>>,
    after_write: Mutex<Option<&'static [u8]>>,
    /// A read has the bytes, a write is about to change them, and one that has
    /// is about to say so, when they stop here for a test that holds one of
    /// these.
    reading: Mutex<()>,
    writing: Mutex<()>,
    written: Mutex<()>,
    reads: AtomicUsize,
    looks: AtomicUsize,
    gone: AtomicBool,
    /// It says of no file when it was written.
    timeless: AtomicBool,
}

impl OneFileHost {
    fn holding(bytes: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            file: Mutex::new((bytes.to_vec(), 1)),
            ..Self::default()
        })
    }

    fn has(&self, p: &Path) -> io::Result<()> {
        match p == Path::new(PATH) && !self.gone.load(Ordering::SeqCst) {
            true => Ok(()),
            false => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.file.lock().unwrap().0.clone()
    }

    fn write(&self, bytes: &[u8]) {
        let mut file = self.file.lock().unwrap();
        *file = (bytes.to_vec(), file.1 + 1);
        self.gone.store(false, Ordering::SeqCst);
    }

    fn meta(&self) -> Meta {
        let file = self.file.lock().unwrap();
        Meta {
            is_dir: false,
            is_symlink: false,
            len: file.0.len() as u64,
            mtime: (!self.timeless.load(Ordering::SeqCst)).then_some(MTime {
                secs: file.1,
                nanos: 0,
            }),
            readonly: false,
        }
    }
}

fn elsewhere<T>() -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Host for OneFileHost {
    fn id(&self) -> HostId {
        HostId::from_connection_key("one-file")
    }

    fn separator(&self) -> char {
        '/'
    }

    fn is_absolute(&self, p: &Path) -> bool {
        p.to_string_lossy().starts_with('/')
    }

    fn read_dir(&self, _: &Path, _: Option<&Path>) -> io::Result<Vec<Entry>> {
        elsewhere()
    }

    fn stat(&self, p: &Path) -> io::Result<Meta> {
        self.looks.fetch_add(1, Ordering::SeqCst);
        self.has(p).map(|()| self.meta())
    }

    fn read_file(&self, p: &Path, _: u64) -> io::Result<Vec<u8>> {
        self.has(p)?;
        let bytes = self.bytes();
        if let Some(after) = self.after_read.lock().unwrap().take() {
            self.write(after);
        }
        self.reads.fetch_add(1, Ordering::SeqCst);
        let _held = self.reading.lock().unwrap();
        Ok(bytes)
    }

    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        Ok(p.to_path_buf())
    }

    fn search(
        &self,
        _: &[PathBuf],
        _: &str,
        _: usize,
        _: usize,
        _: bool,
    ) -> io::Result<Vec<SearchHit>> {
        elsewhere()
    }

    fn search_content(
        &self,
        _: &[PathBuf],
        _: &ContentQuery,
        _: &ContentLimits,
    ) -> io::Result<ContentResults> {
        elsewhere()
    }

    fn write_file(&self, _: &Path, bytes: &[u8]) -> io::Result<Meta> {
        let _held = self.writing.lock().unwrap();
        self.write(bytes);
        let meta = self.meta();
        if let Some(after) = self.after_write.lock().unwrap().take() {
            self.write(after);
        }
        let _held = self.written.lock().unwrap();
        Ok(meta)
    }

    fn create_file_new(&self, _: &Path) -> io::Result<()> {
        elsewhere()
    }

    fn create_dir(&self, _: &Path, _: bool) -> io::Result<()> {
        elsewhere()
    }

    fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
        elsewhere()
    }

    fn remove(&self, _: &Path, _: bool) -> io::Result<()> {
        elsewhere()
    }

    fn repo_root(&self, _: &Path) -> io::Result<Option<PathBuf>> {
        Ok(None)
    }

    fn git(&self, _: &Path, _: &[&str]) -> io::Result<Output> {
        elsewhere()
    }

    fn shells(&self) -> io::Result<ShellInventory> {
        elsewhere()
    }

    fn watch(&self, _: &[PathBuf]) -> io::Result<WatchSub> {
        elsewhere()
    }
}

/// The file, open in the editor of a window with one tab.
struct OpenOnDisk {
    app: Entity<Tty7App>,
    vcx: VisualTestContext,
    disk: Arc<OneFileHost>,
    id: BufferId,
    _win: Win,
}

impl OpenOnDisk {
    fn holding(bytes: &[u8], cx: &mut TestAppContext) -> Self {
        launch(cx, false);
        let win = open_window(cx);
        let app = win.app.clone();
        let mut vcx = win.vcx.clone();
        let disk = OneFileHost::holding(bytes);
        let id = app.update_in(&mut vcx, |app, window, cx| {
            let Ok(loaded) = load_file(&*disk, PATH.into()) else {
                panic!("the file opens")
            };
            let tab = app.tabs[0].tree_id.get();
            app.editor_install(disk.clone(), loaded, tab, true, window, cx)
        });
        vcx.run_until_parked();
        Self {
            app,
            vcx,
            disk,
            id,
            _win: win,
        }
    }

    fn read<T>(&mut self, f: impl FnOnce(&OpenFile, &gpui::App) -> T) -> T {
        let id = self.id;
        self.app
            .read_with(&self.vcx, |app, cx| f(app.buffer(id).unwrap(), cx))
    }

    fn text(&mut self) -> String {
        self.read(|f, cx| f.input.read(cx).text().to_string())
    }

    fn dirty(&mut self) -> bool {
        self.read(|f, _| f.dirty)
    }

    fn act(&mut self, action: &dyn gpui::Action) {
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            assert!(app.editor_dispatch(action, window, cx));
        });
        self.vcx.run_until_parked();
    }

    /// At the start of the file, where the cursor is when it opens, or over
    /// the whole of it once that is selected.
    fn paste(&mut self, text: &str) {
        self.vcx
            .write_to_clipboard(ClipboardItem::new_string(text.into()));
        self.act(&Paste);
        assert!(self.text().starts_with(text), "pasted as it is");
    }

    fn conflict(&mut self) -> Option<DiskConflict> {
        self.read(|f, _| f.conflict)
    }

    /// What the watcher does when something else wrote the file.
    fn told_of_a_change(&mut self) {
        let disk = self.disk.clone();
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.editor.watch_host = Some(disk);
            app.editor_handle_external_change(Path::new(PATH), window, cx);
        });
    }

    /// The file is being read again, and `meanwhile` happens before that has
    /// landed.
    fn reload_and(
        &mut self,
        meanwhile: impl FnOnce(&mut Tty7App, BufferId, &mut Window, &mut Context<Tty7App>),
    ) {
        let (id, disk) = (self.id, self.disk.clone());
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            let before = app.buffer(id).unwrap().reload_seq;
            let seen = Observed::Present(disk.meta().mtime);
            app.editor_apply_external_change(disk.id(), Path::new(PATH), seen, window, cx);
            assert_ne!(app.buffer(id).unwrap().reload_seq, before, "reads it again");
            meanwhile(app, id, window, cx);
        });
    }

    /// Until the reload shows: in the text, or in the banner.
    fn wait_for_reload(&mut self, before: &str) {
        let id = self.id;
        self.wait(|app, cx| {
            let f = app.buffer(id).unwrap();
            f.conflict.is_some() || f.input.read(cx).text() != before
        });
    }

    /// A click on Reload in the banner.
    fn click_reload(&mut self) {
        self.click("editor-conflict-reload");
    }

    fn click(&mut self, button: &'static str) {
        let _ = self.vcx.update(|window, cx| window.draw(cx));
        let button = self.vcx.debug_bounds(button).unwrap();
        self.vcx
            .simulate_click(button.center(), gpui::Modifiers::none());
    }

    /// Until everything asked of the host has landed, for what shows nothing.
    /// An operation lets go of the host just before it hands in its answer, so
    /// another one is sent after it. For a test with no handle of its own on
    /// the host.
    fn settle(&mut self) {
        let disk = self.disk.clone();
        self.wait(|app, _| {
            let editor = &app.editor;
            let held = editor.buffers.len() + usize::from(editor.watch_host.is_some());
            Arc::strong_count(&disk) == held + 2
        });
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let landed = done.clone();
        self.app.update(&mut self.vcx, |_, cx| {
            HostOps::run(disk, cx, |_| (), move |_, (), _| landed.set(true));
        });
        self.wait(|_, _| done.get());
    }

    fn save(&mut self) {
        let id = self.id;
        self.app.update_in(&mut self.vcx, |app, window, cx| {
            app.editor_save_file(id, false, false, window, cx);
        });
        self.wait_for_save();
    }

    /// Until the save that is under way has landed.
    fn wait_for_save(&mut self) {
        let id = self.id;
        self.wait(|app, _| app.buffer(id).is_none_or(|f| !f.saving));
    }

    /// The host is asked on a real thread.
    fn wait(&mut self, landed: impl Fn(&Tty7App, &gpui::App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.vcx.run_until_parked();
            if self.app.read_with(&self.vcx, |app, cx| landed(app, cx)) {
                return;
            }
            assert!(Instant::now() < deadline, "never landed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Every pairing of a file's line endings with those of the text pasted into
/// it. What is on disk afterwards has the file's own throughout, and the
/// buffer matches it.
#[gpui::test]
fn a_file_is_clean_once_saved_whatever_line_endings_it_was_given(cx: &mut TestAppContext) {
    for (held, pasted, written) in [
        ("a\nb\n", "x\r\ny\r\n", "x\ny\na\nb\n"),
        ("a\r\nb\r\n", "x\ny\n", "x\r\ny\r\na\r\nb\r\n"),
        ("a\r\nb\r\n", "x\r\ny\r\n", "x\r\ny\r\na\r\nb\r\n"),
        // Mostly LF: the odd CRLF stays in the buffer, and goes on a save.
        ("a\nb\nc\r\nd\n", "x\n", "x\na\nb\nc\nd\n"),
        ("a\nb\nc\r\nd\n", "x\r\n", "x\na\nb\nc\nd\n"),
        // Mostly CRLF: the odd LF goes the other way.
        ("a\r\nb\r\nc\nd\r\n", "x\r\n", "x\r\na\r\nb\r\nc\r\nd\r\n"),
        // Only the `\r` next to the `\n` is part of the line break.
        ("a\nb\n", "x\r\r\ny\n", "x\r\ny\na\nb\n"),
    ] {
        let case = format!("{pasted:?} into {held:?}");
        let mut file = OpenOnDisk::holding(held.as_bytes(), cx);
        assert!(!file.dirty(), "{case}: just opened");

        file.paste(pasted);
        assert!(file.dirty(), "{case}: pasted");
        file.save();
        assert_eq!(
            String::from_utf8(file.disk.bytes()).unwrap(),
            written,
            "{case}"
        );
        assert!(!file.dirty(), "{case}: saved");

        // Away from the point that was saved, and back to it.
        file.act(&Undo);
        assert!(file.dirty(), "{case}: the paste undone");
        file.act(&Redo);
        assert!(!file.dirty(), "{case}: the paste redone");
    }
}

/// Undone back to what was read, a file is clean without a save too.
#[gpui::test]
fn a_mostly_lf_file_is_clean_again_once_an_edit_is_undone(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"a\nb\nc\r\nd\n", cx);
    file.paste("x\r\n");
    assert!(file.dirty());
    file.act(&Undo);
    assert_eq!(file.text(), "a\nb\nc\r\nd\n");
    assert!(!file.dirty());
}

/// The component keeps what was undone, and used to put it back at its old
/// offsets in a text that had been edited since.
#[gpui::test]
fn nothing_undone_before_an_edit_is_redone_after_it(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.paste("zero\n");
    file.act(&Undo);
    file.act(&SelectAll);
    file.paste("other\n");
    file.act(&Redo);
    assert_eq!(file.text(), "other\n");

    // The edit itself is undone and redone as ever.
    file.act(&Undo);
    assert_eq!(file.text(), "one\n");
    file.act(&Redo);
    assert_eq!(file.text(), "other\n");
}

/// The same lines with other line breaks are not an edit: a save would write
/// what is on disk already.
#[gpui::test]
fn the_same_text_with_other_line_endings_is_not_an_edit(cx: &mut TestAppContext) {
    for held in ["a\nb\n", "a\r\nb\r\n"] {
        let mut file = OpenOnDisk::holding(held.as_bytes(), cx);
        file.act(&SelectAll);
        file.paste("a\r\nb\r\n");
        assert!(!file.dirty(), "{held:?}");
        file.act(&SelectAll);
        file.paste("a\r\nb\r\nc\r\n");
        assert!(file.dirty(), "{held:?}: a line more");
    }
}

#[gpui::test]
fn save_and_close_closes_a_file_with_a_pasted_crlf(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"a\nb\n", cx);
    file.paste("x\r\ny\r\n");
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        app.editor_close_file(0, window, cx);
    });
    file.vcx.simulate_prompt_answer(t(L10nKey::Save));
    file.wait_for_save();
    assert_eq!(file.disk.bytes(), b"x\ny\na\nb\n");
    file.app
        .read_with(&file.vcx, |app, _| assert!(app.editor.buffers.is_empty()));
}

/// Each close that waits for its files to be saved goes ahead once they are.
#[gpui::test]
fn a_close_that_waited_for_a_pasted_crlf_to_be_saved_goes_ahead(cx: &mut TestAppContext) {
    for close in ["files", "tab", "pane", "window", "quit"] {
        let mut file = OpenOnDisk::holding(b"a\nb\n", cx);
        file.paste("x\r\ny\r\n");
        let id = file.id;
        let window = file.vcx.update(|window, _| window.window_handle());
        file.app.update_in(&mut file.vcx, |app, window, cx| {
            let tab = app.tabs[0].tree_id.get();
            let then = match close {
                "files" => AfterUnsaved::CloseFiles(tab, vec![id]),
                "tab" => AfterUnsaved::CloseTab(tab),
                "pane" => {
                    AfterUnsaved::ClosePane(app.tabs[0].pane.first_leaf().unwrap().entity_id())
                }
                "window" => AfterUnsaved::CloseWindow {
                    keep_workspace: false,
                },
                _ => AfterUnsaved::Quit(ServerAtQuit::Leave),
            };
            assert!(app.editor_guard_unsaved(vec![id], then, window, cx));
        });
        file.vcx.simulate_prompt_answer(t(L10nKey::Save));
        file.wait_for_save();
        assert_eq!(file.disk.bytes(), b"x\ny\na\nb\n", "{close}");

        let (waiting, files, tabs) = file.app.read_with(&file.vcx, |app, _| {
            (
                app.editor.waiters.len(),
                app.editor.buffers.len(),
                app.tabs.len(),
            )
        });
        assert_eq!(waiting, 0, "{close} still waits");
        match close {
            "files" => assert_eq!((files, tabs), (0, 1)),
            "tab" | "pane" => assert_eq!((files, tabs), (0, 0), "{close}"),
            "window" => assert!(!cx.windows().contains(&window), "still open"),
            _ => assert!(left(cx)),
        }
    }
}

/// Two writes close together: the second comes while the first is being read.
/// What is on screen is the first then, and the second is still news.
#[gpui::test]
fn a_write_during_a_reload_is_neither_missed_nor_saved_over(cx: &mut TestAppContext) {
    for save in [false, true] {
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.disk.write(b"two\n");
        *file.disk.after_read.lock().unwrap() = Some(b"three\n");
        file.told_of_a_change();
        file.wait_for_reload("one\n");
        assert_eq!(file.text(), "two\n");
        assert_eq!(file.disk.bytes(), b"three\n");
        let known = file.read(|f, _| f.disk_mtime);
        assert_ne!(known, file.disk.meta().mtime, "not read yet");

        if save {
            file.paste("mine ");
            file.save();
            assert!(file.vcx.has_pending_prompt(), "asks before writing over it");
            assert_eq!(file.disk.bytes(), b"three\n");
        } else {
            file.told_of_a_change();
            file.wait_for_reload("two\n");
            assert_eq!(file.text(), "three\n");
            assert!(!file.dirty());
        }
    }
}

/// An edit made while the file is read again is one like any other: it stays,
/// and the banner says that there is another version.
#[gpui::test]
fn an_edit_made_during_a_reload_stays(cx: &mut TestAppContext) {
    for edit in ["typed", "being composed", "line ending"] {
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.disk.write(b"two\n");
        let seen = file.disk.meta().mtime;
        file.reload_and(|app, id, window, cx| {
            let input = app.buffer(id).unwrap().input.clone();
            match edit {
                "typed" => input.update(cx, |state, cx| {
                    state.replace_text_in_range(None, "x", window, cx)
                }),
                // An input method's text, not committed yet.
                "being composed" => input.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "x", None, window, cx)
                }),
                _ => app.toggle_line_ending(cx),
            }
        });
        let edited = file.text();
        assert_eq!(
            edited,
            if edit == "line ending" {
                "one\n"
            } else {
                "xone\n"
            }
        );
        file.wait_for_reload(&edited);
        assert_eq!(file.text(), edited, "{edit}");
        assert_eq!(file.conflict(), Some(DiskConflict::Changed(seen)), "{edit}");
    }
}

/// The file has other text, and Overwrite is writing this buffer over that.
#[gpui::test]
fn a_reload_leaves_text_that_is_being_saved(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.disk.write(b"two\n");
    let seen = file.disk.meta().mtime;
    let disk = file.disk.clone();
    let writing = disk.writing.lock().unwrap();
    file.reload_and(|app, id, window, cx| app.editor_save_file(id, false, true, window, cx));
    file.wait_for_reload("one\n");
    assert_eq!(file.text(), "one\n");
    assert_eq!(file.conflict(), Some(DiskConflict::Changed(seen)));

    drop(writing);
    file.wait_for_save();
    assert_eq!(disk.bytes(), b"one\n");
    assert_eq!(file.conflict(), None, "settled by the save");
    assert!(!file.dirty());
}

/// What a reload read is older than a save that has landed since.
#[gpui::test]
fn a_reload_does_not_take_back_a_save_that_came_after_it(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.disk.write(b"two\n");
    let disk = file.disk.clone();
    let reading = disk.reading.lock().unwrap();
    file.reload_and(|_, _, _, _| {});
    file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
    file.paste("mine ");
    let id = file.id;
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        app.editor_save_file(id, false, true, window, cx);
    });
    file.wait_for_save();
    assert_eq!(disk.bytes(), b"mine one\n");

    drop(reading);
    drop(disk);
    file.settle();
    assert_eq!(file.text(), "mine one\n");
    assert!(!file.dirty());
    let known = file.read(|f, _| f.disk_mtime);
    assert_eq!(known, file.disk.meta().mtime);
}

/// The buffer went on to another path while its old one was being read.
#[gpui::test]
fn a_reload_of_the_path_a_buffer_had_before_is_dropped(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.disk.write(b"two\n");
    let host = file.disk.id();
    file.reload_and(|app, _, _, cx| {
        app.editor_path_moved(host, Path::new(PATH), Path::new("/disk/moved.txt"), cx);
    });
    file.settle();
    assert_eq!(file.text(), "one\n");
    assert_eq!(file.conflict(), None);
}

/// Reload on the banner is asked for with the edits in view: they go.
#[gpui::test]
fn reload_on_the_banner_still_replaces_the_edits(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.paste("mine ");
    file.disk.write(b"two\n");
    file.told_of_a_change();
    file.wait(|app, _| app.active_buffer().unwrap().conflict.is_some());
    assert_eq!(file.text(), "mine one\n");

    file.click_reload();
    let id = file.id;
    file.wait(|app, _| app.buffer(id).unwrap().conflict.is_none());
    assert_eq!(file.text(), "two\n");
    assert!(!file.dirty());
}

/// Those typed while the file is being read were not in view when it was
/// asked for: they stay, and the banner asks again.
#[gpui::test]
fn reload_on_the_banner_leaves_what_is_typed_after_it(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.paste("mine ");
    file.disk.write(b"two\n");
    file.told_of_a_change();
    file.wait(|app, _| app.active_buffer().unwrap().conflict.is_some());
    let seen = file.conflict();

    let disk = file.disk.clone();
    let reading = disk.reading.lock().unwrap();
    file.click_reload();
    file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
    file.act(&SelectAll);
    file.paste("mine, later\n");
    drop(reading);
    drop(disk);
    file.settle();
    assert_eq!(file.text(), "mine, later\n");
    assert_eq!(file.conflict(), seen);

    file.click_reload();
    let id = file.id;
    file.wait(|app, _| app.buffer(id).unwrap().conflict.is_none());
    assert_eq!(file.text(), "two\n");
}

/// A file replaced by deleting it and writing it anew: that it was gone can
/// land after the reload of the new one was sent for. What it is now decides.
#[gpui::test]
fn a_file_found_gone_during_a_reload_is_looked_for_again(cx: &mut TestAppContext) {
    for (discard, gone) in [(false, false), (true, false), (false, true)] {
        let case = format!("discard: {discard}, gone: {gone}");
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        if discard {
            file.paste("mine ");
        }
        file.disk.write(b"two\n");
        let host = file.disk.id();
        let disk = file.disk.clone();
        let reading = disk.reading.lock().unwrap();
        let id = file.id;
        file.app.update_in(&mut file.vcx, |app, window, cx| {
            app.editor_reload_from_disk(id, discard, window, cx);
        });
        file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
        file.app.update_in(&mut file.vcx, |app, window, cx| {
            let path = Path::new(PATH);
            app.editor_apply_external_change(host, path, Observed::Missing, window, cx);
        });
        assert_eq!(file.conflict(), Some(DiskConflict::Deleted), "{case}");
        disk.gone.store(gone, Ordering::SeqCst);

        drop(reading);
        drop(disk);
        if gone {
            file.settle();
            assert_eq!(file.text(), "one\n");
            assert_eq!(file.conflict(), Some(DiskConflict::Deleted));
            continue;
        }
        file.wait(|app, _| app.buffer(id).unwrap().conflict.is_none());
        assert_eq!(file.text(), "two\n", "{case}");
        assert!(!file.dirty(), "{case}");
        let known = file.read(|f, _| f.disk_mtime);
        assert_eq!(known, file.disk.meta().mtime, "{case}");
        file.settle();
        assert_eq!(file.disk.reads.load(Ordering::SeqCst), 3, "{case}: once");
    }
}

/// Nobody clicked Reload: what is typed while the file is gone stays when it is
/// found again.
#[gpui::test]
fn looking_again_for_a_file_found_gone_keeps_what_was_typed(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.disk.write(b"two\n");
    let seen = Some(DiskConflict::Changed(file.disk.meta().mtime));
    let host = file.disk.id();
    let disk = file.disk.clone();
    let reading = disk.reading.lock().unwrap();
    file.reload_and(|_, _, _, _| {});
    file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        let path = Path::new(PATH);
        app.editor_apply_external_change(host, path, Observed::Missing, window, cx);
    });
    file.paste("mine ");

    drop(reading);
    drop(disk);
    let id = file.id;
    file.wait(|app, _| app.buffer(id).unwrap().conflict != Some(DiskConflict::Deleted));
    assert_eq!(file.text(), "mine one\n");
    assert_eq!(file.conflict(), seen);
}

/// The disk is seen to have changed again while a reload is on its way, by an
/// event or by a save. The banner is about that version from then on.
#[gpui::test]
fn a_reload_on_its_way_does_not_outrank_a_newer_change(cx: &mut TestAppContext) {
    for (clicked, seen_by_save) in [(false, false), (true, false), (false, true)] {
        let case = format!("clicked: {clicked}, seen by a save: {seen_by_save}");
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.disk.write(b"two\n");
        let disk = file.disk.clone();
        let reading = if clicked {
            file.paste("mine ");
            file.told_of_a_change();
            file.wait(|app, _| app.active_buffer().unwrap().conflict.is_some());
            let reading = disk.reading.lock().unwrap();
            file.click_reload();
            file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
            reading
        } else {
            let reading = disk.reading.lock().unwrap();
            file.reload_and(|_, _, _, _| {});
            file.wait(|_, _| disk.reads.load(Ordering::SeqCst) == 2);
            file.paste("mine ");
            reading
        };

        disk.write(b"three\n");
        let newer = Some(DiskConflict::Changed(disk.meta().mtime));
        if seen_by_save {
            file.save();
        } else {
            file.told_of_a_change();
        }
        file.wait(|app, _| app.active_buffer().unwrap().conflict == newer);
        drop(reading);
        drop(disk);
        file.settle();
        assert_eq!(file.conflict(), newer, "{case}");
        assert_eq!(file.text(), "mine one\n", "{case}");
    }
}

/// A change event about the version the banner is about already, while Reload
/// on it reads that version, does not undo the click.
#[gpui::test]
fn a_second_event_about_the_same_change_leaves_a_reload_alone(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.paste("mine ");
    file.disk.write(b"two\n");
    let seen = Observed::Present(file.disk.meta().mtime);
    let host = file.disk.id();
    let id = file.id;
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        let path = Path::new(PATH);
        app.editor_apply_external_change(host, path, seen, window, cx);
        app.editor_reload_from_disk(id, true, window, cx);
        app.editor_apply_external_change(host, path, seen, window, cx);
    });
    file.wait(|app, _| app.buffer(id).unwrap().conflict.is_none());
    assert_eq!(file.text(), "two\n");
}

/// The banner says that the file is gone, and it is there again by the time of
/// the save. Nobody has seen that one.
#[gpui::test]
fn a_save_of_a_deleted_file_asks_if_there_is_another_by_then(cx: &mut TestAppContext) {
    for (button, timeless) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("button: {button}, timeless: {timeless}");
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.paste("mine ");
        file.disk.timeless.store(timeless, Ordering::SeqCst);
        let host = file.disk.id();
        let mut save_once_gone = |meanwhile: &dyn Fn(&OneFileHost)| {
            file.disk.gone.store(true, Ordering::SeqCst);
            file.app.update_in(&mut file.vcx, |app, window, cx| {
                let path = Path::new(PATH);
                app.editor_apply_external_change(host, path, Observed::Missing, window, cx);
            });
            assert_eq!(file.conflict(), Some(DiskConflict::Deleted), "{case}");
            meanwhile(&file.disk);
            if button {
                file.click("editor-deleted-save");
                file.wait_for_save();
            } else {
                file.save();
            }
            (
                file.disk.bytes(),
                file.conflict(),
                file.vcx.has_pending_prompt(),
            )
        };

        let mine = b"mine one\n".to_vec();
        assert_eq!(
            save_once_gone(&|_| ()),
            (mine.clone(), None, false),
            "{case}"
        );

        let theirs = b"theirs\n".to_vec();
        let (held, conflict, asks) = save_once_gone(&|disk| disk.write(b"theirs\n"));
        assert_eq!((held, asks), (theirs.clone(), true), "{case}");
        let seen = file.disk.meta().mtime;
        assert_eq!(conflict, Some(DiskConflict::Changed(seen)), "{case}");
        assert_eq!(file.text(), "mine one\n");

        // Cancel settles nothing, so the next save asks as well.
        file.vcx.simulate_prompt_answer(t(L10nKey::Cancel));
        file.vcx.run_until_parked();
        file.save();
        assert_eq!(file.disk.bytes(), theirs, "{case}");
        assert!(file.vcx.has_pending_prompt(), "{case}");

        file.vcx.simulate_prompt_answer(t(L10nKey::EditorOverwrite));
        file.wait(|app, _| app.active_buffer().unwrap().conflict.is_none());
        assert_eq!(file.disk.bytes(), mine, "{case}");
        assert!(!file.dirty(), "{case}");
    }
}

/// Keep mine is the answer to the question, so it is not asked again. That
/// goes for a host that gives no times, too.
#[gpui::test]
fn a_save_after_keep_mine_does_not_ask(cx: &mut TestAppContext) {
    for timeless in [false, true] {
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.paste("mine ");
        file.disk.timeless.store(timeless, Ordering::SeqCst);
        file.disk.gone.store(true, Ordering::SeqCst);
        file.told_of_a_change();
        file.wait(|app, _| app.active_buffer().unwrap().conflict.is_some());
        file.disk.write(b"theirs\n");
        file.save();
        file.vcx.simulate_prompt_answer(t(L10nKey::Cancel));
        file.vcx.run_until_parked();

        file.click("editor-conflict-keep");
        assert_eq!(file.conflict(), None);
        file.save();
        assert!(!file.vcx.has_pending_prompt(), "timeless: {timeless}");
        assert_eq!(file.disk.bytes(), b"mine one\n");
    }
}

/// Text that nobody edited, whose file was deleted and is back with something
/// else. The question is whether to put this text there, so it has to be there
/// for the answer, whenever the watcher tells of the new file.
#[gpui::test]
fn the_text_stays_while_a_save_asks_about_the_file(cx: &mut TestAppContext) {
    for during_the_save in [true, false] {
        let mut file = OpenOnDisk::holding(b"one\n", cx);
        file.disk.gone.store(true, Ordering::SeqCst);
        file.told_of_a_change();
        file.wait(|app, _| app.active_buffer().unwrap().conflict.is_some());
        file.disk.write(b"theirs\n");

        file.disk.looks.store(0, Ordering::SeqCst);
        let (id, disk) = (file.id, file.disk.clone());
        file.app.update_in(&mut file.vcx, |app, window, cx| {
            app.editor_save_file(id, false, false, window, cx);
            if during_the_save {
                let seen = Observed::Present(disk.meta().mtime);
                app.editor_apply_external_change(disk.id(), Path::new(PATH), seen, window, cx);
            }
        });
        drop(disk);
        file.wait_for_save();
        if !during_the_save {
            file.told_of_a_change();
        }
        file.settle();
        // By the save, and for the event if that came after it.
        let looks = 1 + usize::from(!during_the_save);
        assert_eq!(file.disk.looks.load(Ordering::SeqCst), looks);
        assert_eq!(file.text(), "one\n");
        assert!(file.dirty(), "it is nowhere on disk");

        file.vcx.simulate_prompt_answer(t(L10nKey::EditorOverwrite));
        file.wait(|app, _| app.active_buffer().unwrap().conflict.is_none());
        assert_eq!(file.disk.bytes(), b"one\n");
        assert!(!file.dirty());
    }
}

/// The same check on a real disk.
#[test]
fn a_file_said_to_be_gone_is_written_only_where_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    let host = tty7_core::host::local::LocalHost::new();
    let save = |expect| write_checked(&*host, &path, b"mine", expect);
    let held = || host.read_file(&path, MAX_FILE_BYTES).unwrap();
    let gone = Some(Observed::Missing);

    assert!(matches!(save(gone), SaveOutcome::Saved(_)));
    assert_eq!(held(), b"mine");
    let seen = host.write_file(&path, b"theirs").unwrap().mtime;
    assert!(matches!(save(gone), SaveOutcome::Conflict(m) if m == seen));
    assert_eq!(held(), b"theirs");
    assert!(matches!(save(None), SaveOutcome::Saved(_)), "Overwrite");
    assert_eq!(held(), b"mine");
}

/// Something else writes the file right after a save has, and that is heard of
/// before the save is known to be over.
#[gpui::test]
fn a_change_heard_of_during_a_save_is_looked_at_after_it(cx: &mut TestAppContext) {
    let mut file = OpenOnDisk::holding(b"one\n", cx);
    file.paste("mine ");
    let (id, disk) = (file.id, file.disk.clone());
    *disk.after_write.lock().unwrap() = Some(b"theirs\n");
    let written = disk.written.lock().unwrap();
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        app.editor.watch_host = Some(disk.clone());
        app.editor_save_file(id, false, false, window, cx);
    });
    file.wait(|_, _| disk.bytes() == b"theirs\n");
    file.app.update_in(&mut file.vcx, |app, window, cx| {
        let seen = Observed::Present(disk.meta().mtime);
        app.editor_apply_external_change(disk.id(), Path::new(PATH), seen, window, cx);
    });
    assert_eq!(file.text(), "mine one\n");

    drop(written);
    file.wait(|app, cx| app.buffer(id).unwrap().input.read(cx).text() == "theirs\n");
    assert!(!file.dirty());
    assert_eq!(file.conflict(), None);
}

/// The Markdown preview hands the desktop the web links of the file and
/// nothing else in it.
#[gpui::test]
fn a_link_in_the_preview_opens_only_the_web(cx: &mut TestAppContext) {
    let text = "[one two three](https://example.com/a)\n\n\
                [four five six](ssh://host/a)\n\n\
                [seven eight nine](docs/setup)\n\n\
                <p><a href=\"ssh://host/b\">ten eleven twelve</a></p>\n";
    let mut file = OpenOnDisk::holding(text.as_bytes(), cx);
    let (app, id) = (file.app.clone(), file.id);
    app.update_in(&mut file.vcx, |app, _, cx| {
        app.buffer_mut(id).unwrap().preview = true;
        app.editor_sync_preview(id, cx);
    });
    let (opened, asked) = crate::ui::links::clicks::everywhere(cx, move |_, cx| {
        app.update(cx, |app, cx| app.render_editor_body(Some(id), 0, cx))
    });
    let opened: Vec<_> = opened.iter().filter(|url| *url != "#").collect();
    assert_eq!(opened, ["https://example.com/a"]);
    assert_eq!(asked, Vec::<String>::new());
}
