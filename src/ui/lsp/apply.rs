//! A server's edit to files that are not open: whether it still fits what they
//! hold, what they would hold after it, and what the user is told when all or
//! some of it was not done.
//!
//! An open file is edited in its buffer, where the text can be compared with
//! the one the server answered for, and undone. A server that was not told that
//! text answered for what is on disk, and the places it names have to be found
//! in the buffer first ([`for_buffer`]). A closed file has neither, and an agent
//! may be at work on it, so all of them are looked at before the first is
//! written.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{AnyWindowHandle, App};
use gpui_component::notification::Notification;
use gpui_component::{Root, Rope, RopeExt as _, WindowExt as _};
use lsp_types::{TextEdit, Uri};
use tty7_core::core::regular_file;
use tty7_core::host::local::LocalHost;

use super::convert::{self, Encoding};
use super::{ServerKey, uri_to_path};
use crate::ui::editor_text::{self, LineEnding};
use crate::ui::host_ops::explain_io;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// How things were when the request went out that an edit is the answer to.
pub(crate) struct Baseline {
    /// What the server took every open document to hold: the text it was last
    /// sent, or what the buffer held if it is not a document of this server.
    pub(crate) texts: HashMap<PathBuf, Rope>,
    /// The server that was asked.
    pub(super) server: Option<ServerKey>,
    /// The versions this server had been told, of its own documents. What it
    /// gives for others says nothing: gopls puts 0 there.
    pub(crate) versions: HashMap<PathBuf, i32>,
    /// When that was: a file that is not open must not have been written since.
    pub(crate) asked: SystemTime,
    /// For a rename, the name that is replaced.
    pub(crate) old_name: Option<String>,
}

impl Baseline {
    /// With nothing to vouch for any file, every edit is refused.
    pub(crate) fn nothing_known() -> Self {
        Self {
            texts: HashMap::new(),
            server: None,
            versions: HashMap::new(),
            asked: SystemTime::UNIX_EPOCH,
            old_name: None,
        }
    }
}

/// What became of an edit.
#[derive(Debug)]
pub(crate) enum Outcome {
    Applied,
    /// Nothing was changed.
    Refused(Refusal),
    /// A write failed after others had gone through.
    Partly {
        changed: Vec<PathBuf>,
        unchanged: Vec<PathBuf>,
        why: Refusal,
    },
}

#[derive(Debug)]
pub(crate) enum Refusal {
    /// Not as it was when the edit was asked for.
    Changed(PathBuf),
    /// The edit names places the file does not have, or that hold something
    /// else than the old name.
    Mismatch(PathBuf),
    /// Open, with a text that is not the one on disk where it matters: the
    /// server went by that one, and where in the buffer it means is not known.
    Unsaved(PathBuf),
    NotUtf8(PathBuf),
    Io(PathBuf, std::io::Error),
    /// Creating, renaming and deleting files is not supported, and tty7 does
    /// not advertise it. The text edits that come with it make no sense alone.
    FileOperation,
    NotAFile(String),
}

/// The most files either list of a notification names; the log has them all.
const LISTED: usize = 8;

impl Refusal {
    fn reason(&self, root: &Path) -> String {
        let about = |key, path: &Path| t_fmt(key, &[("path", &shown(path, root))]);
        match self {
            Self::Changed(path) => about(L10nKey::LspEditFileChanged, path),
            Self::Mismatch(path) => about(L10nKey::LspEditMismatch, path),
            Self::Unsaved(path) => about(L10nKey::LspEditUnsaved, path),
            Self::NotUtf8(path) => about(L10nKey::EditorNotUtf8, path),
            Self::Io(path, e) => format!("{}: {}", shown(path, root), explain_io(e)),
            Self::FileOperation => t(L10nKey::LspEditFileOperation).into(),
            Self::NotAFile(uri) => t_fmt(L10nKey::LspEditNotAFile, &[("uri", uri)]),
        }
    }
}

