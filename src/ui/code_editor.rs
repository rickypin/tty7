use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EntityInputHandler as _, Focusable as _, MouseButton, PromptLevel,
    SharedString, Subscription, Window, div, px, rems,
};
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState, Position, Rope, RopeExt as _, TabSize};
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::text::TextViewState;
use gpui_component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use tty7_core::core::machine::TabId;
use tty7_core::daemon::control::Unanswered;

use crate::ui::app::{TITLE_BAR_BORDER, TitleStripRow as _, Tty7App};
use crate::ui::document_column::DocumentChrome;
use crate::ui::editor_session::{self, TabEditor};
use crate::ui::editor_text::{self, EditorConfig, Indent, LineEnding, TextFormat};
use crate::ui::host_ops::{HostId, HostOps, MTime, SharedHost, WatchSub};
use crate::ui::i18n::{L10nKey, t, t_fmt};
use crate::ui::own_window;

mod gutter;
mod nav;
pub(crate) mod outline;
mod preview;
mod problems;
#[cfg(test)]
mod saved_state_tests;
mod sftp_route;
mod split;
mod strip;

pub(crate) use nav::KEY_CONTEXT as NAV_KEY_CONTEXT;
pub(crate) use sftp_route::server_of;

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

const RELOAD_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(200);

/// How far up the tree to look for `.editorconfig` files. Each level is one
/// round trip on a remote host, and a project nested deeper than this without
/// a `root = true` somewhere above it is not one worth stalling an open for.
const EDITORCONFIG_DEPTH: usize = 16;

/// An open buffer is named by its input's entity id: unique, stable for the
/// buffer's life, and already what every async landing looks it up by.
pub(crate) type BufferId = gpui::EntityId;

/// What a buffer's text looked like the last time it matched the disk.
///
/// Dirtiness is a comparison against this rather than a flag set by the first
/// keystroke, so typing a character and deleting it again — or undoing back to
/// the saved text — leaves the file clean, the way every other editor does.
/// The length is checked first: it is next to free, and it settles almost every
/// keystroke without hashing the whole file.
///
/// Both are of the text a save would write (`editor_text::text_to_save`), so
/// this is made from what a buffer holds, never from what that gave.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Fingerprint {
    len: usize,
    hash: u64,
}

impl Fingerprint {
    fn of_str(text: &str) -> Self {
        Self::of_chunks(std::iter::once(text))
    }

    fn of_chunks<'a>(chunks: impl Iterator<Item = &'a str>) -> Self {
        use std::hash::Hasher as _;
        // SipHash buffers its input, so the same bytes hash the same however
        // the rope happens to have split them into chunks.
        let mut hasher = std::hash::DefaultHasher::new();
        let mut len = 0;
        for piece in editor_text::text_to_save(chunks) {
            hasher.write(piece.as_bytes());
            len += piece.len();
        }
        Self {
            len,
            hash: hasher.finish(),
        }
    }

    fn matches(self, text: &Rope) -> bool {
        let len: usize = editor_text::text_to_save(text.chunks()).map(str::len).sum();
        len == self.len && Self::of_chunks(text.chunks()) == self
    }
}

/// Why the buffer and the file on disk no longer agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiskConflict {
    /// Something else wrote the file while the buffer had edits of its own.
    /// Carries the modification time that was seen, so "Keep mine" can accept
    /// exactly that version as the one a save may replace.
    Changed(Option<MTime>),
    /// The file is gone. The buffer is all that is left of it.
    Deleted,
}

/// One open file, shared by every tab that shows it.
///
/// Buffers used to belong to a tab, which meant the same file open in two tabs
/// was two independent copies: edits in one were invisible to the other, and
/// saving either silently threw the other's away. Now a tab only lists which
/// buffers it shows, and the text lives here once.
pub(crate) struct OpenFile {
    pub(crate) path: PathBuf,
    /// Set for a file that has never been saved; `path` is empty until then.
    untitled: Option<u32>,
    /// The machine `path` lives on, held rather than looked up. Saves,
    /// reloads and duplicate detection all key on its id — an SFTP file and a
    /// local file can share the string `/etc/hosts` without being the same
    /// file — and saving goes straight through this handle, so a buffer stays
    /// saveable however the window's own machine has changed underneath it.
    /// Except over SFTP, where the handle is good for as long as one pane is
    /// connected, and is replaced by that of the pane that comes after it (see
    /// `sftp_route`).
    pub(crate) host: SharedHost,
    /// For a file opened over SFTP, the server it is on.
    sftp: Option<sftp_route::SftpOrigin>,
    pub(crate) input: Entity<InputState>,
    pub(crate) dirty: bool,
    /// What the file on disk holds, or `None` once a save got no answer: it can
    /// be what was there before, or what was to be written.
    saved: Option<Fingerprint>,
    /// How the bytes on disk are encoded, so a save writes them back the same
    /// way — a CRLF file stays CRLF, a GB18030 file stays GB18030.
    format: TextFormat,
    saved_format: TextFormat,
    config: EditorConfig,
    indent: Indent,
    disk_mtime: Option<MTime>,
    saving: bool,
    /// The file was seen to change while it was being saved: by the save, or by
    /// something else.
    look_again: bool,
    save_pending: bool,
    save_then_close: bool,
    /// Moves on when the file is saved to another machine, so what the last one
    /// answers after that is not taken for an answer about this one.
    save_seq: u64,
    reload_seq: u64,
    pub(crate) conflict: Option<DiskConflict>,
    pub(crate) preview: bool,
    pub(crate) wrap: bool,
    /// The rendered Markdown, made the first time the file is previewed and
    /// kept while it is open. Holding it here, rather than handing the text to
    /// a fresh `TextView` on every frame, is what keeps a long file usable:
    /// the text is copied in only when it changes, and the view can draw as a
    /// list — see [`preview`].
    preview_doc: Option<Entity<TextViewState>>,
    /// The rendered-Markdown pane's own scroll while it is not drawn as a list.
    /// Per file, so switching away and back lands where you were reading — and
    /// so the pane can carry the scrollbar every other scrolling surface in
    /// tty7 has. The editor itself gets one from `Input`.
    preview_scroll: gpui::ScrollHandle,
    /// Git change markers — see `gutter`.
    gutter: gutter::BufferGutter,
    _sub: Subscription,
    _observe: Subscription,
}

impl OpenFile {
    fn id(&self) -> BufferId {
        self.input.entity_id()
    }

    fn label(&self) -> SharedString {
        if let Some(n) = self.untitled {
            return t_fmt(L10nKey::EditorUntitled, &[("n", &n.to_string())]).into();
        }
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.path.display().to_string())
            .into()
    }

    fn is_at(&self, host: HostId, path: &Path) -> bool {
        self.untitled.is_none() && self.host.id() == host && self.path == path
    }

    fn language(&self) -> &'static str {
        if self.untitled.is_some() {
            return "text";
        }
        language_for_path(&self.path)
    }

    /// Whether a save would write something new. `dirty` is this as of the
    /// last edit the input reported, and it does not report the text an input
    /// method is still composing.
    fn is_unsaved(&self, cx: &gpui::App) -> bool {
        let text = self.input.read(cx).text();
        self.format != self.saved_format || !self.saved.is_some_and(|saved| saved.matches(text))
    }

    /// The disk was just seen to hold another version than this buffer's. A
    /// reload still on its way may have read an older one, and must not take
    /// this back; one asked for with this version on the banner has not.
    fn note_disk_changed(&mut self, seen: Option<MTime>) {
        let news = Some(DiskConflict::Changed(seen));
        if self.conflict != news {
            self.conflict = news;
            self.reload_seq = self.reload_seq.wrapping_add(1);
        }
    }

    fn local(&self) -> Option<LocalFile> {
        (self.untitled.is_none() && self.host.id().is_local()).then(|| LocalFile {
            id: self.id(),
            input: self.input.clone(),
            path: self.path.clone(),
            language: self.language(),
            indent: self.indent,
        })
    }
}

/// A saved file on this machine, as the language servers see it.
pub(crate) struct LocalFile {
    pub(crate) id: BufferId,
    pub(crate) input: Entity<InputState>,
    pub(crate) path: PathBuf,
    pub(crate) language: &'static str,
    pub(crate) indent: Indent,
}

/// One tab's view of the editor: which buffers it shows, in the order its
/// strip draws them, and which one is in front.
pub(crate) struct TabCode {
    pub(crate) visible: bool,
    pub(crate) files: Vec<BufferId>,
    pub(crate) active: usize,
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) expanded: std::collections::HashSet<PathBuf>,
    pub(crate) selected: Option<PathBuf>,
    /// The second editor group, when the editor is split — the one without
    /// the focus. `files` and `active` above are always the focused group's
    /// (see `split`).
    pub(crate) split: Option<split::OtherGroup>,
    /// Buffers in the order they were last in front, most recent first —
    /// what decides which files keep a place in the header's strip when
    /// it cannot hold them all (see `strip`).
    pub(crate) recent: Vec<BufferId>,
}

impl TabCode {
    pub(crate) fn new() -> Self {
        Self {
            visible: false,
            files: Vec::new(),
            active: 0,
            roots: Vec::new(),
            expanded: std::collections::HashSet::new(),
            selected: None,
            split: None,
            recent: Vec::new(),
        }
    }

    pub(crate) fn active_id(&self) -> Option<BufferId> {
        self.files.get(self.active).copied()
    }

    /// Adds a buffer just right of the one in front, the way a browser opens
    /// a tab, and brings it forward. One the tab already shows only comes
    /// forward — it keeps its place in the strip.
    fn show(&mut self, id: BufferId) {
        if let Some(pos) = self.files.iter().position(|f| *f == id) {
            self.active = pos;
            return;
        }
        let at = if self.files.is_empty() {
            0
        } else {
            (self.active + 1).min(self.files.len())
        };
        self.files.insert(at, id);
        self.active = at;
    }

    /// Lists a buffer at the end of the strip without bringing it forward —
    /// for files arriving in the background: a restore, a merge, a rescue.
    fn append(&mut self, id: BufferId) {
        if !self.files.contains(&id) {
            self.files.push(id);
        }
    }

    /// Lists another strip's files after this one's, in their order.
    pub(crate) fn adopt(&mut self, ids: &[BufferId]) {
        for id in ids {
            self.append(*id);
        }
    }

    /// Takes a buffer out of the strip. The neighbour that slides into its
    /// place comes forward, so closing tabs one after another walks along the
    /// strip rather than jumping about.
    fn forget(&mut self, id: BufferId) -> bool {
        let Some(pos) = self.files.iter().position(|f| *f == id) else {
            return false;
        };
        self.files.remove(pos);
        if self.active > pos || self.active >= self.files.len() {
            self.active = self.active.saturating_sub(1);
        }
        true
    }
}

/// What a question about unsaved files was standing in the way of.
#[derive(Clone, Debug)]
pub(crate) enum AfterUnsaved {
    CloseTab(TabId),
    /// Take these files out of that tab's strip — Close Others and Close to
    /// the Right.
    CloseFiles(TabId, Vec<BufferId>),
    ClosePane(gpui::EntityId),
    /// `keep_workspace` for a close that leaves the workspace even when it is
    /// empty.
    CloseWindow {
        keep_workspace: bool,
    },
    /// Stop or delete this workspace, with the function that does it.
    EndWorkspace(
        crate::core::session::WorkspaceId,
        fn(&mut gpui::App, crate::core::session::WorkspaceId),
    ),
    Quit(crate::ui::windows::ServerAtQuit),
    /// One of those that let go of a window's tabs, with the SSH sessions that
    /// ends: the question names them, and its answer is about them as well.
    EndingSsh(crate::ui::ssh_leave::Agreed, Box<AfterUnsaved>),
}

/// Saves that something is waiting on: once every buffer in `ids` has landed
/// clean, `then` runs. Any one of them failing, or edited again, drops the
/// wait, and with it the close it would have carried out.
struct SaveWaiter {
    ids: Vec<BufferId>,
    then: AfterUnsaved,
}

enum BarKind {
    GoToLine,
    SaveAs {
        id: BufferId,
        then_close: bool,
    },
    /// A new name for the symbol at `offset` (`ui::lsp`).
    Rename {
        id: BufferId,
        offset: usize,
    },
}

/// The one-line prompt that sits above the text: go to line, or name a file
/// to save to on a machine the native save panel cannot browse.
struct EditorBar {
    kind: BarKind,
    input: Entity<InputState>,
    _sub: Subscription,
}

pub(crate) struct EditorPanelState {
    /// Every open buffer in this window. Tabs refer to these by id.
    buffers: Vec<OpenFile>,
    next_untitled: u32,
    /// Where to put the cursor once a particular file is on screen, for a
    /// `file.rs:120:3` that has to load first. Carried rather than applied at
    /// the call site because opening is asynchronous: the click is long over
    /// by the time there is a buffer to put a cursor in.
    pending_cursor: Option<(PathBuf, u32, u32)>,
    bar: Option<EditorBar>,
    waiters: Vec<SaveWaiter>,
    unsaved_prompt_open: bool,
    /// Tabs whose remembered files have been reopened (or found to have none).
    restored: HashSet<TabId>,
    /// What was last written to the session store for each tab, so an
    /// unchanged tab costs a comparison per frame and nothing more.
    recorded: HashMap<TabId, TabEditor>,
    watch: Option<Arc<WatchSub>>,
    watch_host: Option<SharedHost>,
    watch_opening: bool,
    watch_busy: bool,
    watch_dirty: bool,
    watched_dirs: HashSet<PathBuf>,
    watched_files: HashSet<PathBuf>,
    events_tx: smol::channel::Sender<Vec<PathBuf>>,
    /// Back/forward history, outlines and Go to Symbol's preview.
    nav: nav::EditorNav,
    /// The Problems list at the foot of the panel — see `problems`.
    problems: problems::ProblemsPane,
    /// The header's list of every open file, while it is open.
    strip_picker: Option<strip::StripPicker>,
    /// The focus of a panel with no file in it. Without one there is nothing
    /// in the panel to hold the focus, so closing the last file handed it to
    /// the terminal and the next ⌘W closed the terminal instead of the panel.
    empty_focus: gpui::FocusHandle,
    /// The tab whose panel held the focus when it was last drawn, so the
    /// frame after its last file closes knows whether to take the focus over
    /// — and a tab switched to does not take it from its own terminal.
    had_focus: Option<TabId>,
}

impl EditorPanelState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Tty7App>) -> Self {
        let (tx, rx) = smol::channel::unbounded::<Vec<PathBuf>>();
        cx.spawn_in(window, async move |app, cx| {
            while let Ok(first) = rx.recv().await {
                cx.background_executor().timer(RELOAD_DEBOUNCE).await;
                let mut changed: HashSet<PathBuf> = first.into_iter().collect();
                while let Ok(more) = rx.try_recv() {
                    changed.extend(more);
                }
                let ok = own_window::update(&app, cx, |app, window, cx| {
                    // A directory is named itself where its watch only starts
                    // now, for all that went on in it before.
                    let files = app.editor.watched_files.iter();
                    let touched: Vec<PathBuf> = files
                        .filter(|f| {
                            changed.contains(*f)
                                || f.parent().is_some_and(|dir| changed.contains(dir))
                        })
                        .cloned()
                        .collect();
                    for path in touched {
                        app.editor_handle_external_change(&path, window, cx);
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            buffers: Vec::new(),
            next_untitled: 1,
            pending_cursor: None,
            bar: None,
            waiters: Vec::new(),
            unsaved_prompt_open: false,
            restored: HashSet::new(),
            recorded: HashMap::new(),
            watch: None,
            watch_host: None,
            watch_opening: false,
            watch_busy: false,
            watch_dirty: false,
            watched_dirs: HashSet::new(),
            watched_files: HashSet::new(),
            events_tx: tx,
            nav: nav::EditorNav::new(cx),
            problems: Default::default(),
            strip_picker: None,
            empty_focus: cx.focus_handle(),
            had_focus: None,
        }
    }
}

pub(crate) fn language_for_path(path: &Path) -> &'static str {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lowered = name.to_ascii_lowercase();
        match lowered.as_str() {
            "makefile" | "gnumakefile" => return "make",
            "cmakelists.txt" => return "cmake",
            _ => {}
        }
        if lowered.starts_with('.') && (lowered.contains("shrc") || lowered.ends_with("profile")) {
            return "bash";
        }
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "text";
    };
    match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "html" | "htm" => "html",
        "css" => "css",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => "cpp",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "lua" => "lua",
        "rb" => "ruby",
        "php" => "php",
        "sql" => "sql",
        "swift" => "swift",
        "scala" => "scala",
        "zig" => "zig",
        "proto" => "proto",
        "diff" | "patch" => "diff",
        "ex" | "exs" => "elixir",
        "erb" => "erb",
        "ejs" => "ejs",
        "svelte" => "svelte",
        "astro" => "astro",
        "graphql" | "gql" => "graphql",
        "cs" => "csharp",
        "cmake" | "mk" => "cmake",
        _ => "text",
    }
}

/// What the status bar calls a language id from [`language_for_path`].
/// `None` for plain text, which the bar leaves unsaid.
fn language_label(id: &str) -> Option<&'static str> {
    Some(match id {
        "rust" => "Rust",
        "go" => "Go",
        "python" => "Python",
        "javascript" => "JavaScript",
        "typescript" => "TypeScript",
        "tsx" => "TypeScript JSX",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" => "YAML",
        "html" => "HTML",
        "css" => "CSS",
        "markdown" => "Markdown",
        "bash" => "Shell",
        "c" => "C",
        "cpp" => "C++",
        "java" => "Java",
        "kotlin" => "Kotlin",
        "lua" => "Lua",
        "ruby" => "Ruby",
        "php" => "PHP",
        "sql" => "SQL",
        "swift" => "Swift",
        "scala" => "Scala",
        "zig" => "Zig",
        "proto" => "Protocol Buffers",
        "diff" => "Diff",
        "elixir" => "Elixir",
        "erb" => "ERB",
        "ejs" => "EJS",
        "svelte" => "Svelte",
        "astro" => "Astro",
        "graphql" => "GraphQL",
        "csharp" => "C#",
        "cmake" => "CMake",
        "make" => "Makefile",
        _ => return None,
    })
}

/// How many frames a jump-to-line may wait for the editor to be laid out.
///
/// `InputState::scroll_to` gives up when the buffer has never been painted,
/// and that is exactly the state a file that just opened is in: the cursor
/// lands on the right line and the view stays at the top of the file, which
/// is the one thing a `:120` link exists to avoid. Three frames is the same
/// bounded-retry shape `prefill::select_all_when_drawn` uses against the same
/// class of problem.
const CURSOR_SCROLL_ATTEMPTS: u8 = 3;

/// Puts the cursor at `position`, re-trying on later frames until the scroll
/// that follows it can actually be computed.
///
/// Applied immediately as well as on the retry: the cursor itself lands with
/// no layout, so the position is right even for a pane that never paints.
fn place_cursor(
    input: Entity<InputState>,
    position: Position,
    left: u8,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    input.update(cx, |state, cx| {
        state.set_cursor_position(position, window, cx);
    });
    // A target near the top of the file scrolls nowhere and is already done;
    // so is one that has landed. Either way this stops.
    if left <= 1 || input.read(cx).scroll_offset().y != px(0.) {
        return;
    }
    window.on_next_frame(move |window, cx| {
        place_cursor(input, position, left - 1, window, cx);
    });
    // Registering a callback does not by itself ask for a frame, and an
    // overlay that has finished drawing has no other reason to produce one.
    window.refresh();
}

/// Replaces a buffer's text with `new` as one ordinary edit.
///
/// `InputState::set_value` would be simpler, and it clears the undo history —
/// so a file reloaded because an agent or a `git checkout` touched it could no
/// longer be undone past that moment. Replacing only the span that differs is
/// an edit like any other: it goes on the undo stack, and the cursor and
/// scroll stay where they were for everything outside it.
fn replace_buffer_text(
    input: &Entity<InputState>,
    new: &str,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let old = input.read(cx).text().to_string();
    let Some((start, old_end, new_end)) = differing_span(&old, new) else {
        return;
    };
    let start16 = old[..start].encode_utf16().count();
    let end16 = start16 + old[start..old_end].encode_utf16().count();
    let replacement = &new[start..new_end];
    input.update(cx, |state, cx| {
        let cursor = state.cursor_position();
        state.replace_text_in_range(Some(start16..end16), replacement, window, cx);
        state.set_cursor_position(cursor, window, cx);
    });
}

/// The byte span where `old` and `new` differ: `(start, end in old, end in
/// new)`, on character boundaries in both. `None` when they are equal.
fn differing_span(old: &str, new: &str) -> Option<(usize, usize, usize)> {
    if old == new {
        return None;
    }
    let mut start = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(start) || !new.is_char_boundary(start) {
        start -= 1;
    }
    let max_suffix = old.len().min(new.len()) - start;
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - suffix) || !new.is_char_boundary(new.len() - suffix) {
        suffix -= 1;
    }
    Some((start, old.len() - suffix, new.len() - suffix))
}

/// Parses what the go-to-line bar was given: `120`, `120:4` or `:120`.
/// One-based, as every compiler and the status bar count.
fn parse_line_target(text: &str) -> Option<(u32, u32)> {
    let text = text.trim().trim_start_matches(':');
    let mut parts = text.splitn(2, [':', ',']);
    let line: u32 = parts.next()?.trim().parse().ok()?;
    let column = match parts.next() {
        Some(c) if !c.trim().is_empty() => c.trim().parse().ok()?,
        _ => 1,
    };
    (line > 0).then_some((line, column.max(1)))
}

/// Why the built-in editor could not take a file.
enum EditorOpenError {
    /// Not text, so the editor was never the right place for it.
    NotText(PathBuf),
    /// Something already worded for the user.
    Message(String),
}

/// A file read off its host, decoded, with everything needed to edit it.
struct Loaded {
    path: PathBuf,
    text: String,
    format: TextFormat,
    mtime: Option<MTime>,
    config: EditorConfig,
}

