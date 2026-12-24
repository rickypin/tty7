//! A server's edit to files that are not open: whether it still fits what they
//! hold, what they would hold after it, and what the user is told when all or
//! some of it was not done.
//!
//! An open file is edited in its buffer, where the text can be compared with
//! the one the server answered for, and undone. A closed one has neither, and
//! an agent may be at work on it, so all of them are looked at before the first
//! is written.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{AnyWindowHandle, App};
use gpui_component::notification::Notification;
use gpui_component::{Root, Rope, WindowExt as _};
use lsp_types::{TextEdit, Uri};
use tty7_core::core::regular_file;
use tty7_core::host::local::LocalHost;

use super::convert::{self, Encoding};
use super::uri_to_path;
use crate::ui::editor_text::{self, LineEnding};
use crate::ui::host_ops::explain_io;
use crate::ui::i18n::{L10nKey, t, t_fmt};

/// How things were when the request went out that an edit is the answer to.
pub(crate) struct Baseline {
    /// What the server took every open document to hold: the text it was last
    /// sent, or what the buffer held if it is not a document of this server.
    pub(crate) texts: HashMap<PathBuf, Rope>,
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
    let (bytes, md) = match regular_file::read_with_metadata(&path, u64::MAX) {
        Ok(read) => read,
        Err(e) => return Err(Refusal::Io(path, e)),
    };
    // An empty file has no text to put an edit in the wrong place of, and may
    // be there only because the server made it for this very edit, as
    // typescript-language-server does to move code to a new file.
    if !bytes.is_empty() && regular_file::may_have_changed_since(&md, asked) {
        return Err(Refusal::Changed(path));
    }
    let Ok(old) = String::from_utf8(bytes) else {
        return Err(Refusal::NotUtf8(path));
    };
    let Some(new) = edited(&old, &edits, encoding, old_name) else {
        return Err(Refusal::Mismatch(path));
    };
    if let Err(e) = regular_file::check_writable(&path) {
        return Err(Refusal::Io(path, e));
    }
    Ok(Planned { path, old, new })
}

/// The content of a file with `edits` made, or `None` if they do not fit it.
pub(super) fn edited(
    file: &str,
    edits: &[TextEdit],
    encoding: Encoding,
    old_name: Option<&str>,
) -> Option<String> {
    let text = file.strip_prefix(BOM).unwrap_or(file);
    let marked = text.len() < file.len();
    let fitting = |bom_columns| {
        convert::locate_edits(text, edits, encoding, bom_columns).filter(|located| {
            old_name.is_none_or(|name| located.iter().all(|(at, _)| is_at_name(text, at, name)))
        })
    };
    let located = if !marked {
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
    let ending = text
        .contains('\n')
        .then(|| editor_text::detect_line_ending(text));

    let mut out = String::with_capacity(file.len());
    out.push_str(&file[..file.len() - text.len()]);
    let mut done = 0;
    for (at, new) in located {
        out.push_str(&text[done..at.start]);
        // One that replaces the whole file can bring the mark along.
        let new = match new.strip_prefix(BOM) {
            Some(rest) if at.start == 0 && marked => rest,
            _ => new,
        };
        out.push_str(&with_line_ending(new, ending));
        done = at.end;
    }
    out.push_str(&text[done..]);
    Some(out)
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

/// Whether what an edit of a rename replaces is the old name.
///
/// It can be more than the name: `field: ` where a field and its value become
/// the same, a comment, or, from pylsp, the whole file. An edit that replaces
/// nothing has to be right at the name, as when `S { x }` becomes
/// `S { new: x }`; a pattern can say `ref mut x` there.
fn is_at_name(text: &str, at: &Range<usize>, name: &str) -> bool {
    if !at.is_empty() {
        return text[at.clone()].contains(name);
    }
    let after = &text[at.start..];
    let after = after.strip_prefix("ref ").unwrap_or(after);
    let after = after.strip_prefix("mut ").unwrap_or(after);
    after.starts_with(name) || text[..at.start].ends_with(name)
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