impl Outcome {
    /// What was not done and why, or `None` if all of it was. Paths are given
    /// from `root`.
    pub(crate) fn failure(&self, root: &Path) -> Option<String> {
        let files = |key, paths: &[PathBuf]| {
            let mut names: Vec<String> = paths
                .iter()
                .take(LISTED)
                .map(|p| shown(p, root).into_owned())
                .collect();
            if let Some(more) = paths.len().checked_sub(LISTED).filter(|n| *n > 0) {
                names.push(format!("+{more}"));
            }
            t_fmt(key, &[("files", &names.join(", "))])
        };
        match self {
            Self::Applied => None,
            Self::Refused(why) => Some(format!(
                "{}\n{}",
                why.reason(root),
                t(L10nKey::LspEditNothingChanged)
            )),
            Self::Partly {
                changed,
                unchanged,
                why,
            } => Some(format!(
                "{}\n{}\n{}",
                why.reason(root),
                files(L10nKey::LspEditChangedFiles, changed),
                files(L10nKey::LspEditUnchangedFiles, unchanged)
            )),
        }
    }

    /// [`Self::failure`] as a notification, titled `refused` if nothing was
    /// changed.
    pub(crate) fn notice(&self, refused: String, root: &Path) -> Option<Notification> {
        let note = Notification::error(self.failure(root)?);
        Some(match self {
            // Which files are left is needed until they have been seen to.
            Self::Partly { .. } => note.title(t(L10nKey::LspEditPartial)).autohide(false),
            _ => note.title(refused),
        })
    }
}

fn shown<'a>(path: &'a Path, root: &Path) -> Cow<'a, str> {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy()
}

/// Shows `note` in `window`, or in another of tty7's if that one is gone.
pub(crate) fn tell(window: Option<AnyWindowHandle>, note: Notification, cx: &mut App) {
    let mut note = Some(note);
    let windows = window.into_iter().chain(cx.active_window());
    for window in windows.chain(cx.windows()).collect::<Vec<_>>() {
        let _ = window.update(cx, |_, window, cx| {
            if window.root::<Root>().flatten().is_some()
                && let Some(note) = note.take()
            {
                window.push_notification(note, cx);
            }
        });
    }
}

/// One file of an edit.
pub(super) struct Target {
    pub(super) path: PathBuf,
    /// The version of the document the edits are for, if the server gave one.
    pub(super) version: Option<i32>,
    pub(super) edits: Vec<TextEdit>,
}

/// The files of an edit, each once, under the path its buffer had if it is one
/// of `open`, and otherwise the real one: a write through a symlink would not
/// go by the same rules as the editor's, which opens the file behind it.
pub(super) fn targets(
    files: Vec<(Uri, Option<i32>, Vec<TextEdit>)>,
    open: &HashSet<PathBuf>,
) -> Result<Vec<Target>, Refusal> {
    let mut out: Vec<Target> = Vec::new();
    for (uri, version, edits) in files {
        if edits.is_empty() {
            continue;
        }
        let Some(mut path) = uri_to_path(&uri) else {
            return Err(Refusal::NotAFile(uri.as_str().into()));
        };
        if !open.contains(&path)
            && let Ok(real) = LocalHost::shared().canonicalize(&path)
        {
            path = real;
        }
        let Some(same) = out.iter_mut().find(|t| t.path == path) else {
            out.push(Target {
                path,
                version,
                edits,
            });
            continue;
        };
        if !same_version(&mut same.version, version) {
            return Err(Refusal::Mismatch(path));
        }
        // A server that knows a file by two names edits it under both.
        if same.edits != edits {
            same.edits.extend(edits);
        }
    }
    Ok(out)
}

/// Whether two lots of edits to one file can be for one text: not if both give
/// a version of it and they differ. `version` is then the one either gave.
pub(super) fn same_version(version: &mut Option<i32>, other: Option<i32>) -> bool {
    *version = version.or(other);
    other.is_none_or(|other| *version == Some(other))
}