/// Reads, sizes, decodes and configures a file, on the host's own thread.
fn load_file(h: &dyn tty7_core::host::Host, requested: PathBuf) -> Result<Loaded, EditorOpenError> {
    let path = h.canonicalize(&requested).unwrap_or(requested);
    let meta = h.stat(&path).map_err(|e| {
        EditorOpenError::Message(t_fmt(
            L10nKey::EditorCantOpen,
            &[("path", &path.display().to_string()), ("e", &e.to_string())],
        ))
    })?;
    if meta.len > MAX_FILE_BYTES {
        return Err(EditorOpenError::Message(t_fmt(
            L10nKey::EditorFileTooLarge,
            &[
                ("path", &path.display().to_string()),
                ("size", &(meta.len / (1024 * 1024)).to_string()),
            ],
        )));
    }
    let bytes = h.read_file(&path, MAX_FILE_BYTES).map_err(|e| {
        EditorOpenError::Message(t_fmt(
            L10nKey::EditorCantRead,
            &[("path", &path.display().to_string()), ("e", &e.to_string())],
        ))
    })?;
    let Some(decoded) = editor_text::decode(&bytes) else {
        return Err(EditorOpenError::NotText(path));
    };
    let config = read_editorconfig(h, &path);
    Ok(Loaded {
        path,
        text: decoded.text,
        format: decoded.format,
        mtime: meta.mtime,
        config,
    })
}

/// Collects the `.editorconfig` files that apply to `path`, nearest first,
/// stopping at the first one that declares itself the root.
fn read_editorconfig(h: &dyn tty7_core::host::Host, path: &Path) -> EditorConfig {
    let mut configs = Vec::new();
    for dir in path.ancestors().skip(1).take(EDITORCONFIG_DEPTH) {
        let file = h.join(dir, editor_text::EDITORCONFIG);
        let Ok(bytes) = h.read_file(&file, 64 * 1024) else {
            continue;
        };
        let contents = String::from_utf8_lossy(&bytes).into_owned();
        let root = editor_text::is_root(&contents);
        configs.push((dir.to_path_buf(), contents));
        if root {
            break;
        }
    }
    editor_text::editorconfig_for(path, &configs)
}

fn tab_size(indent: Indent) -> TabSize {
    TabSize {
        tab_size: indent.size.max(1),
        hard_tabs: indent.hard_tabs,
    }
}

/// Whether handing this path to the desktop would run it rather than show it.
///
/// The execute bit is what `open` reads to decide between displaying a file
/// and launching it; Windows has no such bit, so there the extension is the
/// only thing that says so.
fn is_program(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return std::fs::metadata(path)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    }
    #[cfg(not(unix))]
    {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "exe"
                | "com"
                | "bat"
                | "cmd"
                | "scr"
                | "pif"
                | "msi"
                | "ps1"
                | "vbs"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "cpl"
                | "msc"
                | "hta"
                | "reg"
                | "lnk"
        )
    }
}

/// A file a browser renders rather than showing its source.
fn opens_in_browser(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "html" | "htm" | "xhtml" | "svg"
        )
    })
}

/// Opens a local file in the default web browser. On macOS that is asked
/// for by name: what `.html` is associated with is as often an editor. The
/// other desktops go by the association.
fn open_in_browser(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(bundle) = default_browser_bundle_id() {
        tty7_core::core::proc::spawn_reaped(
            std::process::Command::new("open")
                .arg("-b")
                .arg(bundle)
                .arg(path),
        )?;
        return Ok(());
    }
    crate::terminal::view::open_file_path(path)
}

/// The app that handles `https:` links — the default browser.
#[cfg(target_os = "macos")]
fn default_browser_bundle_id() -> Option<String> {
    use core_foundation::base::TCFType as _;
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSCopyDefaultHandlerForURLScheme(scheme: CFStringRef) -> CFStringRef;
    }
    let scheme = CFString::new("https");
    let handler = unsafe { LSCopyDefaultHandlerForURLScheme(scheme.as_concrete_TypeRef()) };
    // A Copy function: the string is ours to release, which the wrapper does.
    (!handler.is_null()).then(|| unsafe { CFString::wrap_under_create_rule(handler) }.to_string())
}

/// The lines a selection covers, 1-based and inclusive. One that ends at the
/// very start of a line — a whole-line selection — does not take that line.
fn selected_lines(
    text: &gpui_component::input::Rope,
    range: std::ops::Range<usize>,
) -> Option<(usize, usize)> {
    if range.is_empty() {
        return None;
    }
    let start = text.offset_to_point(range.start);
    let end = text.offset_to_point(range.end);
    let last = match end.column == 0 && end.row > start.row {
        true => end.row - 1,
        false => end.row,
    };
    Some((start.row + 1, last + 1))
}

/// What a watcher saw at a path: the file's modification time, or that it
/// is not there any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observed {
    Present(Option<MTime>),
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
enum ExternalChange {
    Ignore,
    Conflict,
    Deleted,
    Reload,
}

fn classify_external_change(
    saving: bool,
    dirty: bool,
    disk_mtime: Option<MTime>,
    observed: Observed,
) -> ExternalChange {
    if saving {
        return ExternalChange::Ignore;
    }
    let observed = match observed {
        Observed::Missing => return ExternalChange::Deleted,
        Observed::Present(m) => m,
    };
    if observed.is_some() && observed == disk_mtime {
        return ExternalChange::Ignore;
    }
    if dirty {
        ExternalChange::Conflict
    } else {
        ExternalChange::Reload
    }
}

/// How a save attempt ended, as reported back from the host's thread.
enum SaveOutcome {
    Saved(Option<MTime>),
    /// The file changed on disk since the buffer last matched it; nothing
    /// was written.
    Conflict(Option<MTime>),
    Failed(std::io::Error),
}

/// Writes `bytes` to `target`, first making sure nothing else wrote it since
/// the buffer last matched it, or was last said to have no file. `expect` is
/// `None` to write regardless — a Save As, or an Overwrite the user chose.
///
/// This is also the only external-change detection a host without a watcher
/// gets: an SFTP buffer never hears about someone else's edit until now.
fn write_checked(
    h: &dyn tty7_core::host::Host,
    target: &Path,
    bytes: &[u8],
    expect: Option<Observed>,
) -> SaveOutcome {
    if let Some(expected) = expect {
        match h.stat(target) {
            Ok(meta) if Observed::Present(meta.mtime) != expected => {
                return SaveOutcome::Conflict(meta.mtime);
            }
            Ok(_) => {}
            // Gone since it was opened: saving puts it back, which is what a
            // save of a deleted file means.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return SaveOutcome::Failed(e),
        }
    }
    match h.write_file(target, bytes) {
        Ok(meta) => SaveOutcome::Saved(meta.mtime),
        Err(e) => SaveOutcome::Failed(e),
    }
}

impl Tty7App {
    pub(crate) fn tab_code(&self) -> Option<&TabCode> {
        self.tabs.get(self.active)?.code.as_deref()
    }

    pub(crate) fn tab_code_mut(&mut self) -> Option<&mut TabCode> {
        self.tabs.get_mut(self.active)?.code.as_deref_mut()
    }

    pub(crate) fn tab_code_mut_or_init(&mut self) -> Option<&mut TabCode> {
        let tab = self.tabs.get_mut(self.active)?;
        Some(tab.code.get_or_insert_with(|| Box::new(TabCode::new())))
    }

    pub(crate) fn code_panel_visible(&self) -> bool {
        self.tab_code().is_some_and(|c| c.visible)
    }

    fn buffer(&self, id: BufferId) -> Option<&OpenFile> {
        self.editor.buffers.iter().find(|b| b.id() == id)
    }

    fn buffer_mut(&mut self, id: BufferId) -> Option<&mut OpenFile> {
        self.editor.buffers.iter_mut().find(|b| b.id() == id)
    }

    fn buffer_at(&self, host: HostId, path: &Path) -> Option<BufferId> {
        self.editor
            .buffers
            .iter()
            .find(|b| b.is_at(host, path))
            .map(OpenFile::id)
    }

    /// The buffer in front of the active tab's editor.
    fn active_buffer(&self) -> Option<&OpenFile> {
        self.buffer(self.tab_code()?.active_id()?)
    }

    /// Where the file in front of the active tab's editor lives, if it has
    /// been saved anywhere yet.
    pub(crate) fn editor_active_location(&self) -> Option<(HostId, &Path)> {
        let f = self.active_buffer()?;
        f.untitled
            .is_none()
            .then(|| (f.host.id(), f.path.as_path()))
    }

