//! What the editor calls saved, against a machine that holds one file in
//! memory: the bytes a save writes, whether the buffer is clean after it, and
//! what a close that waited for it does.

use std::io;
use std::sync::Mutex;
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
struct OneFileHost {
    file: Mutex<(Vec<u8>, i64)>,
}

impl OneFileHost {
    fn holding(bytes: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            file: Mutex::new((bytes.to_vec(), 1)),
        })
    }

    fn bytes(&self) -> Vec<u8> {
        self.file.lock().unwrap().0.clone()
    }

    fn write(&self, bytes: &[u8]) {
        let mut file = self.file.lock().unwrap();
        *file = (bytes.to_vec(), file.1 + 1);
    }

    fn meta(&self) -> Meta {
        let file = self.file.lock().unwrap();
        Meta {
            is_dir: false,
            is_symlink: false,
            len: file.0.len() as u64,
            mtime: Some(MTime {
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
        match p == Path::new(PATH) {
            true => Ok(self.meta()),
            false => Err(io::ErrorKind::NotFound.into()),
        }
    }

    fn read_file(&self, p: &Path, _: u64) -> io::Result<Vec<u8>> {
        match p == Path::new(PATH) {
            true => Ok(self.bytes()),
            false => Err(io::ErrorKind::NotFound.into()),
        }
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
        self.write(bytes);
        Ok(self.meta())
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
                "window" => AfterUnsaved::CloseWindow,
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