/// A closed file whose edit fits it.
#[derive(Debug)]
pub(super) struct Planned {
    pub(super) path: PathBuf,
    pub(super) old: String,
    pub(super) new: String,
}

/// Reads a closed file and works out its new content, writing nothing.
pub(super) fn plan(
    target: Target,
    encoding: Encoding,
    asked: SystemTime,
    old_name: Option<&str>,
) -> Result<Planned, Refusal> {
    let Target { path, edits, .. } = target;
    let old = read_unchanged(&path, asked)?;
    let Some(new) = edited(&old, &edits, encoding, old_name) else {
        return Err(Refusal::Mismatch(path));
    };
    if let Err(e) = regular_file::check_writable(&path) {
        return Err(Refusal::Io(path, e));
    }
    Ok(Planned { path, old, new })
}

/// What is on disk at `path`, if that can be what the server went by.
fn read_unchanged(path: &Path, asked: SystemTime) -> Result<String, Refusal> {
    let (bytes, md) = regular_file::read_with_metadata(path, u64::MAX)
        .map_err(|e| Refusal::Io(path.into(), e))?;
    // An empty file has no text to put an edit in the wrong place of, and may
    // be there only because the server made it for this very edit, as
    // typescript-language-server does to move code to a new file.
    if !bytes.is_empty() && regular_file::may_have_changed_since(&md, asked) {
        return Err(Refusal::Changed(path.into()));
    }
    String::from_utf8(bytes).map_err(|_| Refusal::NotUtf8(path.into()))
}

/// The edits to an open file the server has not been told the text of, moved
/// from where they go in what is on disk to where that is in `buffer`.
///
/// The two hold the same up to the first place where they differ, and from the
/// last on. An edit that is neither clearly before nor clearly after all of the
/// unsaved changes has no place that is known to be the right one. Nor has one
/// in a line that was there twice and is there once now, or three times: which
/// of them it is that went or came does not show.
pub(super) fn for_buffer(
    target: Target,
    buffer: &Rope,
    encoding: Encoding,
    asked: SystemTime,
    old_name: Option<&str>,
) -> Result<Target, Refusal> {
    let Target {
        path,
        version,
        edits,
    } = target;
    let file = read_unchanged(&path, asked)?;
    let Some((text, located)) = locate(&file, &edits, encoding, old_name) else {
        return Err(Refusal::Mismatch(path));
    };
    // Compared as a save would write them. The kind of line break is then no
    // difference, and it is not a column of its line either.
    let disk = Rope::from(text);
    let as_saved = |text: &Rope| editor_text::text_to_save(text.chunks()).collect::<String>();
    let (theirs, ours) = (as_saved(&disk), as_saved(buffer));
    let same = theirs == ours;
    let alike = |(a, b): &(char, char)| a == b;
    let length = |(c, _): (char, char)| c.len_utf8();
    let pairs = theirs.chars().zip(ours.chars());
    let head: usize = pairs.take_while(alike).map(length).sum();
    let pairs = theirs.chars().rev().zip(ours.chars().rev());
    let tail: usize = pairs.take_while(alike).map(length).sum();
    // With both as long as they can be, they can overlap in the shorter text.
    // So the changes can begin anywhere from `first` to `head`, and what is
    // after them anywhere from `rest` to `last`.
    let shorter = theirs.len().min(ours.len());
    let first = head.min(shorter - tail);
    let rest = theirs.len() - tail;
    let last = rest.max(theirs.len() - (shorter - head));

    let (theirs, ours) = (Rope::from(theirs), Rope::from(ours));
    let place = |at: Range<usize>| {
        // What is inserted at the name has its place where the name has.
        let about = old_name.and_then(|name| name_at(text, &at, name));
        let about = about.unwrap_or(at.clone());
        let [start, end, from, to] = [at.start, at.end, about.start, about.end]
            .map(|at| theirs.point_to_offset(disk.offset_to_point(at)));
        // Right next to a change it could have become part of another word.
        let in_buffer = if same || (from < first && to <= first && to < head) {
            [start, end]
        } else if from > rest && from >= last && to > last {
            [start, end].map(|at| ours.len() + at - theirs.len())
        } else {
            return None;
        };
        let [start, end] = in_buffer.map(|at| convert::offset_to_lsp(&ours, at, encoding));
        Some(lsp_types::Range::new(start, end))
    };
    let edits = located.into_iter().map(|(at, new)| {
        Some(TextEdit {
            range: place(at)?,
            new_text: with_line_ending(new, Some(LineEnding::Lf)).into(),
        })
    });
    match edits.collect() {
        Some(edits) => Ok(Target {
            path,
            version,
            edits,
        }),
        None => Err(Refusal::Unsaved(path)),
    }
}