    pub(crate) fn tab_index_of(&self, tab: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.tree_id.get() == tab)
    }

    /// How many places show this buffer: every tab showing it, twice for a
    /// tab whose split shows it in both groups.
    fn buffer_refs(&self, id: BufferId) -> usize {
        self.tabs
            .iter()
            .filter_map(|t| t.code.as_deref())
            .map(|c| c.views_of(id))
            .sum()
    }

    /// How many tabs show this buffer, in either group.
    fn buffer_tabs(&self, id: BufferId) -> usize {
        self.tabs
            .iter()
            .filter_map(|t| t.code.as_deref())
            .filter(|c| c.shows(id))
            .count()
    }

    /// Whether the file tree should mark this path as having unsaved edits.
    pub(crate) fn editor_is_dirty(&self, host: HostId, path: &Path) -> bool {
        self.editor
            .buffers
            .iter()
            .any(|b| b.dirty && b.is_at(host, path))
    }

    /// Unsaved buffers that only tab `tab_ix` shows — the ones closing it
    /// would lose. A buffer another tab also shows survives the close.
    pub(crate) fn editor_unsaved_in_tab(&self, tab_ix: usize) -> Vec<BufferId> {
        let Some(code) = self.tabs.get(tab_ix).and_then(|t| t.code.as_deref()) else {
            return Vec::new();
        };
        code.all_files()
            .into_iter()
            .filter(|id| self.buffer(*id).is_some_and(|b| b.dirty) && self.buffer_tabs(*id) == 1)
            .collect()
    }

    /// Every unsaved buffer in the window.
    pub(crate) fn editor_unsaved(&self) -> Vec<BufferId> {
        self.editor
            .buffers
            .iter()
            .filter(|b| b.dirty)
            .map(OpenFile::id)
            .collect()
    }

    fn editor_rebuild_watcher(&mut self, cx: &mut Context<Self>) {
        // Only files on the host the watch itself runs on. A path from
        // another machine — an SFTP file, say — does not exist under that
        // watcher's feet, and would either miss or, worse, match a local file
        // that happens to share its name. Those are checked when they are
        // saved instead: see `write_checked`.
        let watch_host = self.spawn_host(cx);
        let files: HashSet<PathBuf> = self
            .editor
            .buffers
            .iter()
            .filter(|f| f.untitled.is_none() && f.host.id() == watch_host)
            .map(|f| f.path.clone())
            .collect();
        let dirs: HashSet<PathBuf> = files
            .iter()
            .filter_map(|p| p.parent().map(Path::to_path_buf))
            .collect();
        self.editor.watched_files = files;
        // Every change to which files are open, or where they live, passes
        // through here — which is exactly what the language servers follow.
        self.lsp_sync_buffers(cx);
        if dirs == self.editor.watched_dirs {
            return;
        }
        self.editor.watched_dirs = dirs;
        self.editor_watch_apply(cx);
    }

    fn editor_watch_apply(&mut self, cx: &mut Context<Self>) {
        let want: Vec<PathBuf> = self.editor.watched_dirs.iter().cloned().collect();
        let Some(host) = self.active_host(cx) else {
            return;
        };

        if !self
            .editor
            .watch_host
            .as_ref()
            .is_some_and(|opened_with| Arc::ptr_eq(opened_with, &host))
        {
            self.editor.watch = None;
            self.editor.watch_host = None;
            self.editor.watch_busy = false;
            self.editor.watch_dirty = false;
        }

        if let Some(sub) = self.editor.watch.clone() {
            if self.editor.watch_busy {
                self.editor.watch_dirty = true;
                return;
            }
            self.editor.watch_busy = true;
            HostOps::run(
                host,
                cx,
                move |_| sub.set_dirs(&want),
                |app: &mut Self, result: std::io::Result<()>, cx| {
                    app.editor.watch_busy = false;
                    if let Err(e) = result {
                        log::warn!("editor: could not update the watched set: {e}");
                    }
                    if std::mem::take(&mut app.editor.watch_dirty) {
                        app.editor_watch_apply(cx);
                    }
                },
            );
            return;
        }
        if self.editor.watch_opening {
            return;
        }
        self.editor.watch_opening = true;
        let opened_host = Arc::clone(&host);
        let opened_with = self.editor.watched_dirs.clone();
        HostOps::run(
            host,
            cx,
            {
                let want = want.clone();
                move |h| h.watch(&want).map(Arc::new)
            },
            move |app, result: std::io::Result<Arc<WatchSub>>, cx| {
                app.editor.watch_opening = false;
                let sub = match result {
                    Ok(sub) => sub,
                    Err(e) => {
                        log::warn!("editor: external-change watcher unavailable: {e}");
                        return;
                    }
                };
                let events = sub.events().clone();
                app.editor.watch = Some(sub);
                app.editor.watch_host = Some(opened_host);
                cx.spawn(async move |app, cx| {
                    while let Ok(batch) = events.recv().await {
                        let ok = app.update(cx, |app, _cx| {
                            let _ = app.editor.events_tx.try_send(batch);
                        });
                        if ok.is_err() {
                            break;
                        }
                    }
                })
                .detach();
                if app.editor.watched_dirs != opened_with {
                    app.editor_watch_apply(cx);
                }
            },
        );
    }

    /// Shows what a file link in the grid pointed at.
    ///
    /// A file opens in the editor, on the line the link named; the tree
    /// follows along so "what does it say?" and "where does it live?" are
    /// answered by the same click. A directory has no contents to show, so it
    /// is only ever the tree.
    pub(crate) fn open_linked_file(
        &mut self,
        path: &Path,
        line: Option<u32>,
        column: Option<u32>,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_dir {
            self.file_tree_show(path, window, cx);
            return;
        }
        self.open_file_in_editor_at(path, line, column, window, cx);
        self.file_tree_reveal_path(path, cx);
    }

    /// [`Self::open_file_in_editor`], landing the cursor on a line the caller
    /// already knows — what a `src/main.rs:120:3` in the grid was pointing at.
    pub(crate) fn open_file_in_editor_at(
        &mut self,
        path: &Path,
        line: Option<u32>,
        column: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.pending_cursor =
            line.map(|line| (path.to_path_buf(), line, column.unwrap_or(1)));
        self.open_file_in_editor(path, window, cx);
    }

    /// Moves the cursor to the position a link asked for, if the file it asked
    /// about is the one that just opened. Anything else — a different file
    /// opened in between, a file that never arrived — drops the request rather
    /// than throwing the cursor somewhere it was never meant to go.
    fn apply_pending_cursor(
        &mut self,
        id: BufferId,
        requested: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Peeked before it is taken: another file opening in the meantime must
        // not swallow a request that was never about it.
        if self
            .editor
            .pending_cursor
            .as_ref()
            .is_none_or(|(wanted, ..)| wanted != requested)
        {
            return;
        }
        let Some((_, line, column)) = self.editor.pending_cursor.take() else {
            return;
        };
        let Some(file) = self.buffer_mut(id) else {
            return;
        };
        // A line to land on is a place in the source. A Markdown file that
        // would otherwise open rendered (the remembered preview) opens as
        // text here, or the cursor would be placed somewhere nobody can see.
        file.preview = false;
        let input = file.input.clone();
        // The grid counts from one and `Position` counts from zero, and a
        // compiler that says "line 1" means the first line either way.
        let position = Position {
            line: line.saturating_sub(1),
            character: column.saturating_sub(1),
        };
        place_cursor(input, position, CURSOR_SCROLL_ATTEMPTS, window, cx);
    }

    pub(crate) fn open_file_in_editor(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.active_host(cx) else {
            return;
        };
        self.editor_open_on_host(host, path, window, cx);
    }

    /// [`Self::open_file_in_editor`] against an explicit host — the SFTP
    /// browser's files live on a host that is never the active one.
    pub(crate) fn editor_open_on_host(
        &mut self,
        host: SharedHost,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(self.active).map(|t| t.tree_id.get()) else {
            return;
        };
        self.raise_code_overlay();
        if let Some(id) = self.buffer_at(host.id(), path) {
            self.editor_show_in_tab(tab, id, true, window, cx);
            self.apply_pending_cursor(id, path, window, cx);
            return;
        }
        let p = path.to_path_buf();
        let requested = p.clone();
        let host_id = host.id();
        let sftp = self.editor_sftp_origin(host_id, cx);
        HostOps::run_in(
            host.clone(),
            window,
            cx,
            move |h| load_file(h, p),
            move |app, opened, window, cx| match opened {
                Ok(loaded) => {
                    let id = app.editor_install(host, loaded, tab, true, window, cx);
                    if let Some(f) = app.buffer_mut(id)
                        && f.sftp.is_none()
                    {
                        f.sftp = sftp;
                    }
                    // Against `requested`, not the loaded path: the host
                    // canonicalised it on the way through, and a link that
                    // named a symlink would otherwise lose the line it asked
                    // for.
                    app.apply_pending_cursor(id, &requested, window, cx);
                }
                Err(EditorOpenError::NotText(path)) => {
                    app.open_outside_the_editor(host_id, &path, window, cx);
                }
                Err(EditorOpenError::Message(message)) => {
                    window.push_notification(message, cx);
                }
            },
        );
    }

    /// What to do with a file the built-in editor cannot show.
    ///
    /// A click on a PNG or a `.zip` meant "open this", not "tell me it is not
    /// text", and on this machine the desktop knows how. A file on another
    /// machine has nobody here to hand it to, so that one gets the words.
    ///
    /// A program does not: `open` on a Mach-O binary runs it, and a build's
    /// output is full of paths to programs. Clicking a word in a terminal
    /// must not be a way to execute one, so those keep the words too.
    fn open_outside_the_editor(
        &mut self,
        host_id: HostId,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !host_id.is_local() || !self.can_spawn_locally(cx) || is_program(path) {
            window.push_notification(
                t_fmt(
                    L10nKey::EditorBinaryFile,
                    &[("path", &path.display().to_string())],
                ),
                cx,
            );
            return;
        }
        Self::open_with(path, crate::terminal::view::open_file_path, window, cx);
    }

    /// Runs one of the desktop openers on a local file, and says so when it
    /// fails to spawn — as any opener can (#542).
    fn open_with(
        path: &Path,
        opener: fn(&Path) -> std::io::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = opener(path) {
            log::warn!("failed to open {}: {e}", path.display());
            window.push_notification(
                crate::ui::host_ops::failure(
                    t_fmt(
                        L10nKey::LinkFileOpenFailed,
                        &[
                            ("path", &path.display().to_string()),
                            ("error", &e.to_string()),
                        ],
                    ),
                    &e,
                ),
                cx,
            );
        }
    }

    /// Puts a buffer in a tab's strip and, when `front`, in front of its
    /// editor with the panel open and focused.
    fn editor_show_in_tab(
        &mut self,
        tab: TabId,
        id: BufferId,
        front: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_ix) = self.tab_index_of(tab).or(Some(self.active)) else {
            return;
        };
        if front && tab_ix == self.active {
            self.leave_bot_page(window, cx);
        }
        let Some(t) = self.tabs.get_mut(tab_ix) else {
            return;
        };
        let code = t.code.get_or_insert_with(|| Box::new(TabCode::new()));
        if !front {
            // Listed, not brought forward: the one in front stays in front.
            code.append(id);
            cx.notify();
            return;
        }
        code.show(id);
        code.visible = true;
        if tab_ix == self.active {
            self.editor_drop_bar();
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    /// Makes a buffer out of a loaded file, or finds the one already open for
    /// it, and shows it in `tab`.
    fn editor_install(
        &mut self,
        host: SharedHost,
        loaded: Loaded,
        tab: TabId,
        front: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> BufferId {
        if let Some(id) = self.buffer_at(host.id(), &loaded.path) {
            self.editor_show_in_tab(tab, id, front, window, cx);
            return id;
        }
        let language = language_for_path(&loaded.path);
        let indent = loaded
            .config
            .indent(editor_text::detect_indent(&loaded.text, language));
        let id = self.editor_new_buffer(
            host,
            loaded.path,
            None,
            loaded.text,
            loaded.format,
            loaded.config,
            indent,
            loaded.mtime,
            window,
            cx,
        );
        self.editor_show_in_tab(tab, id, front, window, cx);
        self.editor_rebuild_watcher(cx);
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn editor_new_buffer(
        &mut self,
        host: SharedHost,
        path: PathBuf,
        untitled: Option<u32>,
        text: String,
        format: TextFormat,
        config: EditorConfig,
        indent: Indent,
        mtime: Option<MTime>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> BufferId {
        let language = if untitled.is_some() {
            "text"
        } else {
            language_for_path(&path)
        };
        let (wrap, preview) = {
            let cfg = cx.global::<crate::core::config::Config>();
            (
                cfg.editor_soft_wrap,
                cfg.editor_markdown_preview && language == "markdown",
            )
        };
        let saved = Some(Fingerprint::of_str(&text));
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .code_editor(language)
                .multi_line(true)
                .tab_size(tab_size(indent))
                .line_number(true)
                .searchable(true)
                .replaceable(true)
                .folding(true)
                .soft_wrap(wrap)
                // Ours is drawn by `editor_body_menu`, like every other menu
                // in the window; the built-in one is a native OS menu.
                .context_menu(false)
                .default_value(text)
        });
        let id = input.entity_id();
        let git_gutter = gutter::BufferGutter::attach(&input, id, cx);
        let sub = own_window::subscribe(
            &input,
            cx,
            move |this: &mut Tty7App, _input, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.editor_note_edit(id, cx);
                }
            },
        );
        // Not the `Change` subscription: a reload from disk replaces the text
        // without emitting one, and the preview has to follow it too.
        let observe = cx.observe(&input, move |this, _, cx| {
            this.editor_sync_preview(id, cx);
            cx.notify();
        });
        self.editor.buffers.push(OpenFile {
            path,
            untitled,
            host,
            sftp: None,
            input,
            dirty: false,
            saved,
            format,
            saved_format: format,
            config,
            indent,
            disk_mtime: mtime,
            saving: false,
            look_again: false,
            save_pending: false,
            save_then_close: false,
            save_seq: 0,
            reload_seq: 0,
            conflict: None,
            preview,
            wrap,
            preview_doc: None,
            preview_scroll: gpui::ScrollHandle::new(),
            gutter: git_gutter,
            _sub: sub,
            _observe: observe,
        });
        self.editor_sync_preview(id, cx);
        id
    }

    /// Brings the rendered view of `id` up to its text, making it if this is
    /// the first time the file is shown rendered. Nothing to do for a file
    /// shown as source: the text is copied in when it is next previewed.
    fn editor_sync_preview(&mut self, id: BufferId, cx: &mut Context<Self>) {
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        if !f.preview {
            return;
        }
        let text = f.input.read(cx).text().to_string();
        let text = crate::ui::links::web_links_only_cached(&text);
        match &f.preview_doc {
            // Unchanged text is a no-op inside: it neither parses nor redraws.
            Some(doc) => doc.update(cx, |doc, cx| doc.set_text(&text, cx)),
            None => f.preview_doc = Some(cx.new(|cx| TextViewState::markdown(&text, cx))),
        }
    }

    /// Re-derives whether a buffer differs from what is on disk, after an
    /// edit of any kind — typing, undo, a reload, a save rule.
    fn editor_note_edit(&mut self, id: BufferId, cx: &mut Context<Self>) {
        let Some(f) = self.buffer(id) else {
            return;
        };
        let dirty = f.is_unsaved(cx);
        if let Some(f) = self.buffer_mut(id) {
            f.dirty = dirty;
        }
        self.lsp_buffer_edited(id, cx);
        self.editor_gutter_note_edit(id, cx);
        self.editor_nav_note_edit(id, cx);
        cx.notify();
    }

    /// Saved files on this machine — what a language server can read
    /// (`ui::lsp`). Untitled buffers and files on other hosts are not.
    pub(crate) fn editor_local_files(&self) -> Vec<LocalFile> {
        self.editor
            .buffers
            .iter()
            .filter_map(OpenFile::local)
            .collect()
    }

    pub(crate) fn editor_local_file(&self, id: BufferId) -> Option<LocalFile> {
        self.buffer(id).and_then(OpenFile::local)
    }

    pub(crate) fn editor_active_local_file(&self) -> Option<LocalFile> {
        self.active_buffer().and_then(OpenFile::local)
    }

    /// Asks for a new name for the symbol at `offset`, in the bar above the
    /// text; `ui::lsp` does the renaming once it is answered.
    pub(crate) fn editor_open_rename_bar(
        &mut self,
        id: BufferId,
        offset: usize,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_open_bar(BarKind::Rename { id, offset }, current, window, cx);
    }

    /// A new, empty, never-saved buffer, on the window's own machine.
    pub(crate) fn editor_new_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.active_host(cx) else {
            return;
        };
        let Some(tab) = self.tabs.get(self.active).map(|t| t.tree_id.get()) else {
            return;
        };
        self.raise_code_overlay();
        let n = self.editor.next_untitled;
        self.editor.next_untitled += 1;
        let indent = editor_text::detect_indent("", "text");
        let id = self.editor_new_buffer(
            host,
            PathBuf::new(),
            Some(n),
            String::new(),
            TextFormat::default(),
            EditorConfig::default(),
            indent,
            None,
            window,
            cx,
        );
        self.editor_show_in_tab(tab, id, true, window, cx);
    }

    pub(crate) fn toggle_code_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let code = Some(crate::ui::app::OverlayTop::Code);
        if self.leave_bot_page(window, cx) && self.document_front() == code {
            // It is on screen again by that.
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let buried = tab.overlay_top == crate::ui::app::OverlayTop::Diff
            && tab.diff_overlay.is_some()
            && tab.code.as_ref().is_some_and(|c| c.visible);
        tab.overlay_top = crate::ui::app::OverlayTop::Code;
        if buried {
            self.focus_editor(window, cx);
            cx.notify();
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let code = tab.code.get_or_insert_with(|| Box::new(TabCode::new()));
        if code.visible {
            code.visible = false;
            self.editor.had_focus = None;
            self.editor_drop_bar();
            self.file_tree.editing = None;
            self.focus_active(window, cx);
            cx.notify();
            return;
        }
        code.visible = true;
        self.file_tree_refresh_roots(window, cx);
        if self.active_buffer().is_some() {
            self.focus_editor(window, cx);
        } else {
            // With no file to show, the panel says "Open a file from the file
            // tree" and hands the tree the focus — but nothing was putting the
            // tree on screen, so ⌘⇧E on a fresh tab opened an empty editor
            // pointing at a panel the reader could not see or reach from
            // there. Reveal it, then focus it.
            if !self.file_tree_on_screen(cx) {
                self.set_right_panel_tab(crate::core::config::RightPanelTab::Files, cx);
            }
            self.file_tree.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn raise_code_overlay(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.overlay_top = crate::ui::app::OverlayTop::Code;
        }
    }

    fn focus_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(f) = self.active_buffer() {
            f.input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    /// The keyboard goes to the panel: to its file, or to what it shows while it
    /// has none.
    pub(crate) fn focus_code_panel(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_buffer() {
            Some(_) => self.focus_editor(window, cx),
            None => window.focus(&self.editor.empty_focus, cx),
        }
    }

    /// Brings the file at `pos` in the active tab's strip to the front.
    pub(crate) fn editor_activate(
        &mut self,
        pos: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(code) = self.tab_code_mut() else {
            return;
        };
        if pos >= code.files.len() {
            return;
        }
        code.active = pos;
        self.editor_drop_bar();
        self.focus_editor(window, cx);
        cx.notify();
    }

    /// The status bar's Preview / Edit button, and `ToggleDocumentPreview`.
    /// Acts on the active tab's open file, and only when that file is
    /// Markdown and the code panel is on screen — anything else has no
    /// rendered form to switch to. The new state is remembered for the next
    /// Markdown file opened.
    pub(crate) fn toggle_document_preview(&mut self, cx: &mut Context<Self>) {
        if !self.code_panel_visible() {
            return;
        }
        let Some(id) = self.tab_code().and_then(TabCode::active_id) else {
            return;
        };
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        if f.language() != "markdown" {
            return;
        }
        f.preview = !f.preview;
        let preview = f.preview;
        self.editor_sync_preview(id, cx);
        self.update_config(cx, |cfg| cfg.editor_markdown_preview = preview);
        cx.notify();
    }

    /// The status bar's Wrap button, and `ToggleDocumentWrap`. Same reach as
    /// [`Self::toggle_document_preview`], for any file; the new state becomes
    /// what the next file opens with.
    pub(crate) fn toggle_document_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.code_panel_visible() {
            return;
        }
        let Some(id) = self.tab_code().and_then(TabCode::active_id) else {
            return;
        };
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        f.wrap = !f.wrap;
        let wrap = f.wrap;
        f.input.clone().update(cx, |st, cx| {
            st.set_soft_wrap(wrap, window, cx);
        });
        self.update_config(cx, |cfg| cfg.editor_soft_wrap = wrap);
        cx.notify();
    }

    /// The status bar's line-ending button: flips the file between LF and
    /// CRLF. This only changes what a save writes, so it marks the file unsaved
    /// without touching the buffer's text.
    fn toggle_line_ending(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.tab_code().and_then(TabCode::active_id) else {
            return;
        };
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        f.format.line_ending = match f.format.line_ending {
            LineEnding::Lf => LineEnding::CrLf,
            LineEnding::CrLf => LineEnding::Lf,
        };
        self.editor_note_edit(id, cx);
    }

    /// Run one of gpui-component's editing actions on the active buffer, as
    /// if it had been pressed there. Returns false with no buffer to run it
    /// on. The palette closes before its row runs, so this focuses the
    /// buffer first rather than relying on where the focus happens to be.
    pub(crate) fn editor_dispatch(
        &mut self,
        action: &dyn gpui::Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.code_panel_visible() {
            return false;
        }
        let Some(input) = self.active_buffer().map(|f| f.input.clone()) else {
            return false;
        };
        let handle = input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
        handle.dispatch_action(action, window, cx);
        true
    }

    /// The window's listeners for the editor's text commands, when the user
    /// has bound one: each runs on the editor only while it has the focus.
    pub(crate) fn with_editor_text_commands(
        root: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        use crate::core::actions::{
            EditorJoinLines, EditorRemoveSurroundingBrackets, EditorTransformLowercase,
            EditorTransformTitleCase, EditorTransformUppercase, EditorTrimTrailingWhitespace,
        };
        root.on_action(
            cx.listener(|this, _: &EditorTransformUppercase, window, cx| {
                if !this.editor_has_focus(window, cx) {
                    cx.propagate();
                    return;
                }
                this.editor_dispatch(&gpui_component::input::TransformToUppercase, window, cx);
            }),
        )
        .on_action(
            cx.listener(|this, _: &EditorTransformLowercase, window, cx| {
                if !this.editor_has_focus(window, cx) {
                    cx.propagate();
                    return;
                }
                this.editor_dispatch(&gpui_component::input::TransformToLowercase, window, cx);
            }),
        )
        .on_action(
            cx.listener(|this, _: &EditorTransformTitleCase, window, cx| {
                if !this.editor_has_focus(window, cx) {
                    cx.propagate();
                    return;
                }
                this.editor_dispatch(&gpui_component::input::TransformToTitleCase, window, cx);
            }),
        )
        .on_action(
            cx.listener(|this, _: &EditorTrimTrailingWhitespace, window, cx| {
                if !this.editor_has_focus(window, cx) {
                    cx.propagate();
                    return;
                }
                this.editor_dispatch(&gpui_component::input::TrimTrailingWhitespace, window, cx);
            }),
        )
        .on_action(cx.listener(|this, _: &EditorJoinLines, window, cx| {
            if !this.editor_has_focus(window, cx) {
                cx.propagate();
                return;
            }
            this.editor_dispatch(&gpui_component::input::JoinLines, window, cx);
        }))
        .on_action(
            cx.listener(|this, _: &EditorRemoveSurroundingBrackets, window, cx| {
                if !this.editor_has_focus(window, cx) {
                    cx.propagate();
                    return;
                }
                this.editor_dispatch(
                    &gpui_component::input::RemoveSurroundingBrackets,
                    window,
                    cx,
                );
            }),
        )
    }

    /// Whether an editor exists to run [`Self::editor_dispatch`] on.
    pub(crate) fn editor_can_dispatch(&self) -> bool {
        self.code_panel_visible() && self.active_buffer().is_some()
    }

    pub(crate) fn editor_has_focus(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.code_panel_visible()
            && self.active_buffer().is_some_and(|f| {
                f.input
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            })
    }

    /// Whether anything in the editor panel — the text, its search bar, the
    /// go-to-line prompt — has the focus. Wider than
    /// [`Self::editor_has_focus`], for keys that belong to the panel as a
    /// whole: ⌘S from the find box should still save.
    pub(crate) fn editor_panel_has_focus(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.editor_has_focus(window, cx)
            || (self.code_panel_visible() && self.editor.empty_focus.is_focused(window))
            || self.editor.bar.as_ref().is_some_and(|b| {
                b.input
                    .read(cx)
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            })
    }

    pub(crate) fn editor_save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.tab_code().and_then(TabCode::active_id) else {
            return;
        };
        self.editor_save_file(id, false, false, window, cx);
    }

    pub(crate) fn editor_save_as_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.tab_code().and_then(TabCode::active_id) else {
            return;
        };
        self.editor_save_as(id, false, window, cx);
    }

    /// Applies the file's `.editorconfig` save rules — trailing whitespace,
    /// final newline — to the buffer itself, before it is written, so what is
    /// on screen is what is on disk.
    fn apply_save_rules(&mut self, id: BufferId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.buffer(id) else {
            return;
        };
        let text = f.input.read(cx).text().to_string();
        if let Some(fixed) = editor_text::apply_save_rules(&text, &f.config) {
            let input = f.input.clone();
            replace_buffer_text(&input, &fixed, window, cx);
        }
    }

    fn editor_save_file(
        &mut self,
        id: BufferId,
        then_close: bool,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        if f.untitled.is_some() {
            self.editor_save_as(id, then_close, window, cx);
            return;
        }
        f.save_then_close |= then_close;
        if f.saving {
            f.save_pending = true;
            return;
        }
        // Not left to the next frame: the pane a file was opened through can be
        // gone, and its id be another server's, since the last one was drawn.
        self.editor_follow_sftp_panes(cx);
        self.apply_save_rules(id, window, cx);
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        let buffer = f.input.read(cx).text().clone();
        let text: String = editor_text::text_to_save(buffer.chunks()).collect();
        let bytes = match editor_text::encode(&text, &f.format) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.editor_offer_utf8(id, then_close, e.unmappable, window, cx);
                return;
            }
        };
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        f.saving = true;
        let expect = match (force, f.conflict) {
            (true, _) => None,
            // On a host that gives no times, the version that the user is still
            // being asked about cannot be told from what `disk_mtime` says.
            (_, Some(DiskConflict::Deleted | DiskConflict::Changed(None))) => {
                Some(Observed::Missing)
            }
            _ => Some(Observed::Present(f.disk_mtime)),
        };
        let written = Fingerprint::of_chunks(buffer.chunks());
        let format = f.format;
        let host = f.host.clone();
        let target = f.path.clone();
        let host_id = host.id();
        let seq = f.save_seq;
        // Not asked for afterwards: a Save As can give it another meanwhile.
        let name = f.label();
        let saved_in = target.parent().map(Path::to_path_buf);
        HostOps::run_in(
            host,
            window,
            cx,
            move |h| write_checked(h, &target, &bytes, expect),
            move |app, outcome: SaveOutcome, window, cx| {
                let moved = !matches!(outcome, SaveOutcome::Saved(_))
                    && app.editor_host_moved(id, host_id, cx);
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                if f.save_seq != seq {
                    return;
                }
                f.saving = false;
                let pending = std::mem::take(&mut f.save_pending);
                if moved {
                    app.editor_save_file(id, false, force, window, cx);
                    return;
                }
                // A conflict is known of already.
                if std::mem::take(&mut f.look_again) && !matches!(outcome, SaveOutcome::Conflict(_))
                {
                    let path = f.path.clone();
                    app.editor_handle_external_change(&path, window, cx);
                }
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                match outcome {
                    SaveOutcome::Saved(mtime) => {
                        f.disk_mtime = mtime;
                        f.saved = Some(written);
                        f.saved_format = format;
                        f.conflict = None;
                        app.editor_note_edit(id, cx);
                        app.lsp_buffer_saved(id, cx);
                        app.editor_gutter_refetch(id);
                        // A save is a working-tree edit the `.git` watch cannot
                        // see, and the file tree only sees it while it happens
                        // to be showing that directory.
                        if let Some(dir) = &saved_in {
                            app.scm_invalidate_cwd(host_id, dir, cx);
                        }
                        if pending {
                            app.editor_save_file(id, false, false, window, cx);
                            return;
                        }
                        let close = app
                            .buffer_mut(id)
                            .is_some_and(|f| std::mem::take(&mut f.save_then_close) && !f.dirty);
                        if close {
                            app.editor_drop_buffer(id, cx);
                        }
                        app.editor_saves_landed(window, cx);
                    }
                    SaveOutcome::Conflict(observed) => {
                        f.save_then_close = false;
                        f.note_disk_changed(observed);
                        // The disk has something else, so this text is unsaved
                        // even if nobody edited it. Without that, the next
                        // event would replace it behind the question.
                        f.saved = None;
                        app.editor_note_edit(id, cx);
                        app.editor_saves_failed(id);
                        app.editor_ask_overwrite(id, window, cx);
                    }
                    // The buffer stays as it is, and so does the time it takes
                    // the file to have: if this was written after all, the next
                    // save or the watcher finds a change there and asks.
                    SaveOutcome::Failed(e) if Unanswered::is(&e) => {
                        f.save_then_close = false;
                        f.saved = None;
                        app.editor_note_edit(id, cx);
                        let title = t_fmt(L10nKey::EditorSaveUnknown, &[("name", &name)]);
                        let body = t(L10nKey::EditorSaveUnknownBody);
                        HostOps::notify_unknown(window, cx, &title, body);
                        app.editor_saves_failed(id);
                    }
                    SaveOutcome::Failed(e) => {
                        f.save_then_close = false;
                        // "Save failed" did not say which file, and with more
                        // than one editor tab open that is the first thing you
                        // need to know.
                        let context = t_fmt(L10nKey::EditorSaveFailed, &[("name", &name)]);
                        HostOps::notify_err(window, cx, &context, &e);
                        app.editor_saves_failed(id);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    /// Asked when a save finds the file changed underneath it.
    fn editor_ask_overwrite(&mut self, id: BufferId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.buffer(id) else {
            return;
        };
        let name = f.label();
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::EditorSaveConflictTitle, &[("name", &name)]),
            Some(t(L10nKey::EditorSaveConflictBody)),
            &crate::ui::confirm_answers(t(L10nKey::EditorOverwrite), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn_in(window, async move |app, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = own_window::update(&app, cx, |app, window, cx| {
                app.editor_save_file(id, false, true, window, cx);
            });
        })
        .detach();
    }

    /// Asked when the text holds a character the file's encoding cannot.
    fn editor_offer_utf8(
        &mut self,
        id: BufferId,
        then_close: bool,
        unmappable: char,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        f.save_then_close = false;
        let name = f.label();
        let encoding = f.format.encoding_label();
        self.editor_saves_failed(id);
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(
                L10nKey::EditorEncodeFailedTitle,
                &[("name", &name), ("encoding", encoding)],
            ),
            Some(&t_fmt(
                L10nKey::EditorEncodeFailedBody,
                &[("ch", &unmappable.to_string()), ("encoding", encoding)],
            )),
            &crate::ui::confirm_answers(t(L10nKey::EditorSaveAsUtf8), t(L10nKey::Cancel)),
            cx,
        );
        cx.spawn_in(window, async move |app, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = own_window::update(&app, cx, |app, window, cx| {
                if let Some(f) = app.buffer_mut(id) {
                    f.format = TextFormat {
                        line_ending: f.format.line_ending,
                        ..TextFormat::default()
                    };
                }
                app.editor_save_file(id, then_close, false, window, cx);
            });
        })
        .detach();
    }

    /// Save As: the native panel for a file on this machine, the path bar for
    /// one on a machine the panel cannot browse.
    fn editor_save_as(
        &mut self,
        id: BufferId,
        then_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer(id) else {
            return;
        };
        let suggested = if f.untitled.is_some() {
            PathBuf::from(format!("{}.txt", f.label()))
        } else {
            PathBuf::from(f.label().to_string())
        };
        let dir = match f.path.parent() {
            Some(dir) if f.untitled.is_none() => dir.to_path_buf(),
            _ => self
                .tab_code()
                .and_then(|c| c.roots.first().cloned())
                .unwrap_or_default(),
        };
        if !f.host.id().is_local() {
            let start = if dir.as_os_str().is_empty() {
                suggested
            } else {
                f.host.join(&dir, &suggested.to_string_lossy())
            };
            self.editor_open_bar(
                BarKind::SaveAs { id, then_close },
                start.display().to_string(),
                window,
                cx,
            );
            return;
        }
        let dir = if dir.as_os_str().is_empty() {
            dirs_home()
        } else {
            dir
        };
        let rx = cx.prompt_for_new_path(&dir, suggested.to_str());
        cx.spawn_in(window, async move |app, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                // Cancelled: a close that was waiting for this save must not
                // go ahead on some later, unrelated one.
                let _ = app.update(cx, |app, _cx| app.editor_saves_failed(id));
                return;
            };
            let _ = own_window::update(&app, cx, |app, window, cx| {
                app.editor_save_to(id, path, then_close, window, cx);
            });
        })
        .detach();
    }

    /// Save As from the path bar, to a place on this computer: for a file whose
    /// own machine cannot be reached, or that is wanted here. The bar stays up
    /// until a place is chosen.
    fn editor_save_as_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = self.editor.bar.as_ref() else {
            return;
        };
        let BarKind::SaveAs { id, then_close } = bar.kind else {
            return;
        };
        let typed = bar.input.read(cx).value().to_string();
        let name = Path::new(typed.trim()).file_name().and_then(|n| n.to_str());
        let rx = cx.prompt_for_new_path(&dirs_home(), name);
        cx.spawn_in(window, async move |app, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    if matches!(
                        app.editor.bar.as_ref().map(|b| &b.kind),
                        Some(BarKind::SaveAs { id: up, .. }) if *up == id
                    ) {
                        app.editor.bar = None;
                    }
                    let here = crate::ui::host_registry::HostRegistry::local(cx);
                    app.editor_save_on(here, id, path, then_close, window, cx);
                })
            });
        })
        .detach();
    }

    /// Writes a buffer to a new path and points it there from then on.
    fn editor_save_to(
        &mut self,
        id: BufferId,
        path: PathBuf,
        then_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(host) = self.buffer(id).map(|f| f.host.clone()) {
            self.editor_save_on(host, id, path, then_close, window, cx);
        }
    }

    /// The same, with the machine the path is on.
    fn editor_save_on(
        &mut self,
        host: SharedHost,
        id: BufferId,
        path: PathBuf,
        then_close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(other) = self.buffer_at(host.id(), &path)
            && other != id
        {
            window.push_notification(
                t_fmt(
                    L10nKey::EditorAlreadyOpen,
                    &[("path", &path.display().to_string())],
                ),
                cx,
            );
            self.editor_saves_failed(id);
            return;
        }
        if let Some(f) = self.buffer_mut(id) {
            if f.host.id() != host.id() {
                // Whatever is still out was asked of the other machine, which
                // may never answer.
                f.host = host;
                f.sftp = None;
                f.save_seq = f.save_seq.wrapping_add(1);
                f.reload_seq = f.reload_seq.wrapping_add(1);
                f.saving = false;
            }
            f.path = path.clone();
            f.untitled = None;
            f.conflict = None;
            // A new file keeps the format the buffer had; its own
            // `.editorconfig` is read the next time it opens.
            let language = language_for_path(&path);
            f.input
                .update(cx, |st, cx| st.set_highlighter(language, cx));
        }
        self.editor_rebuild_watcher(cx);
        // Written as a save to a file already known to be the one intended:
        // the native panel has asked about replacing an existing file, and
        // the path bar asks before it gets here.
        self.editor_save_file(id, then_close, true, window, cx);
    }

    fn editor_open_bar(
        &mut self,
        kind: BarKind,
        initial: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = match kind {
            BarKind::GoToLine => {
                let total = self
                    .active_buffer()
                    .map(|f| f.input.read(cx).text().lines_len())
                    .unwrap_or(1);
                t_fmt(
                    L10nKey::EditorGoToLinePlaceholder,
                    &[("total", &total.to_string())],
                )
            }
            BarKind::SaveAs { .. } => t(L10nKey::EditorSaveAsPlaceholder).to_string(),
            BarKind::Rename { .. } => t_fmt(L10nKey::LspRenamePlaceholder, &[("name", &initial)]),
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(initial)
        });
        let sub = own_window::subscribe(
            &input,
            cx,
            |this: &mut Tty7App, _input, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::PressEnter { .. } => this.editor_submit_bar(window, cx),
                    // Clicking away from a go-to-line box is how you say never
                    // mind. A Save As is left up: it may be half-typed.
                    InputEvent::Blur => {
                        if matches!(
                            this.editor.bar.as_ref().map(|b| &b.kind),
                            Some(BarKind::GoToLine | BarKind::Rename { .. })
                        ) {
                            this.editor.bar = None;
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            },
        );
        input.update(cx, |st, cx| st.focus(window, cx));
        self.editor_drop_bar();
        self.editor.bar = Some(EditorBar {
            kind,
            input,
            _sub: sub,
        });
        cx.notify();
    }

    pub(crate) fn editor_go_to_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.code_panel_visible() || self.active_buffer().is_none() {
            return;
        }
        if let Some(f) = self.tab_code().and_then(TabCode::active_id)
            && let Some(f) = self.buffer_mut(f)
        {
            // There is no line to land on in the rendered view.
            f.preview = false;
        }
        self.editor_open_bar(BarKind::GoToLine, String::new(), window, cx);
    }

    fn editor_close_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_drop_bar();
        self.focus_editor(window, cx);
        cx.notify();
    }

    /// Takes the bar down unanswered. A close that was waiting for the save it
    /// asked about must not go ahead on some later, unrelated one.
    fn editor_drop_bar(&mut self) {
        if let Some(bar) = self.editor.bar.take()
            && let BarKind::SaveAs { id, .. } = bar.kind
        {
            self.editor_saves_failed(id);
        }
    }

    fn editor_submit_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bar) = self.editor.bar.as_ref() else {
            return;
        };
        let text = bar.input.read(cx).value().to_string();
        match bar.kind {
            BarKind::GoToLine => {
                let Some((line, column)) = parse_line_target(&text) else {
                    return;
                };
                self.editor_close_bar(window, cx);
                let Some(f) = self.active_buffer() else {
                    return;
                };
                let input = f.input.clone();
                let lines = input.read(cx).text().lines_len().max(1) as u32;
                let position = Position {
                    line: line.min(lines) - 1,
                    character: column - 1,
                };
                place_cursor(input, position, CURSOR_SCROLL_ATTEMPTS, window, cx);
            }
            BarKind::Rename { id, offset } => {
                let name = text.trim().to_string();
                if name.is_empty() {
                    return;
                }
                self.editor_close_bar(window, cx);
                self.lsp_rename(id, offset, name, window, cx);
            }
            BarKind::SaveAs { id, then_close } => {
                let path = PathBuf::from(text.trim());
                if path.as_os_str().is_empty() {
                    return;
                }
                let Some((host, seq)) = self.buffer(id).map(|f| (f.host.clone(), f.save_seq))
                else {
                    return;
                };
                if !host.is_absolute(&path) {
                    return;
                }
                self.editor.bar = None;
                cx.notify();
                let check = path.clone();
                let host_id = host.id();
                HostOps::run_in(
                    host,
                    window,
                    cx,
                    move |h| match h.stat(&check) {
                        Ok(_) => Ok(true),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                        Err(e) => Err(e),
                    },
                    move |app, exists: std::io::Result<bool>, window, cx| {
                        // Saved on another machine meanwhile.
                        if app.buffer(id).is_none_or(|f| f.save_seq != seq) {
                            return;
                        }
                        let kind = BarKind::SaveAs { id, then_close };
                        let typed = path.display().to_string();
                        // Asked again over the connection the file is on now.
                        // Even an answer may have been about another server,
                        // which got the number of the old pane. The bar is
                        // answered already, so it leaves the one that is up
                        // and the focus alone.
                        if app.editor_host_moved(id, host_id, cx) {
                            let (up, focused) = (app.editor.bar.take(), window.focused(cx));
                            app.editor_open_bar(kind, typed, window, cx);
                            app.editor_submit_bar(window, cx);
                            app.editor.bar = up;
                            if let Some(focused) = focused {
                                window.focus(&focused, cx);
                            }
                            return;
                        }
                        let exists = match exists {
                            Ok(exists) => exists,
                            // Not known, so nothing is written: there may be a
                            // file to ask about. The bar comes back, with its
                            // other places to save to.
                            Err(e) => {
                                let Some(name) = app.buffer(id).map(OpenFile::label) else {
                                    return;
                                };
                                let in_front = app.code_panel_visible()
                                    && app.active_buffer().is_some_and(|f| f.id() == id);
                                if app.editor.bar.is_some() || !in_front {
                                    // Not in place of another one, nor over
                                    // another file.
                                    app.editor_saves_failed(id);
                                } else {
                                    app.editor_open_bar(kind, typed, window, cx);
                                }
                                let context = t_fmt(L10nKey::EditorSaveFailed, &[("name", &name)]);
                                HostOps::notify_err(window, cx, &context, &e);
                                return;
                            }
                        };
                        if !exists {
                            app.editor_save_to(id, path, then_close, window, cx);
                            return;
                        }
                        let answer = window.prompt(
                            PromptLevel::Warning,
                            &t_fmt(
                                L10nKey::EditorReplaceExisting,
                                &[("path", &path.display().to_string())],
                            ),
                            None,
                            &crate::ui::confirm_answers(
                                t(L10nKey::EditorReplace),
                                t(L10nKey::Cancel),
                            ),
                            cx,
                        );
                        cx.spawn_in(window, async move |app, cx| {
                            if !matches!(answer.await, Ok(0)) {
                                let _ = app.update(cx, |app, _cx| app.editor_saves_failed(id));
                                return;
                            }
                            let _ = own_window::update(&app, cx, |app, window, cx| {
                                // Saved on another machine meanwhile, which
                                // the question was not about.
                                if app.buffer(id).is_none_or(|f| f.save_seq != seq) {
                                    return;
                                }
                                app.editor_save_to(id, path, then_close, window, cx);
                            });
                        })
                        .detach();
                    },
                );
            }
        }
    }

    /// Closes the file at `pos` in the active tab's strip. Asks first only
    /// when this is the last tab showing a buffer with unsaved changes.
    pub(crate) fn editor_close_file(
        &mut self,
        pos: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_ix = self.active;
        let Some(id) = self.tab_code().and_then(|c| c.files.get(pos).copied()) else {
            return;
        };
        let Some(f) = self.buffer(id) else {
            return;
        };
        if !f.dirty || self.buffer_refs(id) > 1 {
            self.editor_remove_from_tab(tab_ix, id, cx);
            return;
        }
        let name = f.label();
        let answer = window.prompt(
            PromptLevel::Warning,
            &t_fmt(L10nKey::EditorUnsavedChanges, &[("name", &name)]),
            None,
            // Cancel sits between Save and Discard on purpose. The platform
            // renders the first button as the default and lays the rest out
            // beside it, so Discard was landing directly next to the key that
            // Return presses. Apple separates them for exactly this reason.
            // Three answers, so the shared helper does not fit: Save keeps
            // index 0 (rightmost, Return), Cancel takes Escape, and Discard
            // sits on the far left where nothing lands by reflex.
            &[
                gpui::PromptButton::ok(t(L10nKey::Save)),
                gpui::PromptButton::cancel(t(L10nKey::Cancel)),
                gpui::PromptButton::ok(t(L10nKey::EditorDiscard)),
            ],
            cx,
        );
        cx.spawn_in(window, async move |app, cx| {
            let Ok(choice) = answer.await else { return };
            let _ = own_window::update(&app, cx, |app, window, cx| match choice {
                0 => app.editor_save_file(id, true, false, window, cx),
                2 => app.editor_drop_buffer(id, cx),
                _ => {}
            });
        })
        .detach();
    }

    /// Closes the file with this buffer in the front tab's strip, wherever
    /// it has moved to since a menu was built for it.
    fn editor_close_buffer(&mut self, id: BufferId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .tab_code()
            .and_then(|c| c.files.iter().position(|f| *f == id))
        {
            self.editor_close_file(pos, window, cx);
        }
    }

    /// Closes a file that is gone from disk. Its unsaved edits are nowhere
    /// else, so they are asked about like any others.
    fn editor_close_deleted(&mut self, id: BufferId, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer(id).is_some_and(|f| f.dirty) {
            self.editor_close_buffer(id, window, cx);
        } else {
            self.editor_drop_buffer(id, cx);
        }
    }

    /// Closes several files in the front tab's strip, asking once about the
    /// ones whose edits would be lost with them — not those another tab still
    /// shows.
    fn editor_close_buffers(
        &mut self,
        ids: Vec<BufferId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_ix = self.active;
        let Some(tab) = self.tabs.get(tab_ix).map(|t| t.tree_id.get()) else {
            return;
        };
        let unsaved: Vec<BufferId> = ids
            .iter()
            .copied()
            .filter(|id| self.buffer(*id).is_some_and(|f| f.dirty) && self.buffer_refs(*id) == 1)
            .collect();
        if self.editor_guard_unsaved(
            unsaved,
            AfterUnsaved::CloseFiles(tab, ids.clone()),
            window,
            cx,
        ) {
            return;
        }
        for id in ids {
            self.editor_remove_from_tab(tab_ix, id, cx);
        }
    }

    /// Types `@path` into the running agent's prompt, with the selected
    /// lines after it when there are any.
    fn editor_attach_to_agent(
        &mut self,
        id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer(id).filter(|f| f.untitled.is_none()) else {
            return;
        };
        let state = f.input.read(cx);
        let suffix = match selected_lines(state.text(), state.selected_range()) {
            Some((a, b)) if a == b => format!("#L{a}"),
            Some((a, b)) => format!("#L{a}-{b}"),
            None => String::new(),
        };
        let path = f.path.clone();
        self.attach_path_to_agent(&path, &suffix, window, cx);
    }

    /// Right-click in the text. Edits dispatch to the editor itself, so each
    /// row shows the chord that does the same thing.
    fn editor_body_menu(
        menu: PopupMenu,
        app: &gpui::WeakEntity<Self>,
        id: BufferId,
        cx: &gpui::App,
    ) -> PopupMenu {
        use gpui_component::input as edit;
        let Some(this) = app.upgrade() else {
            return menu;
        };
        let this = this.read(cx);
        let Some(f) = this.buffer(id) else {
            return menu;
        };
        let state = f.input.read(cx);
        let selected = !state.selected_range().is_empty();
        let mut menu = menu.min_w(px(220.)).action_context(state.focus_handle(cx));
        if f.untitled.is_none() {
            menu = menu
                .item(
                    PopupMenuItem::new(t(L10nKey::FileTreeContextAttachAgent)).on_click({
                        let app = app.clone();
                        move |_, window, cx| {
                            let _ = app
                                .update(cx, |this, cx| this.editor_attach_to_agent(id, window, cx));
                        }
                    }),
                )
                .separator();
        }
        let menu = menu
            .menu(t(L10nKey::AppMenuUndo), Box::new(edit::Undo))
            .menu(t(L10nKey::AppMenuRedo), Box::new(edit::Redo))
            .separator()
            .menu_with_disabled(t(L10nKey::AppMenuCut), Box::new(edit::Cut), !selected)
            .menu_with_disabled(t(L10nKey::AppMenuCopy), Box::new(edit::Copy), !selected)
            .menu_with_disabled(
                t(L10nKey::AppMenuPaste),
                Box::new(edit::Paste),
                cx.read_from_clipboard().is_none(),
            )
            .menu(t(L10nKey::AppMenuSelectAll), Box::new(edit::SelectAll))
            .separator()
            // The line commands act on every line a cursor or selection
            // touches. Their chords live on gpui-component's `CodeEditor` key
            // context and are re-added in `keymap::fixed_bindings`, so they
            // beat the app's own keys while the editor has focus.
            .menu(
                t(L10nKey::EditorToggleComment),
                Box::new(edit::ToggleLineComment),
            )
            .menu(t(L10nKey::EditorMoveLineUp), Box::new(edit::MoveLineUp))
            .menu(t(L10nKey::EditorMoveLineDown), Box::new(edit::MoveLineDown))
            .menu(
                t(L10nKey::EditorDuplicateLine),
                Box::new(edit::CopyLineDown),
            )
            .menu(t(L10nKey::EditorDeleteLine), Box::new(edit::DeleteLine))
            .separator()
            .menu(t(L10nKey::AppMenuFind), Box::new(edit::Search))
            .menu(
                t(L10nKey::EditorGoToLineAction),
                Box::new(crate::core::actions::EditorGoToLine),
            )
            .menu_with_disabled(
                t(L10nKey::EditorGitRevertChange),
                Box::new(crate::core::actions::EditorRevertChange),
                !this.editor_gutter_can_revert(id, cx),
            )
            .menu(
                t(L10nKey::EditorGoToMatchingBracket),
                Box::new(edit::MoveToMatchingBracket),
            );
        let menu = this.lsp_menu_items(menu, id, cx);
        this.editor_file_menu_items(menu, id, app, cx)
    }

    /// Right-click on a file in the header's strip.
    fn editor_tab_menu(
        menu: PopupMenu,
        app: &gpui::WeakEntity<Self>,
        pos: usize,
        cx: &gpui::App,
    ) -> PopupMenu {
        let Some(this) = app.upgrade() else {
            return menu;
        };
        let this = this.read(cx);
        let Some(files) = this.tab_code().map(|c| c.files.clone()) else {
            return menu;
        };
        let Some(&id) = files.get(pos) else {
            return menu;
        };
        let others: Vec<BufferId> = files.iter().copied().filter(|f| *f != id).collect();
        let right = files[pos + 1..].to_vec();
        let close = |label: L10nKey, ids: Vec<BufferId>| {
            let app = app.clone();
            PopupMenuItem::new(t(label))
                .disabled(ids.is_empty())
                .on_click(move |_, window, cx| {
                    let ids = ids.clone();
                    let _ = app.update(cx, |this, cx| this.editor_close_buffers(ids, window, cx));
                })
        };
        let menu = menu
            .min_w(px(220.))
            .item(
                PopupMenuItem::new(t(L10nKey::TabContextCloseTab)).on_click({
                    let app = app.clone();
                    move |_, window, cx| {
                        let _ = app.update(cx, |this, cx| this.editor_close_buffer(id, window, cx));
                    }
                }),
            )
            .item(close(L10nKey::AppMenuCloseOtherTabs, others))
            .item(close(L10nKey::AppMenuCloseTabsRight, right));
        this.editor_file_menu_items(menu, id, app, cx)
    }

    /// What both menus offer for the file as a whole: open it outside tty7,
    /// show it in its folder, copy where it is. Nothing for a file that has
    /// never been saved, since it is not anywhere yet.
    fn editor_file_menu_items(
        &self,
        menu: PopupMenu,
        id: BufferId,
        app: &gpui::WeakEntity<Self>,
        cx: &gpui::App,
    ) -> PopupMenu {
        let Some(f) = self.buffer(id).filter(|f| f.untitled.is_none()) else {
            return menu;
        };
        let path = f.path.clone();
        // Only this machine's desktop can open or show a file, and only a
        // file that is on this machine — the same rule as the file tree.
        let local = f.host.id().is_local();
        let mut menu = menu.separator();
        if local && self.can_spawn_locally(cx) && !is_program(&path) {
            let browser = opens_in_browser(&path);
            let label = match browser {
                true => t(L10nKey::PanelOpenInBrowser),
                false => t(L10nKey::AppMenuOpenLinkWithDefaultApp),
            };
            let opener: fn(&Path) -> std::io::Result<()> = match browser {
                true => open_in_browser,
                false => crate::terminal::view::open_file_path,
            };
            menu = menu.item(PopupMenuItem::new(label).on_click({
                let app = app.clone();
                let path = path.clone();
                move |_, window, cx| {
                    let _ = app.update(cx, |_, cx| Self::open_with(&path, opener, window, cx));
                }
            }));
        }
        if local {
            menu = menu.item(
                PopupMenuItem::new(crate::ui::right_panel::reveal_label()).on_click({
                    let path = path.clone();
                    move |_, _window, cx| {
                        cx.reveal_path(&crate::ui::path_display::native_separators(&path));
                    }
                }),
            );
        }
        let copy = |label: L10nKey, text: String| {
            PopupMenuItem::new(t(label)).on_click(move |_, _window, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
            })
        };
        // A remote host's paths are already spelled its own way; only one on
        // this machine is re-spelled with its separators.
        let full = match local {
            true => crate::ui::path_display::native_separators(&path)
                .display()
                .to_string(),
            false => path.display().to_string(),
        };
        menu = menu.item(copy(L10nKey::FileTreeContextCopyPath, full));
        if let Some(rel) = self.path_under_tree_root(&path) {
            let rel = match local {
                true => crate::ui::path_display::native_separators(&rel)
                    .display()
                    .to_string(),
                false => rel.display().to_string(),
            };
            menu = menu.item(copy(L10nKey::EditorCopyRelativePath, rel));
        }
        menu
    }

    pub(crate) fn editor_close_active_if_focused(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let empty = self
            .tab_code()
            .is_some_and(|c| c.visible && c.files.is_empty());
        // ⌘⇧E on an empty panel hands the focus to the file tree, so from
        // there ⌘W is the empty panel's too.
        let tree = empty && self.file_tree.focus_handle.contains_focused(window, cx);
        if !(tree || self.editor_panel_has_focus(window, cx)) {
            return false;
        }
        let Some(code) = self.tab_code_mut() else {
            return false;
        };
        if code.files.is_empty() {
            code.visible = false;
            self.editor.had_focus = None;
            self.editor_drop_bar();
            self.file_tree.editing = None;
            self.focus_active(window, cx);
            cx.notify();
            return true;
        }
        let active = code.active;
        self.editor_close_file(active, window, cx);
        true
    }

    /// Takes a buffer out of one tab's strip, and drops it once no tab shows
    /// it any more.
    fn editor_remove_from_tab(&mut self, tab_ix: usize, id: BufferId, cx: &mut Context<Self>) {
        if let Some(code) = self
            .tabs
            .get_mut(tab_ix)
            .and_then(|t| t.code.as_deref_mut())
        {
            code.close_in_focused(id);
        }
        if self.buffer_refs(id) == 0 {
            self.editor_drop_buffer(id, cx);
        }
        cx.notify();
    }

    /// Forgets a buffer everywhere, edits and all.
    fn editor_drop_buffer(&mut self, id: BufferId, cx: &mut Context<Self>) {
        // Whatever was waiting on this buffer to be saved is not going to
        // see that happen now.
        self.editor_saves_failed(id);
        for code in self.tabs.iter_mut().filter_map(|t| t.code.as_deref_mut()) {
            code.forget_everywhere(id);
        }
        self.editor.buffers.retain(|b| b.id() != id);
        self.editor.nav.forget_buffer(id);
        if matches!(
            self.editor.bar.as_ref().map(|b| &b.kind),
            Some(BarKind::SaveAs { id: bar_id, .. }) if *bar_id == id
        ) {
            self.editor.bar = None;
        }
        self.editor_rebuild_watcher(cx);
        cx.notify();
    }

    // ---- Unsaved changes standing in the way of a close ----

    /// Asks about unsaved buffers before `then` goes ahead. Returns `true`
    /// when there was something to ask about: the caller stops there, and the
    /// answer carries the close on — after saving, after discarding, or not
    /// at all.
    pub(crate) fn editor_guard_unsaved(
        &mut self,
        ids: Vec<BufferId>,
        then: AfterUnsaved,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if ids.is_empty() {
            return false;
        }
        if self.editor.unsaved_prompt_open {
            return true;
        }
        self.editor.unsaved_prompt_open = true;
        let names: Vec<SharedString> = ids
            .iter()
            .filter_map(|id| self.buffer(*id).map(OpenFile::label))
            .collect();
        let title = match names.as_slice() {
            [one] => t_fmt(L10nKey::EditorUnsavedChanges, &[("name", one)]),
            _ => t_fmt(
                L10nKey::EditorUnsavedChangesMany,
                &[("count", &names.len().to_string())],
            ),
        };
        let mut body: Vec<String> = names.iter().take(8).map(|n| n.to_string()).collect();
        if names.len() > 8 {
            body.push("…".into());
        }
        let body = (names.len() > 1).then(|| body.join("\n"));
        // Above the names: what does not fit on the card is cut off below, and
        // Return says yes to this as well.
        let note = match &then {
            AfterUnsaved::EndingSsh(sessions, _) => sessions.note(),
            _ => None,
        };
        let body = match (note, body) {
            (Some(note), Some(body)) => Some(format!("{note}\n\n{body}")),
            (note, body) => note.or(body),
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            body.as_deref(),
            // The same arrangement as closing a single file, and for the same
            // reason: Discard as far from Return as the dialog allows.
            &[
                gpui::PromptButton::ok(if names.len() > 1 {
                    t(L10nKey::EditorSaveAll)
                } else {
                    t(L10nKey::Save)
                }),
                gpui::PromptButton::cancel(t(L10nKey::Cancel)),
                gpui::PromptButton::ok(t(L10nKey::EditorDiscard)),
            ],
            cx,
        );
        // Showing it is part of the question: the file being asked about may
        // be behind the terminal, in a tab that is not the one in front.
        if let Some(tab_ix) = ids.first().and_then(|id| {
            self.tabs
                .iter()
                .position(|t| t.code.as_deref().is_some_and(|c| c.shows(*id)))
        }) && tab_ix == self.active
            && let Some(code) = self.tab_code_mut()
            && let Some(pos) = {
                if !code.files.contains(&ids[0]) {
                    code.swap_focus();
                }
                code.files.iter().position(|f| *f == ids[0])
            }
        {
            code.active = pos;
            code.visible = true;
            self.leave_bot_page(window, cx);
        }
        cx.spawn_in(window, async move |app, cx| {
            let choice = answer.await;
            // In the window that asked. `app.update_in` is the one that drew
            // the app last, which can be the settings window, or, just after
            // that closed, none: the answer would be lost and the question
            // never asked again.
            let _ = cx.update(|window, cx| {
                app.update(cx, |app, cx| {
                    app.editor.unsaved_prompt_open = false;
                    match choice {
                        Ok(0) => {
                            app.editor.waiters.push(SaveWaiter {
                                ids: ids.clone(),
                                then,
                            });
                            for id in ids {
                                app.editor_save_file(id, false, false, window, cx);
                            }
                        }
                        Ok(2) => {
                            for id in ids {
                                app.editor_drop_buffer(id, cx);
                            }
                            app.editor_continue(then, window, cx);
                        }
                        _ => cx.notify(),
                    }
                })
            });
        })
        .detach();
        true
    }

    /// Runs whatever close was waiting on saves that have now all landed.
    fn editor_saves_landed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (ready, waiting): (Vec<SaveWaiter>, Vec<SaveWaiter>) =
            std::mem::take(&mut self.editor.waiters)
                .into_iter()
                // Edited while it was being written, or while another was: no
                // save of that text is on its way, and the next one can come
                // hours later, meant for nothing but the file. A file without
                // a name yet is still being asked for one.
                .filter(|w| {
                    !w.ids.iter().any(|id| {
                        self.buffer(*id)
                            .is_some_and(|f| f.dirty && !f.saving && f.untitled.is_none())
                    })
                })
                .partition(|w| {
                    w.ids.iter().all(|id| {
                        self.buffer(*id)
                            .is_none_or(|f| !f.dirty && !f.saving && f.untitled.is_none())
                    })
                });
        self.editor.waiters = waiting;
        for w in ready {
            self.editor_continue(w.then, window, cx);
        }
    }

    /// A save that was part of a close did not happen, so neither does the
    /// close: whatever it would have thrown away is still unsaved.
    fn editor_saves_failed(&mut self, id: BufferId) {
        self.editor.waiters.retain(|w| !w.ids.contains(&id));
    }

    fn editor_continue(&mut self, then: AfterUnsaved, window: &mut Window, cx: &mut Context<Self>) {
        match then {
            AfterUnsaved::CloseTab(tab) => {
                if let Some(ix) = self.tab_index_of(tab) {
                    self.close_tab(ix, window, cx);
                }
            }
            AfterUnsaved::CloseFiles(tab, ids) => {
                if let Some(ix) = self.tab_index_of(tab) {
                    for id in ids {
                        self.editor_remove_from_tab(ix, id, cx);
                    }
                }
            }
            AfterUnsaved::ClosePane(pane) => self.close_pane_after_unsaved(pane, window, cx),
            AfterUnsaved::CloseWindow { keep_workspace } => {
                self.close_window_after_unsaved(keep_workspace, window, cx)
            }
            AfterUnsaved::EndWorkspace(workspace, end) => {
                crate::ui::windows::end_workspace(cx, workspace, end)
            }
            AfterUnsaved::Quit(server) => {
                crate::ui::windows::quit_through(cx, self.workspace, server)
            }
            AfterUnsaved::EndingSsh(agreed, then) => {
                self.go_on_ending_ssh(agreed, *then, window, cx)
            }
        }
    }

    // ---- The file tree moving files out from under their buffers ----

    /// A file or folder was renamed through tty7: buffers at or under the old
    /// path follow it. Without this the buffer kept the old name, and the next
    /// save wrote a second copy there.
    pub(crate) fn editor_path_moved(
        &mut self,
        host: HostId,
        from: &Path,
        to: &Path,
        cx: &mut Context<Self>,
    ) {
        let mut moved = false;
        for f in self.editor.buffers.iter_mut() {
            if f.untitled.is_some() || f.host.id() != host {
                continue;
            }
            let Ok(rest) = f.path.strip_prefix(from) else {
                continue;
            };
            f.path = if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            };
            let language = language_for_path(&f.path);
            f.input
                .update(cx, |st, cx| st.set_highlighter(language, cx));
            moved = true;
        }
        if moved {
            self.editor_rebuild_watcher(cx);
            cx.notify();
        }
    }

    /// A file or folder was deleted through tty7: its buffers say so rather
    /// than waiting for the watcher, which a remote host may not have.
    pub(crate) fn editor_path_removed(
        &mut self,
        host: HostId,
        path: &Path,
        cx: &mut Context<Self>,
    ) {
        for f in self.editor.buffers.iter_mut() {
            if f.untitled.is_none() && f.host.id() == host && f.path.starts_with(path) {
                f.conflict = Some(DiskConflict::Deleted);
                f.disk_mtime = None;
            }
        }
        cx.notify();
    }

    // ---- Changes made by something else ----

    pub(crate) fn editor_handle_external_change(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The watcher's own host: the events came from its machine, whatever
        // the window has moved on to since.
        let Some(host) = self.editor.watch_host.clone() else {
            return;
        };
        let host_id = host.id();
        let p = path.to_path_buf();
        let landed = p.clone();
        HostOps::run_in(
            host,
            window,
            cx,
            move |h| match h.stat(&p) {
                Ok(m) => Observed::Present(m.mtime),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Observed::Missing,
                // Unreadable for some other reason: say nothing rather than
                // call a file deleted that may well still be there.
                Err(_) => Observed::Present(None),
            },
            move |app, observed, window, cx| {
                app.editor_apply_external_change(host_id, &landed, observed, window, cx)
            },
        );
    }

    fn editor_apply_external_change(
        &mut self,
        host: HostId,
        path: &Path,
        observed: Observed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.buffer_at(host, path) else {
            return;
        };
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        match classify_external_change(f.saving, f.dirty, f.disk_mtime, observed) {
            ExternalChange::Ignore => f.look_again |= f.saving,
            ExternalChange::Conflict => {
                let Observed::Present(mtime) = observed else {
                    return;
                };
                f.note_disk_changed(mtime);
                cx.notify();
            }
            ExternalChange::Deleted => {
                f.conflict = Some(DiskConflict::Deleted);
                f.disk_mtime = None;
                cx.notify();
            }
            ExternalChange::Reload => self.editor_reload_from_disk(id, false, window, cx),
        }
    }

    /// Reads a buffer's file again. An edit that is there by the time that has
    /// landed is a conflict like any other, unless `discard_edits`: the user
    /// was shown one and asked for the file instead.
    pub(crate) fn editor_reload_from_disk(
        &mut self,
        id: BufferId,
        discard_edits: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(f) = self.buffer_mut(id) else {
            return;
        };
        if f.untitled.is_some() {
            return;
        }
        let target = f.path.clone();
        let host = f.host.clone();
        let host_id = host.id();
        let path = target.clone();
        let known_mtime = f.disk_mtime;
        let edits = f.input.read(cx).edit_version();
        f.reload_seq = f.reload_seq.wrapping_add(1);
        let seq = f.reload_seq;
        HostOps::run_in(
            host,
            window,
            cx,
            move |h| {
                // The time first, as in `load_file`: a write between the two
                // is then newer than what the buffer says it holds, so its
                // event reads the file again and a save does not go over it.
                let mtime = h.stat(&target)?.mtime;
                let bytes = h.read_file(&target, MAX_FILE_BYTES)?;
                let decoded = editor_text::decode(&bytes).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "no longer text")
                })?;
                Ok((decoded, mtime))
            },
            move |app,
                  result: std::io::Result<(editor_text::Decoded, Option<MTime>)>,
                  window,
                  cx| {
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                // Overtaken by another look at the disk, or the buffer has
                // moved to another path.
                if f.reload_seq != seq || f.path != path {
                    return;
                }
                // What was typed since was not in view when the banner was
                // answered.
                let discard_edits = discard_edits && f.input.read(cx).edit_version() == edits;
                // Settled with the disk another way since. Saved or kept, this
                // is too late. Found gone, the file may be back already, with
                // no event left to say so, and only the disk can tell. That
                // reload starts from "gone", so it does not come by here again
                // for the same reason.
                if f.disk_mtime != known_mtime {
                    if f.conflict == Some(DiskConflict::Deleted) {
                        app.editor_reload_from_disk(id, discard_edits, window, cx);
                    }
                    return;
                }
                // The same file, on another connection by now: what the last
                // one had to say, an error most likely, is not about this one.
                if app.editor_host_moved(id, host_id, cx) {
                    app.editor_reload_from_disk(id, discard_edits, window, cx);
                    return;
                }
                let Some(f) = app.buffer_mut(id) else {
                    return;
                };
                let (decoded, mtime) = match result {
                    Ok(ok) => ok,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        f.conflict = Some(DiskConflict::Deleted);
                        f.disk_mtime = None;
                        cx.notify();
                        return;
                    }
                    // Unreadable for a moment — mid-write, say — is not a
                    // reason to touch the buffer; the next change event tries
                    // again.
                    Err(e) => {
                        log::warn!("editor: reload of {} failed: {e}", f.path.display());
                        return;
                    }
                };
                if !discard_edits && (f.saving || f.is_unsaved(cx)) {
                    f.conflict = Some(DiskConflict::Changed(mtime));
                    cx.notify();
                    return;
                }
                f.disk_mtime = mtime;
                f.conflict = None;
                f.saved = Some(Fingerprint::of_str(&decoded.text));
                f.format = decoded.format;
                f.saved_format = decoded.format;
                let input = f.input.clone();
                replace_buffer_text(&input, &decoded.text, window, cx);
                // The replace reports its own change, but only once effects
                // flush; settle it now so nothing reads a stale flag first.
                app.editor_note_edit(id, cx);
            },
        );
    }

    // ---- Keeping the registry, the tabs and the session store in step ----

    /// Once per frame: buffers no tab shows any more are dropped — or, if
    /// they hold unsaved work, handed to the tab in front rather than lost —
    /// the active tab gets back the files it had open last time, files on a
    /// pane's SFTP connection move to the pane that took its place, and any
    /// tab whose files changed is recorded for next time.
    ///
    /// Done here rather than at each place a tab can go — a close, a shell
    /// that exits, a tab dragged into another, a workspace switch, a server
    /// restart — because this sees all of them, including ones added later.
    pub(crate) fn editor_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A tab that left and came back under the same id — a server restart
        // rebuilds every tab that way — gets its files back like a relaunch.
        if self.editor.restored.len() > self.tabs.len() {
            let live: HashSet<TabId> = self.tabs.iter().map(|t| t.tree_id.get()).collect();
            self.editor.restored.retain(|id| live.contains(id));
        }
        self.editor_follow_sftp_panes(cx);
        self.editor_adopt_orphans(window, cx);
        self.editor_restore_active(window, cx);
        self.editor_record_sessions(cx);
    }

    fn editor_adopt_orphans(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // No tabs at all is the gap in the middle of a server restart or a
        // workspace switch, not a verdict on the buffers: wait for the tabs.
        if self.editor.buffers.is_empty() || self.tabs.is_empty() {
            return;
        }
        let shown: HashSet<BufferId> = self
            .tabs
            .iter()
            .filter_map(|t| t.code.as_deref())
            .flat_map(TabCode::all_files)
            .collect();
        let orphans: Vec<(BufferId, bool)> = self
            .editor
            .buffers
            .iter()
            .filter(|b| !shown.contains(&b.id()))
            .map(|b| (b.id(), b.dirty))
            .collect();
        if orphans.is_empty() {
            return;
        }
        let mut changed = false;
        for (id, dirty) in orphans {
            if !dirty {
                self.editor.buffers.retain(|b| b.id() != id);
                self.editor.nav.forget_buffer(id);
                changed = true;
                continue;
            }
            // Nowhere to put it (every tab gone mid-restart): keep it, and it
            // is adopted on a later frame.
            let Some(tab) = self.tabs.get(self.active).map(|t| t.tree_id.get()) else {
                continue;
            };
            let name = self.buffer(id).map(OpenFile::label).unwrap_or_default();
            self.editor_show_in_tab(tab, id, false, window, cx);
            window.push_notification(t_fmt(L10nKey::EditorOrphanAdopted, &[("name", &name)]), cx);
            changed = true;
        }
        if changed {
            self.editor_rebuild_watcher(cx);
            cx.notify();
        }
    }

    fn editor_restore_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let tab_id = tab.tree_id.get();
        if !self.editor.restored.insert(tab_id) {
            return;
        }
        if tab.code.as_deref().is_some_and(|c| !c.files.is_empty()) {
            return;
        }
        let Some(state) = editor_session::get(cx, tab_id) else {
            return;
        };
        // The left group can be empty while the right is not: it held only
        // files that are not recorded (untitled, remote).
        if state.files.is_empty() && state.split.as_ref().is_none_or(|s| s.files.is_empty()) {
            return;
        }
        let Some(host) = self.active_host(cx) else {
            return;
        };
        // What was recorded is what is being put back; recording it again
        // before the files have loaded would write down an empty tab.
        self.editor.recorded.insert(tab_id, state.clone());
        // Both groups' files in one trip, the left group's first.
        let files: Vec<PathBuf> = state
            .files
            .iter()
            .chain(state.split.iter().flat_map(|s| s.files.iter()))
            .cloned()
            .collect();
        let requested = files.clone();
        HostOps::run_in(
            host.clone(),
            window,
            cx,
            move |h| {
                files
                    .into_iter()
                    .map(|p| load_file(h, p).ok())
                    .collect::<Vec<_>>()
            },
            move |app, loaded: Vec<Option<Loaded>>, window, cx| {
                let mut opened: Vec<(PathBuf, BufferId)> = Vec::new();
                for (path, l) in requested.into_iter().zip(loaded) {
                    if let Some(l) = l {
                        let id = app.editor_install(host.clone(), l, tab_id, false, window, cx);
                        opened.push((path, id));
                    }
                }
                let group = |paths: &[PathBuf], active: usize| -> (Vec<BufferId>, usize) {
                    let front = paths.get(active);
                    let mut ids: Vec<BufferId> = Vec::new();
                    let mut at = 0;
                    for path in paths {
                        let Some(&(_, id)) = opened.iter().find(|(p, _)| p == path) else {
                            continue;
                        };
                        if ids.contains(&id) {
                            continue;
                        }
                        if Some(path) == front {
                            at = ids.len();
                        }
                        ids.push(id);
                    }
                    (ids, at)
                };
                let (left, left_active) = group(&state.files, state.active);
                let right = state
                    .split
                    .as_ref()
                    .map(|s| (group(&s.files, s.active), s.focused));
                let Some(tab_ix) = app.tab_index_of(tab_id) else {
                    return;
                };
                let Some(code) = app.tabs[tab_ix].code.as_deref_mut() else {
                    return;
                };
                let restored: Vec<BufferId> = opened.iter().map(|(_, id)| *id).collect();
                // Merged into what the tab has now, not written over it: a
                // file opened, or a split made, while these were loading stays.
                let untouched = code.restore_groups(
                    &restored,
                    (left, left_active),
                    right.map(|((files, active), focused)| (files, active, focused)),
                );
                let visible = state.visible && !code.files.is_empty();
                code.visible |= visible;
                // Only a restore nobody has touched takes the keyboard; one the
                // reader has moved on from leaves it where they put it.
                if untouched && tab_ix == app.active && visible {
                    app.focus_editor(window, cx);
                }
                cx.notify();
            },
        );
    }

    fn editor_record_sessions(&mut self, cx: &mut Context<Self>) {
        let spawn_host = self.spawn_host(cx);
        let mut changed: Vec<(TabId, TabEditor)> = Vec::new();
        for tab in &self.tabs {
            let Some(code) = tab.code.as_deref() else {
                continue;
            };
            let tab_id = tab.tree_id.get();
            // A tab still waiting for its files to come back has nothing to
            // say about them yet.
            if !self.editor.restored.contains(&tab_id) {
                continue;
            }
            // Only files on the window's own machine: an SFTP buffer's host
            // is a connection that will not exist next launch. And only names
            // that are UTF-8: the record is one JSON document, and one that
            // is not would leave every tab's files unwritten.
            let group = |ids: &[BufferId], front: usize| -> (Vec<PathBuf>, usize) {
                let mut files = Vec::new();
                let mut active = 0;
                for (pos, id) in ids.iter().enumerate() {
                    let Some(f) = self.buffer(*id) else { continue };
                    if f.untitled.is_some()
                        || f.host.id() != spawn_host
                        || f.path.to_str().is_none()
                    {
                        continue;
                    }
                    if pos == front {
                        active = files.len();
                    }
                    files.push(f.path.clone());
                }
                (files, active)
            };
            let sides = code.sides();
            let (files, active) = group(&sides[0].files, sides[0].active);
            let split = sides.get(1).and_then(|right| {
                let (files, active) = group(&right.files, right.active);
                (!files.is_empty()).then_some(editor_session::SplitEditor {
                    files,
                    active,
                    focused: right.focused,
                })
            });
            let state = TabEditor {
                files,
                active,
                visible: code.visible,
                split,
            };
            if self.editor.recorded.get(&tab_id) != Some(&state) {
                changed.push((tab_id, state));
            }
        }
        for (tab_id, state) in changed {
            self.editor.recorded.insert(tab_id, state.clone());
            editor_session::put(cx, tab_id, state);
        }
    }

    /// A tab is being closed: the files only it showed go with it. Unsaved
    /// ones were asked about before the close got here — except when a shell
    /// exiting took the tab, which cannot ask; those stay, and are handed to
    /// the tab in front.
    pub(crate) fn editor_close_tab_files(&mut self, tab_ix: usize, cx: &mut Context<Self>) {
        let Some(ids) = self
            .tabs
            .get(tab_ix)
            .and_then(|t| t.code.as_deref())
            .map(TabCode::all_files)
        else {
            return;
        };
        for id in ids {
            if self.buffer_tabs(id) == 1 && self.buffer(id).is_some_and(|b| !b.dirty) {
                self.editor_drop_buffer(id, cx);
            }
        }
    }

    /// A tab was closed for good: forget what it had open.
    pub(crate) fn editor_forget_tab(&mut self, tab: TabId, cx: &mut Context<Self>) {
        self.editor.recorded.remove(&tab);
        self.editor.nav.forget_tab(tab);
        editor_session::remove(cx, tab);
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

impl Tty7App {
    pub(crate) fn render_code_overlay(
        &mut self,
        chrome: DocumentChrome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.code_panel_visible() {
            return None;
        }
        // The last file closed with the focus in it: keep the focus in the
        // panel, or gpui reports it lost and it falls back to the terminal.
        let tab = self.tabs.get(self.active).map(|t| t.tree_id.get());
        if tab.is_some() && self.editor.had_focus == tab && self.active_buffer().is_none() {
            self.editor.empty_focus.focus(window, cx);
        }
        self.editor.had_focus = tab.filter(|_| self.editor_panel_has_focus(window, cx));
        self.editor_split_follow_focus(window, cx);
        self.editor_gutter_sync(cx);
        self.editor_nav_tick(cx);
        if let Some(code) = self.tab_code_mut() {
            code.note_front();
        }
        let breadcrumbs = self.render_editor_breadcrumbs(window, cx);
        let body = self.render_editor_body(
            self.tab_code().and_then(TabCode::active_id),
            self.tab_code().map_or(0, TabCode::focused_slot),
            cx,
        );
        let conflict_banner = self
            .active_buffer()
            .and_then(|f| f.conflict.map(|c| (f.id(), c)))
            .map(|(id, c)| self.render_editor_conflict_banner(id, c, cx));
        let bar = self.render_editor_bar(cx);
        let lsp_question = self.render_lsp_question(cx);

        let header = chrome
            .renders_own_header()
            .then(|| self.render_editor_header(chrome, window, cx));
        let editor_col = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .children(header)
            .when_some(conflict_banner, |this, b| this.child(b))
            .children(lsp_question)
            .children(bar)
            .child(self.render_editor_groups(breadcrumbs, body, window, cx))
            .children(self.render_editor_problems(window, cx));

        // The panel's own paint is the same either way; only the box is not.
        // Filling the workspace means stopping the window's translucency and
        // repainting the theme image the root's copy now sits under; docking
        // means sitting in the same plane as the right panel, which the column
        // wrapper has already painted.
        let shell = v_flex().id("code-panel");
        let shell = match chrome {
            DocumentChrome::Fill => shell
                .absolute()
                .inset_0()
                .occlude()
                // Opaque on purpose: this overlay covers the whole workspace
                // (everything but the detail panel) and an open file must never
                // let the window translucency / backdrop material show through
                // it. The preset's gradient fill is preserved, just with
                // alpha 1 — the same paint the settings overlay uses. The
                // theme background image is repainted on top of it, since the
                // root's copy now sits below this fill.
                .bg(crate::ui::theme::overlay_background(cx))
                .children(crate::ui::app::overlay_surface_layers(cx)),
            DocumentChrome::Dock | DocumentChrome::DockHoisted => shell.size_full().min_w_0(),
        };
        let shell = self.editor_nav_actions(shell, cx);
        let shell = self.editor_split_command_sync(shell, cx);
        Some(
            shell
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key != "escape" {
                        return;
                    }
                    if this.editor_gutter_close_peek(cx) {
                        cx.stop_propagation();
                        return;
                    }
                    // Escape in the go-to-line or Save As box dismisses the
                    // box, not the whole editor.
                    if this.editor.bar.is_some() {
                        this.editor_close_bar(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    this.toggle_code_panel(window, cx);
                }))
                .child(h_flex().flex_1().min_h_0().w_full().child(editor_col))
                .child(self.render_code_status_bar(window, cx))
                .into_any_element(),
        )
    }

    /// One group's text: the file `id`, rendered or as source, or the empty
    /// panel. `slot` tells the two groups' elements apart.
    pub(crate) fn render_editor_body(
        &self,
        id: Option<BufferId>,
        slot: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match id.and_then(|id| self.buffer(id)) {
            None => self.render_editor_empty(cx).into_any_element(),
            Some(OpenFile {
                preview: true,
                preview_doc: Some(doc),
                preview_scroll,
                input,
                ..
            }) => preview::MarkdownPreview {
                doc: doc.clone(),
                scroll: preview_scroll.clone(),
                as_list: input.read(cx).text().len() > preview::LIST_FROM,
                slot,
            }
            .into_any_element(),
            Some(f) => {
                let input = f.input.clone();
                let id = f.id();
                let app = cx.entity().downgrade();
                div()
                    .id(("editor-body", slot))
                    .size_full()
                    .child(
                        Input::new(&input)
                            .appearance(false)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(cx.theme().mono_font_size)
                            .size_full(),
                    )
                    .children(self.render_editor_gutter_peek(id, cx))
                    .context_menu(move |menu, _window, cx| {
                        Self::editor_body_menu(menu, &app, id, cx)
                    })
                    .into_any_element()
            }
        }
    }

    /// The editor header alone, for the strip above a docked column.
    pub(crate) fn render_editor_header_only(
        &self,
        chrome: DocumentChrome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        self.render_editor_header(chrome, window, cx)
            .into_any_element()
    }

    fn render_editor_header(
        &self,
        chrome: DocumentChrome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        // `TITLE_BAR_LEAD` is the room macOS's traffic lights need. Only a
        // header that starts at the left edge of the window has them to clear,
        // and a docked column never does.
        let lead = if self.left_panel_open(cx) || chrome.is_dock() {
            crate::ui::app::CONTENT_INSET
        } else {
            crate::ui::app::TITLE_BAR_LEAD
        };
        let row = h_flex().id("editor-header");
        let row = if chrome.header_is_title_strip() {
            crate::ui::app::title_bar_drag(row, "editor-header", window, cx)
        } else {
            row
        };
        // v6 chrome: no rule under the bar — the header, the breadcrumbs and
        // the text are one plane — and only as many file cells as the column
        // has room for, the rest behind a `+N` list (see `strip`).
        let (tile, glyph) = (
            crate::ui::tab_strip::RAIL_TILE,
            crate::ui::tab_strip::RAIL_TILE_GLYPH,
        );
        let cap = self.editor_strip_cap(chrome, cx);
        let (shown, hidden) = self
            .tab_code()
            .map(|c| c.strip_split(cap))
            .unwrap_or_default();
        let active_id = self.tab_code().and_then(TabCode::active_id);
        let files: Vec<(usize, SharedString, String, bool, bool)> = shown
            .into_iter()
            .filter_map(|(pos, id)| {
                let f = self.buffer(id)?;
                let tip = if f.untitled.is_some() {
                    f.label().to_string()
                } else {
                    f.path.display().to_string()
                };
                Some((pos, f.label(), tip, Some(id) == active_id, f.dirty))
            })
            .collect();
        let strip = if files.is_empty() {
            div()
                .min_w_0()
                .px(px(8.))
                .text_ellipsis()
                .text_size(gpui::rems(strip::CELL_TEXT))
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(t(L10nKey::EditorNoFileOpen)))
                .into_any_element()
        } else {
            h_flex()
                .id("editor-file-tabs")
                .min_w_0()
                .gap(px(2.))
                .overflow_hidden()
                .children(files.into_iter().map(|(pos, name, tip, active, dirty)| {
                    self.render_file_tab(pos, name, tip, active, dirty, cx)
                }))
                .into_any_element()
        };
        let back = self.render_document_terminal_button(chrome, window, cx);
        row.flex_none()
            // The border is spent on the box, not on the paint: this header
            // shows no rule, but its tiles sit in the band the traffic lights
            // hang over and have to keep the title bar's line.
            .title_strip_row(px(TITLE_BAR_BORDER), cx.theme().transparent)
            .gap(px(2.))
            // The whole reserve, not the reserve less the first control's own
            // inset. The filled editor leads with the back pill, whose 8pt of
            // inner padding is *inside* its hover box — carving it out of here
            // starts that box 8pt early and consumes part of the gap reserved
            // after the traffic lights, even when the lead follows their inset.
            // Docked, the row leads with the file tabs instead, and the same
            // subtraction put their first
            // glyph at 4pt rather than the `CONTENT_INSET` this bar is built on.
            .pl(px(lead))
            // The glyph, not the tile, lands on `CONTENT_INSET`, the column
            // the file name starts on at the other end of the bar.
            .pr(px(crate::ui::app::CONTENT_INSET - (tile - glyph) / 2.))
            .children(back)
            .child(strip)
            .children(self.render_strip_overflow(&hidden, cap, cx))
            .child(
                div().occlude().flex_none().child(
                    crate::ui::tab_strip::chrome_tile_sized(
                        Button::new("editor-new-file").icon(Icon::new(IconName::Plus)),
                        tile,
                        glyph,
                        false,
                        cx,
                    )
                    .rounded(px(crate::ui::tab_strip::RAIL_TILE_RADIUS))
                    .tooltip(t(L10nKey::EditorNewFile))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.editor_new_file(window, cx);
                    })),
                ),
            )
            // Whatever is left of the bar stays a place to drag the window by.
            .child(div().flex_1().h_full())
            .child(self.document_layout_switch(chrome, cx))
            .child(
                div().occlude().flex_none().ml(px(4.)).child(
                    crate::ui::tab_strip::chrome_tile_sized(
                        Button::new("editor-panel-close").icon(Icon::new(IconName::Close)),
                        tile,
                        glyph,
                        false,
                        cx,
                    )
                    .rounded(px(crate::ui::tab_strip::RAIL_TILE_RADIUS))
                    .tooltip(t(L10nKey::EditorBackToTerminal))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_code_panel(window, cx);
                    })),
                ),
            )
    }

    /// One file in the header's strip: its name, and a slot that shows the
    /// unsaved dot at rest and the close button under the pointer — the dot
    /// says there is something to lose before the × offers to lose it.
    fn render_file_tab(
        &self,
        pos: usize,
        name: SharedString,
        tip: String,
        active: bool,
        dirty: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group: SharedString = format!("editor-file-tab-{pos}").into();
        let slot = 16.;
        let muted = cx.theme().muted_foreground;
        let close = div()
            .id(("editor-file-tab-close", pos))
            .role(gpui::Role::Button)
            .aria_label(format!("{} {name}", t(L10nKey::Close)))
            .flex_none()
            .size(px(slot))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .hover(|s| s.bg(cx.theme().muted))
            .child(Icon::new(IconName::Close).xsmall().text_color(muted))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.editor_close_file(pos, window, cx);
            }));
        // Unsaved is a state, not an alarm: the dot is in caption ink, the
        // same as the `+N` button's, not the warning hue.
        let slot_el = div()
            .flex_none()
            .size(px(slot))
            .flex()
            .items_center()
            .justify_center()
            .when(dirty, |d| {
                d.child(
                    div()
                        .group_hover(group.clone(), |s| s.invisible())
                        .size(px(6.))
                        .rounded_full()
                        .bg(muted),
                )
            });
        div()
            .id(("editor-file-tab", pos))
            .role(gpui::Role::Tab)
            .aria_label(match dirty {
                true => format!("{name}, {}", t(L10nKey::SettingsUnsaved)),
                false => name.to_string(),
            })
            .aria_selected(active)
            .group(group.clone())
            .occlude()
            .flex_none()
            .min_w_0()
            .max_w(px(strip::CELL_MAX_W))
            .h(px(strip::CELL_H))
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(10.))
            .pr(px(6.))
            .rounded(px(strip::CELL_RADIUS))
            .text_size(gpui::rems(strip::CELL_TEXT))
            .map(|d| match active {
                true => d
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(cx.theme().foreground)
                    .bg(cx.theme().sidebar_accent),
                false => d.text_color(muted).hover(|s| {
                    s.bg(gpui::rgb(
                        cx.global::<crate::ui::presets::Surfaces>().sidebar.hover,
                    ))
                }),
            })
            .child(
                div()
                    .min_w_0()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(name),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .size(px(slot))
                    .child(div().absolute().inset_0().child(slot_el))
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .when(!active, |d| d.invisible())
                            .when(dirty, |d| d.invisible())
                            .group_hover(group, |s| s.visible())
                            .child(close),
                    ),
            )
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.editor_activate(pos, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| {
                    this.editor_close_file(pos, window, cx);
                }),
            )
            .context_menu({
                let app = cx.entity().downgrade();
                move |menu, _window, cx| Self::editor_tab_menu(menu, &app, pos, cx)
            })
            .into_any_element()
    }

    fn render_editor_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bar = self.editor.bar.as_ref()?;
        let label = match bar.kind {
            BarKind::GoToLine => t(L10nKey::EditorGoToLine),
            BarKind::SaveAs { .. } => t(L10nKey::EditorSaveAs),
            BarKind::Rename { .. } => t(L10nKey::LspRenameSymbol),
        };
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .items_center()
                .gap_2()
                .px(px(crate::ui::app::CONTENT_INSET))
                .py_1()
                .border_b_1()
                .border_color(cx.theme().sidebar_border)
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .text_color(cx.theme().muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&bar.input).small()),
                )
                .when(matches!(bar.kind, BarKind::SaveAs { .. }), |row| {
                    row.child(
                        Button::new("editor-save-as-here")
                            .debug_selector(|| "editor-save-as-here".into())
                            .small()
                            .label(t(L10nKey::EditorSaveAsHere))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.editor_save_as_here(window, cx);
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_code_status_bar(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        // No path here: the breadcrumbs over the text show where the file is.
        let muted = cx.theme().muted_foreground;
        let active = self.active_buffer();
        let cursor: Option<SharedString> = active.map(|f| {
            let input = f.input.read(cx);
            let pos = input.cursor_position();
            let ln_col = t_fmt(
                L10nKey::EditorLnCol,
                &[
                    ("line", &(pos.line + 1).to_string()),
                    ("column", &(pos.character + 1).to_string()),
                ],
            );
            // Multi-cursor: the position is the primary caret's, the count
            // says there are more.
            match input.selection_count() {
                1 => ln_col.into(),
                n => {
                    let n = n.to_string();
                    format!(
                        "{ln_col} {}",
                        t_fmt(L10nKey::EditorSelections, &[("n", &n)])
                    )
                    .into()
                }
            }
        });
        let wrap: Option<bool> = active.map(|f| f.wrap);
        let is_markdown = active.is_some_and(|f| f.language() == "markdown");
        let preview = active.is_some_and(|f| f.preview);
        let indent: Option<SharedString> = active.map(|f| {
            let key = if f.indent.hard_tabs {
                L10nKey::EditorIndentTabs
            } else {
                L10nKey::EditorIndentSpaces
            };
            t_fmt(key, &[("n", &f.indent.size.to_string())]).into()
        });
        let line_ending: Option<&'static str> = active.map(|f| f.format.line_ending.label());
        let encoding: Option<SharedString> = active.map(|f| f.format.encoding_label().into());
        let language: Option<&'static str> = active.and_then(|f| language_label(f.language()));
        let (lsp_lead, lsp_tail) = match self.render_lsp_status(cx) {
            Some((el, true)) => (Some(el), None),
            Some((el, false)) => (None, Some(el)),
            None => (None, None),
        };

        // Metadata, not a toolbar: caption ink on the plane's own fill, set
        // off by a hairline in the divider tone rather than a control border.
        // The readouts that do something answer the pointer with a soft fill
        // and body ink; the rest are plain text in the same row.
        let fg = cx.theme().foreground;
        let hover = cx.theme().muted;
        let item = |id: &'static str, label: SharedString| {
            div()
                .id(id)
                .flex_none()
                .h(px(20.))
                .px(px(4.))
                .mx(px(-4.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover).text_color(fg))
                .child(label)
        };
        h_flex()
            .flex_none()
            .w_full()
            .h(px(28.))
            .items_center()
            .gap(px(14.))
            .px(px(crate::ui::app::CONTENT_INSET))
            .border_t(crate::ui::theme::hairline(window))
            .border_color(cx.theme().sidebar_border)
            .text_size(gpui::rems(11.5 / 16.))
            .text_color(muted)
            .whitespace_nowrap()
            .children(lsp_lead)
            .child(div().flex_1())
            // The counts open the Problems list.
            .children(lsp_tail.map(|status| {
                div()
                    .id("status-problems")
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_editor_problems(cx)))
                    .child(status)
            }))
            .when(is_markdown, |this| {
                let label = if preview {
                    t(L10nKey::EditorEdit)
                } else {
                    t(L10nKey::EditorPreview)
                };
                this.child(
                    item("status-md-preview", label.into())
                        .on_click(cx.listener(|this, _, _w, cx| this.toggle_document_preview(cx))),
                )
            })
            .when_some(wrap, |this, wrap| {
                let label = if wrap {
                    t(L10nKey::EditorWrapOn)
                } else {
                    t(L10nKey::EditorWrapOff)
                };
                this.child(item("status-wrap", label.into()).on_click(
                    cx.listener(|this, _, window, cx| this.toggle_document_wrap(window, cx)),
                ))
            })
            // Tabular figures, so the position does not jitter sideways as
            // the caret walks from line 9 to line 10. A click asks for a line
            // to go to.
            .when_some(cursor, |this, t| {
                this.child(
                    item("status-cursor", t)
                        .font_features(crate::ui::theme::tabular_figures())
                        .on_click(
                            cx.listener(|this, _, window, cx| this.editor_go_to_line(window, cx)),
                        ),
                )
            })
            .when_some(indent, |this, t| this.child(div().flex_none().child(t)))
            .when_some(encoding, |this, t| this.child(div().flex_none().child(t)))
            .when_some(line_ending, |this, eol| {
                this.child(
                    item("status-eol", eol.into())
                        .on_click(cx.listener(|this, _, _w, cx| this.toggle_line_ending(cx))),
                )
            })
            .when_some(language, |this, l| this.child(div().flex_none().child(l)))
    }

    fn render_editor_empty(&self, cx: &Context<Self>) -> gpui::Div {
        v_flex()
            .track_focus(&self.editor.empty_focus)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| this.editor.empty_focus.focus(window, cx)),
            )
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Icon::new(IconName::File)
                    .large()
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(crate::ui::i18n::t(
                        crate::ui::i18n::L10nKey::OpenFileFromTree,
                    )),
            )
    }

    fn render_editor_conflict_banner(
        &self,
        id: BufferId,
        conflict: DiskConflict,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use crate::ui::dialog::{self, Tone};
        let theme = cx.theme();
        let rungs = cx.global::<crate::ui::presets::Surfaces>().window;
        // The floating notices' grammar, laid flat: a neutral strip over a
        // hairline, and the state carried by one amber dot. A strip tinted
        // amber end to end, with a white outlined button from the component
        // library beside a bare-text one, was three visual languages in one
        // 32px row.
        //
        // The filled answer is always the safe one: Keep mine / Save hold on
        // to the unsaved edits, Reload / Close can throw them away, so those
        // are offered, not pressed on the reader.
        let row = h_flex()
            .flex_none()
            .w_full()
            .items_center()
            .gap(px(8.))
            .pl(px(dialog::INSET))
            .pr(px(6.))
            .h(px(dialog::FOOTER_H))
            .border_b_1()
            .border_color(theme.border)
            .text_size(rems(crate::ui::right_panel::TAB_TEXT))
            .child(
                div()
                    .flex_none()
                    .size(px(6.))
                    .rounded_full()
                    .bg(theme.warning),
            );
        let message = |key| div().flex_1().min_w_0().truncate().child(t(key));
        match conflict {
            DiskConflict::Changed(observed) => row
                .child(message(L10nKey::FileChangedOnDisk))
                .child(
                    dialog::button(
                        "editor-conflict-reload",
                        t(L10nKey::Reload),
                        Tone::Secondary,
                        true,
                        rungs,
                        cx,
                        cx.listener(move |this, _, window, cx| {
                            this.editor_reload_from_disk(id, true, window, cx);
                        }),
                    )
                    .debug_selector(|| "editor-conflict-reload".into()),
                )
                .child(
                    dialog::button(
                        "editor-conflict-keep",
                        t(L10nKey::KeepMine),
                        Tone::Primary,
                        true,
                        rungs,
                        cx,
                        cx.listener(move |this, _, _w, cx| {
                            if let Some(f) = this.buffer_mut(id) {
                                // The version seen on disk is now the one a
                                // save is allowed to replace.
                                f.disk_mtime = observed;
                                f.conflict = None;
                                cx.notify();
                            }
                        }),
                    )
                    .debug_selector(|| "editor-conflict-keep".into()),
                )
                .into_any_element(),
            DiskConflict::Deleted => row
                .child(message(L10nKey::EditorFileDeletedOnDisk))
                .child(
                    dialog::button(
                        "editor-deleted-close",
                        t(L10nKey::Close),
                        Tone::Secondary,
                        true,
                        rungs,
                        cx,
                        cx.listener(move |this, _, window, cx| {
                            this.editor_close_deleted(id, window, cx);
                        }),
                    )
                    .debug_selector(|| "editor-deleted-close".into()),
                )
                .child(
                    dialog::button(
                        "editor-deleted-save",
                        t(L10nKey::Save),
                        Tone::Primary,
                        true,
                        rungs,
                        cx,
                        cx.listener(move |this, _, window, cx| {
                            this.editor_save_file(id, false, false, window, cx);
                        }),
                    )
                    .debug_selector(|| "editor-deleted-save".into()),
                )
                .into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp dir as the editor will see paths under it: through the local
    /// host's `canonicalize`, the call `load_file` makes. That resolves
    /// macOS's `/var` → `/private/var` and Windows' 8.3 short names
    /// (`RUNNER~1`), and never answers in Windows' `\\?\` form.
    pub(crate) fn test_real_dir(dir: &Path) -> PathBuf {
        tty7_core::host::local::LocalHost::new()
            .canonicalize(dir)
            .unwrap()
    }

    /// Handing a file the editor cannot read to the desktop is how a click
    /// opens a PNG. It must not be how a click runs a build's output.
    #[cfg(unix)]
    #[test]
    fn a_file_the_desktop_would_run_is_not_handed_to_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("tty7-program-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let image = dir.join("shot.png");
        let program = dir.join("built");
        std::fs::write(&image, b"\x89PNG\0\0").expect("write image");
        std::fs::write(&program, b"\x7fELF\0\0").expect("write program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("mark executable");

        assert!(!is_program(&image), "a picture is only ever shown");
        assert!(is_program(&program), "a binary would be launched");
        assert!(
            !is_program(&dir),
            "a directory is not a program, whatever its mode says"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_map_covers_common_extensions() {
        for (path, lang) in [
            ("a/b/main.rs", "rust"),
            ("x.tsx", "tsx"),
            ("x.jsx", "javascript"),
            ("x.yml", "yaml"),
            ("Makefile", "make"),
            ("CMakeLists.txt", "cmake"),
            (".zshrc", "bash"),
            ("notes.md", "markdown"),
            ("query.SQL", "sql"),
            ("unknown.xyz", "text"),
            ("no_ext", "text"),
        ] {
            assert_eq!(language_for_path(Path::new(path)), lang, "path {path}");
        }
    }

    fn mt(secs: i64, nanos: u32) -> Option<MTime> {
        Some(MTime { secs, nanos })
    }

    #[test]
    fn external_changes_are_told_apart_from_our_own_saves() {
        let ours = mt(100, 0);
        let seen = |m| Observed::Present(m);

        assert_eq!(
            classify_external_change(false, false, ours, seen(ours)),
            ExternalChange::Ignore
        );
        assert_eq!(
            classify_external_change(false, false, ours, seen(mt(101, 0))),
            ExternalChange::Reload
        );
        assert_eq!(
            classify_external_change(false, true, ours, seen(mt(101, 0))),
            ExternalChange::Conflict
        );
        assert_eq!(
            classify_external_change(false, false, mt(100, 0), seen(mt(100, 1))),
            ExternalChange::Reload
        );
        assert_eq!(
            classify_external_change(true, false, ours, seen(mt(101, 0))),
            ExternalChange::Ignore
        );
        assert_eq!(
            classify_external_change(false, false, None, seen(None)),
            ExternalChange::Reload
        );
    }

    #[test]
    fn a_file_that_vanished_is_reported_deleted_whether_or_not_it_was_edited() {
        assert_eq!(
            classify_external_change(false, false, mt(1, 0), Observed::Missing),
            ExternalChange::Deleted
        );
        assert_eq!(
            classify_external_change(false, true, mt(1, 0), Observed::Missing),
            ExternalChange::Deleted
        );
        // Our own save replaces the file by rename, and a watcher can catch
        // the instant between.
        assert_eq!(
            classify_external_change(true, false, mt(1, 0), Observed::Missing),
            ExternalChange::Ignore
        );
    }

    #[test]
    fn the_fingerprint_does_not_depend_on_how_the_text_is_chunked() {
        let text = "fn main() {\n    println!(\"中文\");\n}\n";
        let whole = Fingerprint::of_str(text);
        let (a, b) = text.split_at(13);
        assert_eq!(Fingerprint::of_chunks([a, b].into_iter()), whole);
        assert_ne!(Fingerprint::of_str("fn main() {}\n"), whole);
    }

    #[test]
    fn only_the_span_that_changed_is_replaced() {
        assert_eq!(differing_span("abc", "abc"), None);
        assert_eq!(
            differing_span("hello world", "hello there world"),
            Some((6, 6, 12))
        );
        assert_eq!(differing_span("abc", "abXc"), Some((2, 2, 3)));
        assert_eq!(differing_span("abc", ""), Some((0, 3, 0)));
        assert_eq!(differing_span("", "new"), Some((0, 0, 3)));
        // "aaa" → "aa": the overlap of prefix and suffix must not double-count.
        assert_eq!(differing_span("aaa", "aa"), Some((2, 3, 2)));
    }

    #[test]
    fn a_changed_span_never_splits_a_character() {
        // 中 and 丰 share their first two bytes in UTF-8.
        let (s, oe, ne) = differing_span("x中y", "x丰y").unwrap();
        let (old, new) = ("x中y", "x丰y");
        assert!(old.is_char_boundary(s) && new.is_char_boundary(s));
        assert_eq!(&old[s..oe], "中");
        assert_eq!(&new[s..ne], "丰");
    }

    #[test]
    fn an_agent_is_told_the_lines_a_selection_covers() {
        let text = gpui_component::input::Rope::from("one\ntwo\nthree\n");
        assert_eq!(selected_lines(&text, 0..0), None);
        assert_eq!(selected_lines(&text, 1..2), Some((1, 1)));
        assert_eq!(selected_lines(&text, 2..9), Some((1, 3)));
        // Whole lines picked by dragging to the start of the next one.
        assert_eq!(selected_lines(&text, 4..14), Some((2, 3)));
        assert_eq!(selected_lines(&text, 0..4), Some((1, 1)));
    }

    #[test]
    fn go_to_line_reads_the_forms_people_type() {
        assert_eq!(parse_line_target("120"), Some((120, 1)));
        assert_eq!(parse_line_target(" 120:4 "), Some((120, 4)));
        assert_eq!(parse_line_target(":7"), Some((7, 1)));
        assert_eq!(parse_line_target("7,3"), Some((7, 3)));
        assert_eq!(parse_line_target("7:"), Some((7, 1)));
        assert_eq!(parse_line_target("0"), None);
        assert_eq!(parse_line_target("abc"), None);
        assert_eq!(parse_line_target(""), None);
    }

    #[test]
    fn a_strip_opens_new_files_beside_the_current_one_and_closes_toward_the_right() {
        let ids: Vec<BufferId> = (1..=4u64).map(gpui::EntityId::from).collect();
        let mut code = TabCode::new();
        code.show(ids[0]);
        code.show(ids[1]);
        assert_eq!(code.files, vec![ids[0], ids[1]]);
        code.active = 0;
        code.show(ids[2]);
        assert_eq!(
            code.files,
            vec![ids[0], ids[2], ids[1]],
            "opened right of the active one"
        );
        assert_eq!(code.active, 1);

        // Showing one already open only brings it forward.
        code.show(ids[1]);
        assert_eq!(code.files.len(), 3);
        assert_eq!(code.active, 2);

        // Closing the active file brings its right-hand neighbour forward,
        // or the left one at the end of the strip.
        code.active = 1;
        assert!(code.forget(ids[2]));
        assert_eq!(code.files, vec![ids[0], ids[1]]);
        assert_eq!(code.active, 1);
        assert!(code.forget(ids[1]));
        assert_eq!(code.active, 0);
        // Closing one left of the active file keeps the same file in front.
        code.show(ids[3]);
        assert_eq!(code.files, vec![ids[0], ids[3]]);
        assert!(code.forget(ids[0]));
        assert_eq!(code.active_id(), Some(ids[3]));
        assert!(!code.forget(ids[0]));
    }

    #[test]
    fn files_arriving_in_the_background_keep_their_order_and_the_front_file() {
        let ids: Vec<BufferId> = (1..=4u64).map(gpui::EntityId::from).collect();
        let mut code = TabCode::new();
        code.show(ids[0]);
        // A restore lists files in the order they were recorded; showing each
        // beside the active one would have reversed them.
        code.adopt(&ids[1..]);
        assert_eq!(code.files, ids);
        assert_eq!(code.active_id(), Some(ids[0]));
        code.adopt(&ids[2..3]);
        assert_eq!(
            code.files.len(),
            4,
            "a file already listed is not listed twice"
        );
    }
}

#[cfg(test)]
mod save_bar_gpui_tests {
    use gpui::{Entity, TestAppContext, VisualTestContext};

    use super::nav::gpui_tests::open_rs;
    use super::tests::test_real_dir;
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;

    /// Asks for a path to save `id` to, with a close waiting for the save.
    fn ask_for_a_path(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        id: BufferId,
        path: &Path,
    ) {
        app.update_in(vcx, |app, window, cx| {
            let tab = app.tabs[0].tree_id.get();
            app.editor.waiters = vec![SaveWaiter {
                ids: vec![id],
                then: AfterUnsaved::CloseFiles(tab, vec![id]),
            }];
            let bar = BarKind::SaveAs {
                id,
                then_close: false,
            };
            app.editor_open_bar(bar, path.display().to_string(), window, cx);
        });
    }

    /// The path bar goes when something else is brought up in its place, and
    /// nothing has been saved then.
    #[gpui::test]
    fn a_path_bar_left_unanswered_ends_the_close_that_waited_for_it(cx: &mut TestAppContext) {
        type Leave = fn(&mut Tty7App, &mut Window, &mut Context<Tty7App>);
        let ways: [(&str, Leave); 7] = [
            ("the other file", |app, window, cx| {
                app.editor_activate(1, window, cx)
            }),
            ("a file opened", |app, window, cx| {
                let (tab, id) = (app.tabs[0].tree_id.get(), app.editor.buffers[1].id());
                app.editor_show_in_tab(tab, id, true, window, cx)
            }),
            ("another bar", |app, window, cx| {
                app.editor_go_to_line(window, cx)
            }),
            ("a split", |app, window, cx| {
                assert!(app.editor_split(window, cx))
            }),
            ("the other group", |app, window, cx| {
                assert!(app.editor_focus_group(true, window, cx))
            }),
            ("the panel closed", |app, window, cx| {
                app.toggle_code_panel(window, cx)
            }),
            ("an empty panel closed", |app, window, cx| {
                app.active = 1;
                app.tab_code_mut_or_init().unwrap().visible = true;
                app.editor.empty_focus.focus(window, cx);
                assert!(app.editor_close_active_if_focused(window, cx))
            }),
        ];
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        crate::ui::i18n::set_locale("en");
        let id = open_rs(&app, &mut vcx, "/bar/a.rs");
        open_rs(&app, &mut vcx, "/bar/b.rs");
        let mut still_waiting = Vec::new();
        for (way, leave) in ways {
            ask_for_a_path(&app, &mut vcx, id, Path::new("/bar/c.rs"));
            app.update_in(&mut vcx, |app, window, cx| {
                leave(app, window, cx);
                let bar = app.editor.bar.as_ref().map(|b| &b.kind);
                assert!(!matches!(bar, Some(BarKind::SaveAs { .. })), "{way}");
                if !app.editor.waiters.is_empty() {
                    still_waiting.push(way);
                }
            });
        }
        assert_eq!(still_waiting, [""; 0]);
    }

    /// Keeping the file that is already at the path is not a save either.
    /// Replacing it is, and the close goes ahead then.
    #[gpui::test]
    fn keeping_the_file_at_the_path_ends_the_close_that_waited(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let taken = test_real_dir(tmp.path()).join("taken.rs");
        std::fs::write(&taken, "theirs\n").unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open_rs(&app, &mut vcx, "/bar/a.rs");

        for answer in [L10nKey::Cancel, L10nKey::EditorReplace] {
            app.update(&mut vcx, |app, _| app.buffer_mut(id).unwrap().dirty = true);
            ask_for_a_path(&app, &mut vcx, id, &taken);
            app.update_in(&mut vcx, |app, window, cx| {
                app.editor_submit_bar(window, cx)
            });
            wait_until(&mut vcx, "nothing asked about the file there", |vcx| {
                vcx.has_pending_prompt()
            });
            vcx.simulate_prompt_answer(t(answer));
            if answer == L10nKey::Cancel {
                vcx.run_until_parked();
                app.read_with(&vcx, |app, _| {
                    assert!(app.editor.waiters.is_empty());
                    assert!(app.buffer(id).unwrap().dirty);
                });
                assert_eq!(std::fs::read_to_string(&taken).unwrap(), "theirs\n");
            } else {
                wait_until(&mut vcx, "the close never went ahead", |vcx| {
                    app.read_with(vcx, |app, _| app.buffer(id).is_none())
                });
                assert_ne!(std::fs::read_to_string(&taken).unwrap(), "theirs\n");
            }
        }
    }

    fn wait_until(
        vcx: &mut VisualTestContext,
        what: &str,
        done: impl Fn(&mut VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done(vcx) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
            vcx.run_until_parked();
        }
    }
}

/// A close that waits for files to be saved, when they are edited again before
/// the last of them has landed.
#[cfg(test)]
mod edited_while_saving_gpui_tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gpui::TestAppContext;

    use super::nav::gpui_tests::open_rs;
    use super::*;
    use crate::ui::app::quit_gpui_tests::{Win, launch};
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::windows::confirm_and_stop;
    use crate::ui::windows::end_workspace_gpui_tests::{
        has_window, is_open, press, two_windows, window_id, workspace_of,
    };

    fn wait_until(win: &mut Win, what: &str, done: impl Fn(&Tty7App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !win.app.read_with(&win.vcx, |app, _| done(app)) {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
            win.vcx.run_until_parked();
        }
        win.vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_file_edited_while_it_is_saved_ends_the_stop_that_waited(cx: &mut TestAppContext) {
        launch(cx, false);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, "one\n").unwrap();
        let [mut here, mut there] = two_windows(cx, Some(&path));
        let (doomed, window) = (workspace_of(&there), window_id(&mut there));
        let id = there
            .app
            .read_with(&there.vcx, |app, _| app.editor.buffers[0].id());

        // Typed as soon as the write has been handed over, and so before
        // anything can hear that it is done.
        let typed = Rc::new(Cell::new(false));
        there.vcx.update(|window, cx| {
            let typed = typed.clone();
            window
                .observe(&there.app, cx, move |app, window, cx| {
                    let saving = app.read(cx).buffer(id).filter(|f| f.saving);
                    if let Some(input) = saving.map(|f| f.input.clone())
                        && !typed.replace(true)
                    {
                        replace_buffer_text(&input, "typed since\n", window, cx);
                    }
                })
                .detach();
        });
        press(&mut here, doomed, confirm_and_stop);
        cx.simulate_prompt_answer(t(L10nKey::Save));
        cx.run_until_parked();
        assert!(typed.get(), "the save never began");
        wait_until(&mut there, "the save never landed", |app| {
            !app.buffer(id).unwrap().saving
        });
        assert!(std::fs::read_to_string(&path).unwrap().contains("draft"));
        assert!(is_open(cx, doomed), "the text typed since was not saved");

        // An ordinary save, some time later.
        there.app.update_in(&mut there.vcx, |app, window, cx| {
            assert!(app.buffer(id).unwrap().dirty);
            app.editor_save_file(id, false, false, window, cx);
        });
        wait_until(&mut there, "the second save never landed", |app| {
            app.buffer(id).is_none_or(|f| !f.saving)
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "typed since\n");
        assert!(is_open(cx, doomed), "a save stopped the workspace");
        assert!(has_window(cx, window));
        there.app.read_with(&there.vcx, |app, _| {
            assert_eq!(app.tabs.len(), 1, "and its shell is there");
            assert!(!app.buffer(id).unwrap().dirty);
        });
    }

    /// Of two files, one is edited again after its own save, while the other's
    /// is still under way.
    #[gpui::test]
    fn only_a_file_no_save_is_coming_for_ends_the_wait(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        for (saving, untitled, waits) in [
            (false, None, false),
            (true, None, true),
            (false, Some(1), true),
        ] {
            let ids = ["/saving/a.rs", "/saving/b.rs"].map(|path| open_rs(&app, &mut vcx, path));
            app.update_in(&mut vcx, |app, window, cx| {
                let then = AfterUnsaved::CloseFiles(app.tabs[0].tree_id.get(), ids.to_vec());
                app.editor.waiters.push(SaveWaiter {
                    ids: ids.to_vec(),
                    then,
                });
                let f = app.buffer_mut(ids[0]).unwrap();
                (f.dirty, f.saving, f.untitled) = (true, saving, untitled);
                app.editor_saves_landed(window, cx);
                assert_eq!(app.editor.waiters.len(), usize::from(waits));

                let f = app.buffer_mut(ids[0]).unwrap();
                (f.dirty, f.saving, f.untitled) = (false, false, None);
                app.editor_saves_landed(window, cx);
                assert!(app.editor.waiters.is_empty());
                assert_eq!(ids.map(|id| app.buffer(id).is_none()), [waits; 2]);
                for id in ids {
                    app.editor_drop_buffer(id, cx);
                }
            });
        }
    }
}

#[cfg(test)]
mod written_outside_gpui_tests {
    use std::time::{Duration, Instant};

    use gpui::TestAppContext;

    use super::*;
    use crate::ui::app::last_drawn_gpui_tests::draw_and_close;
    use crate::ui::app::quit_gpui_tests::{launch, open_window};

    /// The settings window draws the app too. The first change that came just
    /// after it closed used to be the last one an editor heard of.
    #[gpui::test]
    fn a_file_is_still_watched_once_settings_are_shut(cx: &mut TestAppContext) {
        launch(cx, false);
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap().join("notes.txt");
        std::fs::write(&path, "one\n").unwrap();
        let mut win = open_window(cx);
        let app = win.app.clone();
        let until =
            |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&Tty7App, &gpui::App) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !app.read_with(cx, |app, cx| done(app, cx)) {
                    assert!(Instant::now() < deadline, "never: {what}");
                    std::thread::sleep(Duration::from_millis(10));
                    cx.executor().advance_clock(RELOAD_DEBOUNCE);
                    cx.run_until_parked();
                }
            };
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_linked_file(&path, None, None, false, window, cx)
            })
        });
        until(cx, "it is watched", &|app, _| {
            app.editor.watch_host.is_some() && app.editor.watched_files.contains(&path)
        });

        let mut settings = win.open_settings();
        let events = app.read_with(cx, |app, _| app.editor.events_tx.clone());
        events.try_send(vec![path.clone()]).unwrap();
        cx.run_until_parked();
        draw_and_close(&mut settings);
        cx.executor().advance_clock(RELOAD_DEBOUNCE);
        cx.run_until_parked();

        cx.update(|cx| cx.refresh_windows());
        std::fs::write(&path, "two\n").unwrap();
        // The time of a file can be too coarse to tell the two writes apart.
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        let file = std::fs::File::options().append(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
        drop(file);
        let _ = events.try_send(vec![path.clone()]);
        until(cx, "it is read again", &|app, cx| {
            app.editor.buffers[0].input.read(cx).value() == "two\n"
        });
    }

    /// Checking out a branch without the directory and coming back. Which files
    /// are open does not change by that, so nothing asks to watch it again.
    #[cfg(unix)]
    #[gpui::test]
    fn a_file_is_still_watched_once_its_directory_was_made_again(cx: &mut TestAppContext) {
        launch(cx, false);
        let tmp = tempfile::tempdir().unwrap();
        let tmp = std::fs::canonicalize(tmp.path()).unwrap();
        let (dir, aside) = (tmp.join("gen"), tmp.join("aside"));
        let path = dir.join("notes.txt");
        for (dir, text) in [(&dir, "one\n"), (&aside, "two\n")] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("notes.txt"), text).unwrap();
        }
        let mut win = open_window(cx);
        let app = win.app.clone();
        let until =
            |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&Tty7App, &gpui::App) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !app.read_with(cx, |app, cx| done(app, cx)) {
                    assert!(Instant::now() < deadline, "never: {what}");
                    std::thread::sleep(Duration::from_millis(10));
                    cx.executor().advance_clock(RELOAD_DEBOUNCE);
                    cx.run_until_parked();
                }
            };
        win.vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_linked_file(&path, None, None, false, window, cx)
            })
        });
        until(cx, "it is watched", &|app, _| {
            app.editor.watch_host.is_some() && app.editor.watched_files.contains(&path)
        });

        std::fs::remove_dir_all(&dir).unwrap();
        until(cx, "it is known to be gone", &|app, _| {
            app.editor.buffers[0].conflict == Some(DiskConflict::Deleted)
        });
        // Nothing is written in it any more once it is there.
        std::fs::rename(&aside, &dir).unwrap();
        until(cx, "it is read again", &|app, cx| {
            app.editor.buffers[0].input.read(cx).value() == "two\n"
        });

        std::fs::write(&path, "three\n").unwrap();
        let later = std::time::SystemTime::now() + Duration::from_secs(10);
        let file = std::fs::File::options().append(true).open(&path).unwrap();
        file.set_modified(later).unwrap();
        drop(file);
        until(cx, "it is read once more", &|app, cx| {
            app.editor.buffers[0].input.read(cx).value() == "three\n"
        });
    }
}

#[cfg(test)]
mod close_gpui_tests {
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use tty7_core::core::machine::LayoutDelta;

    use super::nav::gpui_tests::open_rs;
    use super::*;
    use crate::core::actions::CloseActiveTab;
    use crate::ui::app::test_window::harness_with_tabs;

    fn panel(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> (bool, usize) {
        app.read_with(vcx, |app, _| {
            let code = app.tab_code().expect("the tab is still there");
            (code.visible, code.files.len())
        })
    }

    /// Runs what is pending and paints a frame: the panel notes whether it
    /// holds the focus as it is drawn.
    fn settle(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        let _ = vcx.update(|window, cx| window.draw(cx));
        vcx.run_until_parked();
    }

    fn terminal_focused(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> bool {
        app.update_in(vcx, |app, window, cx| {
            app.tabs[app.active]
                .pane
                .leaves()
                .iter()
                .any(|l| l.contains_focused(window, cx))
        })
    }

    /// ⌘W, ⌘W on an editor with one file closes the file and then the empty
    /// editor. The second one used to close the terminal: closing the last
    /// file left nothing in the panel to hold the focus, so it fell back to
    /// the terminal pane.
    #[gpui::test]
    fn closing_the_last_file_keeps_close_on_the_editor(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open_rs(&app, &mut vcx, "/close/a.rs");
        settle(&mut vcx);
        assert_eq!(panel(&app, &mut vcx), (true, 1));

        vcx.dispatch_action(CloseActiveTab);
        settle(&mut vcx);
        assert_eq!(panel(&app, &mut vcx), (true, 0), "the file closes first");
        assert!(!terminal_focused(&app, &mut vcx));

        vcx.dispatch_action(CloseActiveTab);
        settle(&mut vcx);
        assert_eq!(panel(&app, &mut vcx), (false, 0), "then the empty editor");
        assert!(
            terminal_focused(&app, &mut vcx),
            "and the terminal has it back"
        );

        let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
        vcx.dispatch_action(CloseActiveTab);
        settle(&mut vcx);
        assert!(
            app.read_with(&vcx, |app, _| app
                .tabs
                .iter()
                .all(|t| t.tree_id.get() != tab)),
            "only now is ⌘W the terminal's"
        );
    }

    /// The first of two tabs has an unsaved file and one pane, and closing that
    /// pane has raised the question about the file. The second tab is then
    /// brought to the front by another client.
    fn asked_about_the_first_tabs_file(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Tty7App>,
        VisualTestContext,
        Vec<crate::daemon::transport::Stream>,
        [TabId; 2],
    ) {
        let (app, mut vcx, streams) = harness_with_tabs(cx, 2);
        crate::ui::i18n::set_locale("en");
        let id = open_rs(&app, &mut vcx, "/close/a.rs");
        settle(&mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.buffer_mut(id).unwrap().dirty = true;
            app.focus_active(window, cx);
        });
        vcx.dispatch_action(CloseActiveTab);
        assert!(vcx.has_pending_prompt());

        let tabs = app.read_with(&vcx, |app, _| [0, 1].map(|i| app.tabs[i].tree_id.get()));
        elsewhere(
            &app,
            &mut vcx,
            LayoutDelta::ActiveTabChanged { tab: tabs[1] },
        );
        (app, vcx, streams, tabs)
    }

    fn elsewhere(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, delta: LayoutDelta) {
        app.update_in(vcx, |app, window, cx| {
            assert!(app.apply_layout_delta(&delta, window, cx));
        });
        vcx.run_until_parked();
    }

    fn discard(vcx: &mut VisualTestContext) {
        vcx.simulate_prompt_answer(t(L10nKey::EditorDiscard));
        vcx.run_until_parked();
    }

    /// The tabs, each with the number of its panes.
    fn layout(app: &Entity<Tty7App>, vcx: &mut VisualTestContext) -> Vec<(TabId, usize)> {
        app.read_with(vcx, |app, _| {
            app.tabs
                .iter()
                .map(|t| (t.tree_id.get(), t.pane.leaves().len()))
                .collect()
        })
    }

    #[gpui::test]
    fn the_answer_about_a_file_closes_the_pane_that_was_to_close(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams, tabs) = asked_about_the_first_tabs_file(cx);
        discard(&mut vcx);
        assert_eq!(layout(&app, &mut vcx), [(tabs[1], 1)]);

        let (app, mut vcx, _streams, tabs) = asked_about_the_first_tabs_file(cx);
        elsewhere(&app, &mut vcx, LayoutDelta::TabClosed { tab: tabs[0] });
        discard(&mut vcx);
        assert_eq!(layout(&app, &mut vcx), [(tabs[1], 1)], "gone by itself");
    }