/// The content of a file with `edits` made, or `None` if they do not fit it.
pub(super) fn edited(
    file: &str,
    edits: &[TextEdit],
    encoding: Encoding,
    old_name: Option<&str>,
) -> Option<String> {
    let (text, located) = locate(file, edits, encoding, old_name)?;
    let ending = text
        .contains('\n')
        .then(|| editor_text::detect_line_ending(text));

    let mut out = String::with_capacity(file.len());
    out.push_str(&file[..file.len() - text.len()]);
    let mut done = 0;
    for (at, new) in located {
        out.push_str(&text[done..at.start]);
        out.push_str(&with_line_ending(new, ending));
        done = at.end;
    }
    out.push_str(&text[done..]);
    Some(out)
}

/// The text of a file, without its byte order mark, and where in that each of
/// `edits` goes, or `None` if they do not fit it.
fn locate<'a>(
    file: &'a str,
    edits: &'a [TextEdit],
    encoding: Encoding,
    old_name: Option<&str>,
) -> Option<(&'a str, Vec<(Range<usize>, &'a str)>)> {
    let text = file.strip_prefix(BOM).unwrap_or(file);
    let marked = text.len() < file.len();
    let fitting = |bom_columns| {
        convert::locate_edits(text, edits, encoding, bom_columns).filter(|located| {
            old_name.is_none_or(|name| {
                located
                    .iter()
                    .all(|(at, _)| name_at(text, at, name).is_some())
            })
        })
    };
    let mut located = if !marked {
        fitting(0)?
    } else {
        // Servers differ on whether the byte order mark is a column of the
        // first line. If both ways fit and mean different places, neither is
        // known to be right.
        match (fitting(0), fitting(encoding.units(BOM) as u32)) {
            (Some(a), Some(b)) if a != b => return None,
            (a, b) => a.or(b)?,
        }
    };
    // One that replaces the whole file can bring the mark along.
    for (at, new) in &mut located {
        if at.start == 0 && marked {
            *new = new.strip_prefix(BOM).unwrap_or(new);
        }
    }
    Some((text, located))
}

const BOM: char = '\u{feff}';

/// `new` with the line breaks of the file it goes into, if it has breaks of the
/// other kind only. One with both is left as it is: it replaces lines that had
/// both.
fn with_line_ending(new: &str, ending: Option<LineEnding>) -> Cow<'_, str> {
    let crlf = new.matches("\r\n").count();
    match ending {
        Some(LineEnding::CrLf) if crlf == 0 => new.replace('\n', "\r\n").into(),
        Some(LineEnding::Lf) if crlf == new.matches('\n').count() => {
            new.replace("\r\n", "\n").into()
        }
        _ => new.into(),
    }
}

/// What an edit of a rename is about, if that is the old name: what it replaces,
/// or what it is inserted at.
///
/// It can be more than the name: `field: ` where a field and its value become
/// the same, a comment, or, from pylsp, the whole file. An edit that replaces
/// nothing has to be right at the name, as when `S { x }` becomes
/// `S { new: x }`; a pattern can say `ref mut x` there.
fn name_at(text: &str, at: &Range<usize>, name: &str) -> Option<Range<usize>> {
    if !at.is_empty() {
        return text[at.clone()].contains(name).then(|| at.clone());
    }
    let after = &text[at.start..];
    let after = after.strip_prefix("ref ").unwrap_or(after);
    let after = after.strip_prefix("mut ").unwrap_or(after);
    if after.starts_with(name) {
        return Some(at.start..text.len() - after.len() + name.len());
    }
    let before = text[..at.start].strip_suffix(name)?;
    Some(before.len()..at.start)
}