    /// Another client splits the tab while the question about its file is up,
    /// or the one about the pane that can follow it. The tab stays then, and
    /// only the pane that was to close goes.
    #[gpui::test]
    fn the_answer_about_a_file_leaves_a_pane_opened_since(cx: &mut TestAppContext) {
        use crate::core::config::{Config, ConfirmClose};

        let split = |app: &Entity<Tty7App>, vcx: &mut VisualTestContext| {
            app.update_in(vcx, |app, window, cx| {
                let (new, stream) = crate::terminal::view::quiet_test_pane(3, window, cx);
                let asked = app.tabs[0].pane.first_leaf().unwrap().entity_id();
                assert!(app.tabs[0].pane.split_leaf(
                    asked,
                    gpui::Axis::Horizontal,
                    false,
                    crate::ui::pane::PaneSlot::Ready(new)
                ));
                (asked, stream)
            })
        };
        for (mode, split_late) in [
            (ConfirmClose::Never, false),
            (ConfirmClose::Always, false),
            (ConfirmClose::Always, true),
        ] {
            let (app, mut vcx, _streams, tabs) = asked_about_the_first_tabs_file(cx);
            vcx.update(|_, cx| {
                let mut cfg = cx.global::<Config>().clone();
                cfg.confirm_close = mode;
                cx.set_global(cfg);
            });
            let early = (!split_late).then(|| split(&app, &mut vcx));
            discard(&mut vcx);
            let second = vcx.pending_prompt().map(|(title, _)| title);
            let expected = match (mode, split_late) {
                (ConfirmClose::Never, _) => None,
                (_, false) => Some(t(L10nKey::ClosePaneBusyTitle)),
                (_, true) => Some(t(L10nKey::CloseTabBusyTitle)),
            };
            assert_eq!(second.as_deref(), expected);
            let (asked, _stream) = early.unwrap_or_else(|| split(&app, &mut vcx));
            if second.is_some() {
                vcx.simulate_prompt_answer(t(L10nKey::Close));
                vcx.run_until_parked();
            }

            assert_eq!(layout(&app, &mut vcx), [(tabs[0], 1), (tabs[1], 1)]);
            app.read_with(&vcx, |app, _| {
                assert_ne!(app.tabs[0].pane.first_leaf().unwrap().entity_id(), asked);
            });
        }
    }

    /// The question comes again for a file edited while the first was up.
    #[gpui::test]
    fn a_file_edited_since_is_asked_about_too(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams, tabs) = asked_about_the_first_tabs_file(cx);
        elsewhere(
            &app,
            &mut vcx,
            LayoutDelta::ActiveTabChanged { tab: tabs[0] },
        );
        let id = open_rs(&app, &mut vcx, "/close/b.rs");
        app.update(&mut vcx, |app, _| app.buffer_mut(id).unwrap().dirty = true);

        discard(&mut vcx);
        let (title, _) = vcx.pending_prompt().expect("a second question");
        assert!(title.contains("b.rs"), "{title}");
        assert_eq!(layout(&app, &mut vcx).len(), 2);

        discard(&mut vcx);
        assert_eq!(layout(&app, &mut vcx), [(tabs[1], 1)]);
    }

    /// Either of two tabs with the same unsaved file could go, but not both.
    #[gpui::test]
    fn a_bulk_close_leaves_the_last_tab_with_an_unsaved_file(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);
        let id = open_rs(&app, &mut vcx, "/close/a.rs");
        let tabs = app.update_in(&mut vcx, |app, window, cx| {
            app.buffer_mut(id).unwrap().dirty = true;
            let tabs = [0, 1, 2].map(|i| app.tabs[i].tree_id.get());
            app.editor_show_in_tab(tabs[1], id, true, window, cx);
            app.close_other_tabs(2, window, cx);
            tabs
        });
        assert_eq!(layout(&app, &mut vcx), [(tabs[0], 1), (tabs[2], 1)]);
    }

    /// A quit that waits for a new file to be saved is over when the place
    /// picked for it is taken by another open file. Left waiting, it would go
    /// ahead at some later save.
    #[gpui::test]
    fn a_save_onto_another_open_file_ends_the_close_that_waited_for_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        open_rs(&app, &mut vcx, "/close/a.rs");
        open_rs(&app, &mut vcx, "/close/b.rs");
        settle(&mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            let ids = app.tab_code().unwrap().files.clone();
            let [saved, other] = ids[..] else {
                panic!("two files are open: {ids:?}")
            };
            let tab = app.tabs[0].tree_id.get();
            for ids in [vec![saved], vec![other]] {
                app.editor.waiters.push(SaveWaiter {
                    ids,
                    then: AfterUnsaved::CloseTab(tab),
                });
            }
            app.editor_save_to(saved, "/close/b.rs".into(), false, window, cx);
            let waiting: Vec<_> = app.editor.waiters.iter().map(|w| w.ids.clone()).collect();
            assert_eq!(waiting, [vec![other]]);
        });
    }

    /// A tab switched to keeps its focus in its terminal, even with an empty
    /// editor showing and the focus in the editor of the tab left behind.
    #[gpui::test]
    fn switching_to_an_empty_editor_leaves_the_focus_alone(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);
        crate::ui::i18n::set_locale("en");
        app.update_in(&mut vcx, |app, _, _| {
            app.active = 1;
            app.tab_code_mut_or_init().unwrap().visible = true;
            app.active = 0;
        });
        open_rs(&app, &mut vcx, "/close/a.rs");
        settle(&mut vcx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.active = 1;
            app.focus_active(window, cx);
        });
        settle(&mut vcx);
        assert_eq!(panel(&app, &mut vcx), (true, 0));
        assert!(terminal_focused(&app, &mut vcx));
    }

    /// With the focus in the terminal beside an empty editor, ⌘W is still
    /// the terminal's.
    #[gpui::test]
    fn close_from_the_terminal_is_still_the_terminals(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        app.update_in(&mut vcx, |app, window, cx| {
            app.tab_code_mut_or_init().unwrap().visible = true;
            app.focus_active(window, cx);
        });
        vcx.run_until_parked();
        assert!(terminal_focused(&app, &mut vcx));
        assert!(!app.update_in(&mut vcx, |app, window, cx| {
            app.editor_close_active_if_focused(window, cx)
        }));
        assert_eq!(panel(&app, &mut vcx), (true, 0));
    }
}