#[cfg(test)]
mod tests {
    use lsp_types::{Position, Range as LspRange};

    use super::*;

    fn edit(start: (u32, u32), end: (u32, u32), new: &str) -> TextEdit {
        TextEdit {
            range: LspRange::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            new_text: new.into(),
        }
    }

    fn renamed(file: &str, edits: &[TextEdit]) -> Option<String> {
        edited(file, edits, Encoding::Utf16, Some("foo"))
    }

    #[test]
    fn a_rename_fits_only_where_the_old_name_is() {
        let at_name = [edit((1, 3), (1, 6), "bar")];
        assert_eq!(
            renamed("//\nfn foo() {}\n", &at_name).as_deref(),
            Some("//\nfn bar() {}\n")
        );
        for moved in [
            "//\n//\nfn foo() {}\n",
            "//\npub fn foo() {}\n",
            "//\nfn fob() {}\n",
            "//\nfn f\n",
            "//",
            "",
        ] {
            assert_eq!(renamed(moved, &at_name), None, "{moved:?}");
        }
        // One place that does not fit is enough.
        let twice = [edit((0, 0), (0, 3), "bar"), edit((0, 5), (0, 8), "bar")];
        assert_eq!(renamed("foo, foo", &twice).as_deref(), Some("bar, bar"));
        assert_eq!(renamed("foo, fee", &twice), None);
        // Without a name to look for, any text at a place that exists will do.
        assert!(edited("//\nfn fob() {}\n", &at_name, Encoding::Utf16, None).is_some());
        assert!(edited("//\nfn f\n", &at_name, Encoding::Utf16, None).is_none());
    }

    /// What rust-analyzer sends when a field and the value it is given have, or
    /// come to have, one name, and pylsp, which replaces whole files.
    #[test]
    fn a_rename_can_replace_more_than_the_name_or_insert_at_it() {
        let case = |file: &str, edits: &[TextEdit]| renamed(file, edits).unwrap();
        assert_eq!(
            case("S { foo }", &[edit((0, 4), (0, 4), "bar: ")]),
            "S { bar: foo }"
        );
        assert_eq!(
            case("S { foo }", &[edit((0, 7), (0, 7), ": bar")]),
            "S { foo: bar }"
        );
        assert_eq!(
            case("S { ref mut foo }", &[edit((0, 4), (0, 4), "bar: ")]),
            "S { bar: ref mut foo }"
        );
        assert_eq!(
            case("S { foo: bar }", &[edit((0, 4), (0, 9), "")]),
            "S { bar }"
        );
        assert_eq!(
            renamed("S {  foo }", &[edit((0, 4), (0, 4), "bar: ")]),
            None
        );
        // As many lines as there are, though the last has no line break.
        let whole = [edit((0, 0), (2, 0), "import bar\nbar()")];
        assert_eq!(case("import foo\nfoo()", &whole), "import bar\nbar()");
    }

    #[test]
    fn a_file_keeps_its_byte_order_mark_and_line_breaks() {
        let fix = |file: &str, edits: &[TextEdit]| edited(file, edits, Encoding::Utf16, None);
        let import = [edit((0, 0), (0, 0), "use x;\n")];
        assert_eq!(
            fix("\u{feff}a\r\nb\r\n", &import).as_deref(),
            Some("\u{feff}use x;\r\na\r\nb\r\n")
        );
        let from_windows = [edit((0, 0), (0, 0), "use x;\r\n")];
        assert_eq!(
            fix("a\nb\n", &from_windows).as_deref(),
            Some("use x;\na\nb\n")
        );
        // Lines the edit does not touch keep the break they have.
        assert_eq!(
            fix("a\r\nb\n", &import).as_deref(),
            Some("use x;\na\r\nb\n")
        );
        let whole = [edit((0, 0), (3, 0), "\u{feff}A\r\nB\n")];
        assert_eq!(
            fix("\u{feff}a\r\nb\n", &whole).as_deref(),
            Some("\u{feff}A\r\nB\n")
        );
    }