/// What a deletion in the file tree does to the files that are open.
#[cfg(test)]
mod deleted_file_gpui_tests {
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

    use super::nav::gpui_tests::open_rs;
    use super::tests::test_real_dir;
    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;

    fn wait_until(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        what: &str,
        done: impl Fn(&Tty7App) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !app.read_with(vcx, |app, _| done(app)) {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
            vcx.run_until_parked();
        }
    }

    fn says_deleted(app: &Tty7App, id: BufferId) -> bool {
        app.buffer(id).unwrap().conflict == Some(DiskConflict::Deleted)
    }

    /// Deletes `path` in the file tree, and waits for one of `files` to say
    /// that it is gone.
    fn delete_in_tree(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        path: &Path,
        is_dir: bool,
        files: &[BufferId],
    ) {
        app.update_in(vcx, |app, window, cx| {
            app.file_tree_delete(path.to_path_buf(), is_dir, window, cx)
        });
        vcx.simulate_prompt_answer(t(L10nKey::Delete));
        wait_until(app, vcx, "no file was said to be gone", |app| {
            files.iter().any(|id| says_deleted(app, *id))
        });
    }

    /// Only what is under the link's own name goes with it, which nothing is
    /// unless it was saved there: a file opened through a link is known by its
    /// real path.
    #[cfg(unix)]
    #[gpui::test]
    fn deleting_a_link_leaves_the_file_it_points_at_alone(cx: &mut TestAppContext) {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = test_real_dir(tmp.path());
        let (real, inside) = (root.join("real.md"), root.join("docs/inside.md"));
        std::fs::create_dir(root.join("docs")).unwrap();
        for file in [&real, &inside] {
            std::fs::write(file, "one\n").unwrap();
        }
        symlink("real.md", root.join("link.md")).unwrap();
        symlink("docs", root.join("linked")).unwrap();
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let mut open = |link: &str, real: &Path| {
            app.update_in(&mut vcx, |app, window, cx| {
                app.open_file_in_editor(&root.join(link), window, cx)
            });
            wait_until(&app, &mut vcx, "the file never opened", |app| {
                app.buffer_at(HostId::LOCAL, real).is_some()
            });
            app.read_with(&vcx, |app, _| app.buffer_at(HostId::LOCAL, real).unwrap())
        };
        let kept = [open("link.md", &real), open("linked/inside.md", &inside)];

        for (link, is_dir, saved_there) in [
            ("link.md", false, "link.md"),
            ("linked", true, "linked/new.md"),
        ] {
            let gone = open_rs(&app, &mut vcx, root.join(saved_there));
            let files = [gone, kept[0], kept[1]];
            delete_in_tree(&app, &mut vcx, &root.join(link), is_dir, &files);
            app.read_with(&vcx, |app, _| {
                assert_eq!(
                    files.map(|id| says_deleted(app, id)),
                    [true, false, false],
                    "{link}"
                )
            });
            assert!(std::fs::symlink_metadata(root.join(link)).is_err());
        }

        // A file deleted by a path that leads through a link is still found.
        symlink("docs", root.join("linked")).unwrap();
        delete_in_tree(
            &app,
            &mut vcx,
            &root.join("linked/inside.md"),
            false,
            &[kept[1]],
        );
        assert!(!inside.exists() && real.exists());
    }

    /// The strip under a deleted file's name has a Close of its own.
    #[gpui::test]
    fn closing_a_deleted_file_asks_about_its_unsaved_edits(cx: &mut TestAppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let path = test_real_dir(tmp.path()).join("notes.md");
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let close = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            let _ = vcx.update(|window, cx| window.draw(cx));
            let button = vcx.debug_bounds("editor-deleted-close").expect("a Close");
            vcx.simulate_click(button.center(), Modifiers::none());
            vcx.run_until_parked();
        };
        let deleted = |vcx: &mut VisualTestContext, dirty: bool| {
            std::fs::write(&path, "one\n").unwrap();
            let id = open_rs(&app, vcx, path.clone());
            app.update(vcx, |app, _| app.buffer_mut(id).unwrap().dirty = dirty);
            delete_in_tree(&app, vcx, &path, false, &[id]);
            id
        };
        let is_open = |vcx: &mut VisualTestContext, id: BufferId| {
            app.read_with(vcx, |app, _| app.buffer(id).is_some())
        };

        let id = deleted(&mut vcx, true);
        for answer in [L10nKey::Cancel, L10nKey::EditorDiscard] {
            close(&mut vcx);
            assert!(vcx.has_pending_prompt(), "the edits went unasked");
            assert!(is_open(&mut vcx, id));
            vcx.simulate_prompt_answer(t(answer));
            vcx.run_until_parked();
            assert_eq!(is_open(&mut vcx, id), answer == L10nKey::Cancel);
        }
        assert!(!path.exists());

        let id = deleted(&mut vcx, true);
        close(&mut vcx);
        vcx.simulate_prompt_answer(t(L10nKey::Save));
        wait_until(&app, &mut vcx, "it was not closed once saved", |app| {
            app.buffer(id).is_none()
        });
        assert!(path.exists(), "and it is back on disk");

        let id = deleted(&mut vcx, false);
        close(&mut vcx);
        assert!(!vcx.has_pending_prompt(), "nothing to lose");
        assert!(!is_open(&mut vcx, id));
    }
}

/// What the editor says and does about a save the machine did not answer.
#[cfg(test)]
mod unanswered_save_gpui_tests {
    use std::time::{Duration, Instant};

    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::ui::app::quit_gpui_tests::{launch, open_window};
    use crate::ui::host_ops::said;
    use crate::ui::mute_host::{MuteHost, Silent};

    /// `notes.txt`, holding "old", open on a machine that leaves the first
    /// write without an answer.
    struct Saving {
        app: Entity<Tty7App>,
        vcx: VisualTestContext,
        path: PathBuf,
        id: BufferId,
        _dir: tempfile::TempDir,
    }

    impl Saving {
        fn new(cx: &mut TestAppContext, silent: Silent) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = std::fs::canonicalize(dir.path()).unwrap().join("notes.txt");
            std::fs::write(&path, "old\n").unwrap();
            let machine = MuteHost::new(HostId::from_connection_key("mute"));
            machine.stay_silent("write", 0, silent);
            let win = open_window(cx);
            let (app, mut vcx) = (win.app.clone(), win.vcx.clone());
            crate::ui::i18n::set_locale("en");
            said::take();

            let tab = app.read_with(&vcx, |app, _| app.tabs[0].tree_id.get());
            let (there, from) = (path.clone(), machine.clone());
            let Ok(Ok(loaded)) = std::thread::spawn(move || load_file(&*from, there)).join() else {
                panic!("the file opens")
            };
            let id = app.update_in(&mut vcx, |app, window, cx| {
                app.editor_install(machine, loaded, tab, true, window, cx)
            });
            Saving {
                app,
                vcx,
                path,
                id,
                _dir: dir,
            }
        }

        fn update(&mut self, act: impl FnOnce(&mut Tty7App, &mut Window, &mut Context<Tty7App>)) {
            self.app.update_in(&mut self.vcx, act);
        }

        fn write(&mut self, text: &str) {
            let id = self.id;
            self.update(|app, window, cx| {
                let input = app.buffer(id).unwrap().input.clone();
                replace_buffer_text(&input, text, window, cx);
                app.editor_note_edit(id, cx);
            });
        }

        /// What was said once the save was over.
        fn told(&mut self) -> String {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut told = said::take();
            while told.is_empty() {
                assert!(Instant::now() < deadline, "nothing was said");
                std::thread::sleep(Duration::from_millis(5));
                self.vcx.run_until_parked();
                told = said::take();
            }
            let [(title, body)] = &told[..] else {
                panic!("{told:?}")
            };
            let unknown = title.starts_with("Not known");
            assert_eq!(body.contains("Your text is still here."), unknown, "{body}");
            title.clone()
        }

        fn assert_a_close_asks(&mut self) {
            let id = self.id;
            assert!(!self.vcx.has_pending_prompt());
            self.update(|app, window, cx| app.editor_close_buffer(id, window, cx));
            assert!(self.vcx.has_pending_prompt(), "closed without a word");
            self.vcx.simulate_prompt_answer(t(L10nKey::Cancel));
            self.vcx.run_until_parked();
        }
    }

    #[gpui::test]
    fn a_save_that_got_no_answer_is_neither_saved_nor_failed(cx: &mut TestAppContext) {
        launch(cx, false);
        for (silent, one_file) in [
            (Silent::Made, true),
            (Silent::NotMade, true),
            (Silent::Made, false),
        ] {
            let mut saving = Saving::new(cx, silent);
            let id = saving.id;
            saving.write("mine\n");
            // A close waits for it.
            saving.update(|app, window, cx| {
                if one_file {
                    app.editor_close_file(0, window, cx);
                } else {
                    let tab = app.tabs[0].tree_id.get();
                    let then = AfterUnsaved::CloseFiles(tab, vec![id]);
                    assert!(app.editor_guard_unsaved(vec![id], then, window, cx));
                }
            });
            saving.vcx.simulate_prompt_answer(t(L10nKey::Save));
            assert_eq!(saving.told(), "Not known whether notes.txt was saved");
            saving.app.read_with(&saving.vcx, |app, cx| {
                let f = app.buffer(id).expect("not closed");
                assert!(f.dirty && !f.saving);
                assert_eq!(f.input.read(cx).text().to_string(), "mine\n");
                assert!(!f.save_then_close && app.editor.waiters.is_empty());
            });
            let held = std::fs::read_to_string(&saving.path).unwrap();
            assert_eq!(held == "mine\n", silent == Silent::Made);
            saving.assert_a_close_asks();
        }
    }

    /// What was on disk before may no longer be, so the text that was is as
    /// unsaved as any other, until a save is answered.
    #[gpui::test]
    fn a_text_put_back_during_a_save_that_got_no_answer_is_unsaved(cx: &mut TestAppContext) {
        launch(cx, false);
        let mut saving = Saving::new(cx, Silent::Made);
        let id = saving.id;
        saving.write("mine\n");
        saving.update(|app, window, cx| app.editor_save_file(id, false, false, window, cx));
        saving.write("old\n");
        assert_eq!(saving.told(), "Not known whether notes.txt was saved");
        assert_eq!(std::fs::read_to_string(&saving.path).unwrap(), "mine\n");
        saving.assert_a_close_asks();
        // Nor does an edit there and back make it anything else.
        saving.write("older\n");
        saving.write("old\n");
        saving.assert_a_close_asks();

        saving.update(|app, window, cx| app.editor_save_file(id, false, true, window, cx));
        let deadline = Instant::now() + Duration::from_secs(20);
        while saving
            .app
            .read_with(&saving.vcx, |app, _| app.buffer(id).unwrap().dirty)
        {
            assert!(Instant::now() < deadline, "never saved");
            std::thread::sleep(Duration::from_millis(5));
            saving.vcx.run_until_parked();
        }
        assert_eq!(std::fs::read_to_string(&saving.path).unwrap(), "old\n");
    }

    #[gpui::test]
    fn a_new_name_that_got_no_answer_leaves_an_unchanged_text_unsaved(cx: &mut TestAppContext) {
        launch(cx, false);
        let mut saving = Saving::new(cx, Silent::NotMade);
        let (id, other) = (saving.id, saving.path.with_file_name("other.txt"));
        let to = other.clone();
        saving.update(|app, window, cx| app.editor_save_to(id, to, false, window, cx));
        assert_eq!(saving.told(), "Not known whether other.txt was saved");
        assert!(!other.exists());
        saving.assert_a_close_asks();
    }

    #[gpui::test]
    fn a_save_that_got_no_answer_goes_by_the_name_it_was_for(cx: &mut TestAppContext) {
        launch(cx, false);
        for (silent, said) in [
            (Silent::Made, "Not known whether notes.txt was saved"),
            (Silent::Refused, "Could not save notes.txt"),
        ] {
            let mut saving = Saving::new(cx, silent);
            let (id, other) = (saving.id, saving.path.with_file_name("other.txt"));
            saving.write("mine\n");
            saving.update(|app, window, cx| {
                app.editor_save_file(id, false, false, window, cx);
                app.editor_save_to(id, other, false, window, cx);
            });
            assert_eq!(saving.told(), said);
        }
    }
}

#[cfg(test)]
mod markdown_preview_gpui_tests {
    use std::time::{Duration, Instant};

    use gpui::{Entity, EntityId, TestAppContext, VisualTestContext};

    use super::*;
    use crate::ui::app::test_window::harness_with_tabs;
    use crate::ui::editor_text::{EditorConfig, TextFormat};

    /// A notes file of the size that froze the window: ~600 KB, a few
    /// thousand long paragraphs under a couple of hundred headings.
    fn long_notes() -> String {
        let para = "这一段是用来撑大文档的正文，内容本身无关紧要。".repeat(8);
        let mut out = String::new();
        for section in 0..200 {
            out.push_str(&format!("## Section {section}\n\n"));
            for item in 0..12 {
                out.push_str(&format!("- item {item}: {para}\n\n"));
            }
        }
        out
    }

    pub(super) fn open_md(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        text: String,
    ) -> BufferId {
        app.update_in(vcx, |app, window, cx| {
            let host = app.active_host(cx).expect("a host");
            let tab = app.tabs[app.active].tree_id.get();
            let indent = crate::ui::editor_text::detect_indent("", "markdown");
            let id = app.editor_new_buffer(
                host,
                PathBuf::from("/notes/TODO.md"),
                None,
                text,
                TextFormat::default(),
                EditorConfig::default(),
                indent,
                None,
                window,
                cx,
            );
            app.editor_show_in_tab(tab, id, true, window, cx);
            id
        })
    }

    fn draw(vcx: &mut VisualTestContext) -> Duration {
        vcx.run_until_parked();
        let start = Instant::now();
        let _ = vcx.update(|window, cx| window.draw(cx));
        start.elapsed()
    }

    fn preview_doc(
        app: &Entity<Tty7App>,
        vcx: &mut VisualTestContext,
        id: BufferId,
    ) -> Option<EntityId> {
        app.read_with(vcx, |app, _| {
            app.buffer(id)
                .and_then(|f| f.preview_doc.as_ref())
                .map(Entity::entity_id)
        })
    }

    /// A long file previewed draws in the time of the screenful it shows.
    /// It used to lay out every block of the document on every frame — a
    /// sixth of a second here, longer with real fonts — and since the window
    /// repaints whenever a terminal prints, opening one froze the app.
    #[gpui::test]
    fn a_long_preview_draws_only_what_is_on_screen(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open_md(&app, &mut vcx, long_notes());
        draw(&mut vcx);
        app.update(&mut vcx, |app, cx| app.toggle_document_preview(cx));
        draw(&mut vcx);
        assert!(preview_doc(&app, &mut vcx, id).is_some());
        // The fastest of a few, so a busy machine does not fail it; the
        // whole-document layout was ~175 ms a frame, the list ~4 ms.
        let fastest = (0..5)
            .map(|_| {
                app.update(&mut vcx, |_, cx| cx.notify());
                draw(&mut vcx)
            })
            .min()
            .unwrap();
        assert!(
            fastest < Duration::from_millis(50),
            "a repaint took {fastest:?}"
        );
    }

    /// The rendered view is made when the file is first previewed, not for
    /// every Markdown file opened, and kept across Preview/Edit so the file
    /// comes back where it was being read.
    #[gpui::test]
    fn the_preview_is_made_once_and_kept(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let id = open_md(&app, &mut vcx, "# Notes\n\nbody\n".into());
        draw(&mut vcx);
        assert_eq!(preview_doc(&app, &mut vcx, id), None, "shown as source");

        app.update(&mut vcx, |app, cx| app.toggle_document_preview(cx));
        draw(&mut vcx);
        let first = preview_doc(&app, &mut vcx, id).expect("made on preview");

        app.update(&mut vcx, |app, cx| app.toggle_document_preview(cx));
        draw(&mut vcx);
        app.update(&mut vcx, |app, cx| app.toggle_document_preview(cx));
        draw(&mut vcx);
        assert_eq!(preview_doc(&app, &mut vcx, id), Some(first));
    }

    /// The rendered view is read-only, but its text can still be picked
    /// out with the mouse and copied — what you are reading is often what
    /// you want to paste somewhere else.
    #[gpui::test]
    fn the_preview_text_can_be_selected(cx: &mut TestAppContext) {
        use gpui_component::WindowExt as _;

        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);
        crate::ui::i18n::set_locale("en");
        let line = "selectable preview body text ".repeat(40);
        let text: String = (0..40).map(|_| format!("{line}\n\n")).collect();
        let id = open_md(&app, &mut vcx, "old contents".into());
        draw(&mut vcx);
        app.update(&mut vcx, |app, cx| app.toggle_document_preview(cx));
        draw(&mut vcx);

        // A disk reload replaces the input without a Change event. Select
        // the new text to check that the cached preview actually followed it.
        app.update_in(&mut vcx, |app, window, cx| {
            app.buffer(id).unwrap().input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
            });
        });
        draw(&mut vcx);

        let size = vcx.update(|window, _| window.viewport_size());
        let from = gpui::point(size.width * 0.3, size.height * 0.4);
        let to = gpui::point(size.width * 0.7, size.height * 0.6);
        vcx.simulate_mouse_down(from, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.simulate_mouse_move(to, gpui::MouseButton::Left, gpui::Modifiers::none());
        vcx.simulate_mouse_up(to, gpui::MouseButton::Left, gpui::Modifiers::none());
        draw(&mut vcx);

        let selected = vcx.update(|window, cx| window.selected_text(cx));
        assert!(
            selected.contains("preview body"),
            "a drag over the preview selected {selected:?}"
        );
    }
}