    #[test]
    fn a_byte_order_mark_may_or_may_not_be_a_column() {
        let file = "\u{feff}foo foo\n";
        for column in [4, 5] {
            assert_eq!(
                renamed(file, &[edit((0, column), (0, column + 3), "bar")]).as_deref(),
                Some("\u{feff}foo bar\n"),
                "{column}"
            );
        }
        // With no name to tell, it could be either. Further down it is one.
        let unknown = [edit((0, 4), (0, 5), "")];
        assert_eq!(edited(file, &unknown, Encoding::Utf16, None), None);
        let below = [edit((1, 0), (1, 1), "")];
        assert_eq!(
            edited("\u{feff}a\nbc\n", &below, Encoding::Utf16, None).as_deref(),
            Some("\u{feff}a\nc\n")
        );
    }

    /// What `buffer`, of a file that is `disk`, holds after `edits` by a server
    /// that was not told about it.
    fn in_buffer(disk: &str, buffer: &str, edits: &[TextEdit]) -> Result<String, Refusal> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), disk).unwrap();
        let place = |asked| {
            let target = Target {
                path: file.path().into(),
                version: None,
                edits: edits.to_vec(),
            };
            let buffer = Rope::from(buffer);
            for_buffer(target, &buffer, Encoding::Utf16, asked, Some("foo"))
        };
        assert!(matches!(
            place(SystemTime::UNIX_EPOCH),
            Err(Refusal::Changed(_))
        ));
        let placed = place(SystemTime::now() + std::time::Duration::from_secs(60))?;
        let mut text = buffer.to_string();
        for edit in convert::in_application_order(&placed.edits) {
            let rope = Rope::from(text.as_str());
            let at = [edit.range.start, edit.range.end]
                .map(|at| convert::lsp_to_offset(&rope, at, Encoding::Utf16));
            text.replace_range(at[0]..at[1], &edit.new_text);
        }
        Ok(text)
    }

    #[test]
    fn an_edit_is_made_where_the_unsaved_changes_have_moved_its_place() {
        let foo = |line, column| edit((line, column), (line, column + 3), "bar");
        for (disk, buffer, edits, now) in [
            ("a foo b\n", "a foo b\n", vec![foo(0, 2)], "a bar b\n"),
            // Typed after it, before it in its line, and in lines above.
            ("a foo b\n", "a foo b c\n", vec![foo(0, 2)], "a bar b c\n"),
            (
                "a foo b\n",
                "é🎉 a foo b\n",
                vec![foo(0, 2)],
                "é🎉 a bar b\n",
            ),
            (
                "🎉 foo\n",
                "x\ny\n🎉 foo\n",
                vec![foo(0, 3)],
                "x\ny\n🎉 bar\n",
            ),
            // Taken out above it, and typed between two.
            ("x\ny\na foo\n", "a foo\n", vec![foo(2, 2)], "a bar\n"),
            (
                "a foo\n foo b\n",
                "a foo\nx\n foo b\n",
                vec![foo(1, 1), foo(0, 2)],
                "a bar\nx\n bar b\n",
            ),
            // What is inserted at a name moves with it.
            (
                "S { foo }",
                "x S { foo }",
                vec![edit((0, 4), (0, 4), "bar: ")],
                "x S { bar: foo }",
            ),
            (
                "S { foo }",
                "S { foo } x",
                vec![edit((0, 7), (0, 7), ": bar")],
                "S { foo: bar } x",
            ),
            // The buffer has neither the mark nor the line breaks of the file,
            // but a pasted line can bring its own.
            (
                "\u{feff}x\r\n a foo\r\n",
                "x\ny\r\n a foo\n",
                vec![foo(1, 3)],
                "x\ny\r\n a bar\n",
            ),
            (
                "x\n a foo\ny\n",
                "x\r\n a foo\ny\nz\n",
                vec![foo(1, 3)],
                "x\r\n a bar\ny\nz\n",
            ),
            (
                "\u{feff}foo\r\n",
                "foo\n",
                vec![edit((0, 0), (1, 0), "\u{feff}bar\r\nx\r\n")],
                "bar\nx\n",
            ),
        ] {
            let edited = in_buffer(disk, buffer, &edits);
            assert_eq!(edited.unwrap(), now, "{disk:?} as {buffer:?}");
        }
    }

    #[test]
    fn an_edit_whose_place_in_the_buffer_is_not_known_is_not_made() {
        let foo = |line, column| edit((line, column), (line, column + 3), "bar");
        let insert = |column, text| edit((0, column), (0, column), text);
        for (disk, buffer, edit) in [
            // Changes on both sides, and to the very thing.
            ("a\nb foo c\nd\n", "A\nb foo c\nD\n", foo(1, 2)),
            ("b foo c\n", "b fob c\n", foo(0, 2)),
            ("b foo c\n", "", foo(0, 2)),
            // It is part of another name now.
            ("b foo c\n", "b food c\n", foo(0, 2)),
            ("b foo c\n", "b xfoo c\n", foo(0, 2)),
            // Either of the two could be the one that was there, or is left.
            ("b foo c\n", "b foo c\nb foo c\n", foo(0, 2)),
            ("b foo c\nb foo c\n", "b foo c\n", foo(0, 2)),
            ("b foo c\nb foo c\n", "b foo c\n", foo(1, 2)),
            ("b foo c\nb foo c\nb foo c\n", "b foo c\n", foo(0, 2)),
            ("b foo c\nb foo c\nb foo c\n", "b foo c\n", foo(1, 2)),
            ("b foo c\nb foo c\nb foo c\n", "b foo c\n", foo(2, 2)),
            // What is inserted goes with the name, which is another now.
            ("S { foo }", "S { fob }", insert(4, "bar: ")),
            ("S { foo }", "S { food }", insert(4, "bar: ")),
            ("S { foo }", "S { fob }", insert(7, ": bar")),
            ("S { foo }", "S { xfoo }", insert(7, ": bar")),
            ("S { ref mut foo }", "S { ref mut fob }", insert(4, "bar: ")),
            // The whole file, with what was typed.
            (
                "b foo c\n",
                "b foo c\nmine\n",
                edit((0, 0), (1, 0), "b bar c\n"),
            ),
        ] {
            let edited = in_buffer(disk, buffer, &[edit]);
            assert!(
                matches!(edited, Err(Refusal::Unsaved(_))),
                "{disk:?} as {buffer:?}: {edited:?}"
            );
        }
        let both = [foo(0, 2), foo(1, 2)];
        let edited = in_buffer("b foo c\nb foo c\n", "b foo c\n", &both);
        assert!(matches!(edited, Err(Refusal::Unsaved(_))), "{edited:?}");
        // One that does not fit what is on disk was for another text yet.
        let edited = in_buffer("b fob c\n", "b foo c\n", &[foo(0, 2)]);
        assert!(matches!(edited, Err(Refusal::Mismatch(_))), "{edited:?}");
    }

    /// Between every two short texts, whichever one stretch of the file was
    /// replaced to get from the one to the other: an edit that is given a place
    /// has the same one after each, and one that is clear of them all gets it.
    #[test]
    fn an_edit_has_one_place_whichever_way_the_buffer_came_to_differ() {
        let texts: Vec<String> = (0..=4)
            .flat_map(|len| (0u32..1 << len).map(move |bits| (len, bits)))
            .map(|(len, bits)| {
                let char = |n: u32| if bits >> n & 1 == 0 { 'a' } else { '\n' };
                (0..len).map(char).collect()
            })
            .collect();
        let file = tempfile::NamedTempFile::new().unwrap();
        let asked = SystemTime::now() + std::time::Duration::from_secs(60);
        for (disk, buffer) in texts.iter().flat_map(|a| texts.iter().map(move |b| (a, b))) {
            if std::fs::read_to_string(file.path()).unwrap() != *disk {
                std::fs::write(file.path(), disk).unwrap();
            }
            let (theirs, ours) = (Rope::from(disk.as_str()), Rope::from(buffer.as_str()));
            // How much was kept before the stretch, and from where on after it.
            let ways: Vec<(usize, usize)> = (0..=disk.len())
                .flat_map(|head| (head..=disk.len()).map(move |tail| (head, tail)))
                .filter(|&(head, tail)| {
                    head + disk.len() - tail <= buffer.len()
                        && buffer.starts_with(&disk[..head])
                        && buffer.ends_with(&disk[tail..])
                })
                .collect();
            let least = ways.iter().map(|(head, tail)| tail - head).min().unwrap();
            for (start, end) in (0..=disk.len()).flat_map(|a| (a..=disk.len()).map(move |b| (a, b)))
            {
                let at =
                    [start, end].map(|at| convert::offset_to_lsp(&theirs, at, Encoding::Utf16));
                let target = Target {
                    path: file.path().into(),
                    version: None,
                    edits: vec![TextEdit::new(LspRange::new(at[0], at[1]), String::new())],
                };
                let placed = match for_buffer(target, &ours, Encoding::Utf16, asked, None) {
                    Ok(target) => {
                        let LspRange { start, end } = target.edits[0].range;
                        Some(
                            [start, end]
                                .map(|at| convert::lsp_to_offset(&ours, at, Encoding::Utf16)),
                        )
                    }
                    Err(why) => {
                        assert!(matches!(why, Refusal::Unsaved(_)), "{why:?}");
                        None
                    }
                };

                let mut places = Vec::new();
                let (mut in_it, mut clear) = (false, true);
                for &(head, tail) in &ways {
                    if end <= head {
                        places.push([start, end]);
                    }
                    if start >= tail {
                        places.push([start, end].map(|at| buffer.len() + at - disk.len()));
                    }
                    if tail - head == least {
                        in_it |= end > head && start < tail;
                        clear &= end < head || start > tail;
                    }
                }
                places.dedup();
                let case = format!("{start}..{end} of {disk:?} as {buffer:?}: {placed:?}");
                match placed {
                    _ if disk == buffer => assert_eq!(placed, Some([start, end]), "{case}"),
                    Some(at) => assert!(places == [at] && !in_it, "{case}, not {places:?}"),
                    None => assert!(places.len() != 1 || !clear, "{case}, not {places:?}"),
                }
            }
        }
    }

    #[test]
    fn a_failure_names_the_files_that_were_changed_and_those_that_were_not() {
        crate::ui::i18n::set_locale("en");
        let root = super::super::test_path("/p");
        let file = |name: String| root.join(name);
        let io = || Refusal::Io(file("b.rs".into()), std::io::ErrorKind::StorageFull.into());

        assert_eq!(Outcome::Applied.failure(&root), None);
        assert_eq!(
            Outcome::Refused(io()).failure(&root).unwrap(),
            "b.rs: There is no space left on the disk.\nNothing was changed."
        );
        let partly = Outcome::Partly {
            changed: (0..10).map(|n| file(format!("a{n}.rs"))).collect(),
            unchanged: vec![file("b.rs".into()), super::super::test_path("/q/c.rs")],
            why: io(),
        };
        let elsewhere = super::super::test_path("/q/c.rs");
        assert_eq!(
            partly.failure(&root).unwrap(),
            format!(
                "b.rs: There is no space left on the disk.\n\
                 Changed: a0.rs, a1.rs, a2.rs, a3.rs, a4.rs, a5.rs, a6.rs, a7.rs, +2\n\
                 Not changed: b.rs, {}",
                elsewhere.display()
            )
        );
    }
}
