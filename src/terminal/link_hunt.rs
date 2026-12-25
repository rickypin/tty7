//! Where a clicked relative path is looked for once none of the pane's roots
//! hold it.
//!
//! A pane's directory says where its shell is, not where the program printing
//! into it is working. A coding agent started in one repository routinely
//! works in a sibling one and names files from *that* repository's root, and a
//! build run from a member directory names them from wherever its tool sat.
//! Measured from the pane, those paths miss, and a modifier-click on a path
//! that plainly exists used to end in "nothing by that name".
//!
//! Hovering stays cheap: it only joins the path onto known directories. The
//! hunt here runs off the UI thread and only for a click the roots could not
//! answer, so it can afford to walk. It looks in two places, one after the
//! other:
//!
//! 1. the pane's own tree: the directories above its own up to the repository,
//!    and everything below the two, for a file whose path *ends* in what was
//!    printed;
//! 2. what is around that tree: the directories above it, so
//!    `other-repo/src/x.rs` printed from a workspace one level up resolves, and
//!    each folder beside it, for an agent working next door.
//!
//! What was printed does not say which of several files it means, so a place
//! only answers when it holds exactly one: opening the wrong file reads as
//! opening the right one. The pane's own tree comes first on purpose.
//! `src/main.rs` printed by a tool in a member crate is that crate's, and
//! checkouts of one repository side by side all have one. For the same reason a
//! place that was not searched to its end answers nothing, and the one after it
//! is not asked.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use smol::channel::Receiver;
use tty7_core::host::local::LocalHost;
use tty7_core::host::{Entry, Host, SharedHost};

use super::local_fs;
use super::search::{FileCandidate, LinkRoots, PathStyle};

/// How many directories above the pane's own tree are tried. Enough to reach a
/// workspace of repositories from inside one of them, and short of walking a
/// relative path onto the top of the disk.
const MAX_ANCESTORS: usize = 4;
/// How many folders beside the repository are tried. A folder of a few hundred
/// clones is ordinary; a cap keeps a click from stat-ing thousands of entries
/// in some enormous shared directory.
const MAX_SIBLINGS: usize = 512;
/// How many directories a hunt on this machine lists.
const MAX_DIRS: usize = 20_000;
/// The walk budget for one search on another machine, in directories.
const SUBTREE_MAX_DIRS: usize = 6000;
/// How many same-named files one search on another machine hands back. A common
/// name (`index.html`, `mod.rs`) has many; only those ending in the printed
/// path count, and they are filtered after.
const SUBTREE_HIT_LIMIT: usize = 400;

/// How long a hunt may take. A click that opens something later than this
/// opens it on somebody who is doing something else by then.
#[cfg(not(test))]
pub(super) fn time() -> Duration {
    Duration::from_secs(4)
}

/// Long, for the reason [`local_fs::patience`] is; a test of a disk that does
/// not answer has to see the end of it.
#[cfg(test)]
pub(super) fn time() -> Duration {
    match local_fs::dead::patience_here() {
        Some(patience) => 2 * (patience + local_fs::STUCK_AFTER),
        None => Duration::from_secs(20),
    }
}

/// What the hunt needs from the pane's host. Kept this small so the walk can
/// be tested against a fake without standing up a whole [`Host`].
///
/// An error ends the hunt: nothing it has not seen may be taken for missing.
pub(super) trait HuntFs {
    fn repo_root(&mut self, dir: &Path) -> Result<Option<PathBuf>, Stop>;
    /// `Some(is_dir)` when something exists at `path`, which is under `base`.
    fn kind(&mut self, base: &Path, path: &Path) -> Result<Option<bool>, Stop>;
    /// Names of the visible directories directly inside `dir`, links left out.
    fn child_dirs(&mut self, dir: &Path) -> Result<Vec<String>, Stop>;
    /// Adds to `finds` whatever under `root` ends in the path `hunt` is for.
    /// What the `.gitignore` files from `rules` on down leave out is not
    /// searched.
    fn under(
        &mut self,
        hunt: &LinkHunt,
        root: &Path,
        rules: &Path,
        finds: &mut Finds,
    ) -> Result<(), Stop>;
    /// Whether two paths lead to one file, through a link in one of them.
    fn same(&mut self, a: &Path, b: &Path) -> Result<bool, Stop>;
}

/// Where the hunt found the path, and the directory it turned out to be
/// measured from - worth keeping, since the next path the same program prints
/// is measured from there too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub path: PathBuf,
    pub is_dir: bool,
    pub base: PathBuf,
}

/// What came of a hunt. Only the first is opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Hunted {
    Found(Found),
    /// More than one file could be meant; these are two of them.
    Several(PathBuf, PathBuf),
    Missing,
    /// Time or a limit ran out, or a directory did not answer.
    Unfinished,
}

/// Why a hunt ends before it has looked everywhere.
#[derive(Debug)]
pub(super) enum Stop {
    Several(PathBuf, PathBuf),
    Unfinished,
}

/// The one file found so far.
#[derive(Default)]
pub(super) struct Finds(Option<Found>);

impl Finds {
    /// An error once there is a second.
    fn add(&mut self, found: Option<Found>, fs: &mut dyn HuntFs) -> Result<(), Stop> {
        let Some(found) = found else {
            return Ok(());
        };
        match &self.0 {
            None => self.0 = Some(found),
            Some(one) if one.path == found.path || fs.same(&one.path, &found.path)? => {}
            Some(one) => return Err(Stop::Several(one.path.clone(), found.path)),
        }
        Ok(())
    }
}

/// One click's search for a relative path, prepared on the UI thread and run on
/// a thread of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinkHunt {
    /// The printed path's components, `.` dropped.
    parts: Vec<String>,
    style: PathStyle,
    require_file: bool,
    cwd: PathBuf,
    /// The home directory on the pane's host. Neither it nor anything above it
    /// is searched or tried: that would be all a user has, and on macOS a look
    /// into some of its folders asks them for leave.
    home: Option<PathBuf>,
}

impl LinkHunt {
    /// A hunt for `candidate`, or `None` for a token not worth one.
    ///
    /// Only a relative path with at least one directory in it qualifies. A
    /// rooted path was never measured from anywhere, nor was one that starts at
    /// the top of the pane's drive on Windows; a `..` climbs out of whatever
    /// base it is matched against, and a bare file name found by searching
    /// would be a guess among every file that shares it.
    pub fn new(
        candidate: &FileCandidate,
        roots: &LinkRoots,
        home: Option<PathBuf>,
    ) -> Option<Self> {
        let style = roots.style;
        let cwd = roots.cwd()?.to_path_buf();
        if candidate.is_rooted(style)
            || candidate.path.starts_with(|c| is_sep(style, c))
            || !candidate.looks_like_a_path(style)
        {
            return None;
        }
        let parts: Vec<String> = split(style, &candidate.path)
            .filter(|part| *part != ".")
            .map(str::to_string)
            .collect();
        if parts.len() < 2 || parts.iter().any(|part| part == "..") {
            return None;
        }
        let hunt = Self {
            parts,
            style,
            require_file: candidate.require_file(),
            cwd,
            home,
        };
        (!hunt.is_too_wide(&hunt.cwd)).then_some(hunt)
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The printed path measured from `base`. With `/` between its parts, the
    /// way [`PathStyle::join`] takes one in either dialect.
    pub fn path_from(&self, base: &Path) -> PathBuf {
        self.style.join(base, &self.parts.join("/"))
    }

    fn accepts(&self, is_dir: bool) -> bool {
        !(self.require_file && is_dir)
    }

    /// Whether `dir` is the home directory, holds it, or is the top of a disk.
    fn is_too_wide(&self, dir: &Path) -> bool {
        is_top(self.style, &dir.to_string_lossy())
            || (self.home.as_ref()).is_some_and(|home| is_within(self.style, home, dir))
    }

    /// The directories above `dir`, nearest first, as far as any is tried.
    fn above(&self, dir: &Path) -> impl Iterator<Item = PathBuf> {
        std::iter::successors(parent(self.style, dir), |dir| parent(self.style, dir))
            .take_while(|dir| !self.is_too_wide(dir))
    }

    fn at(&self, base: &Path, fs: &mut dyn HuntFs) -> Result<Option<Found>, Stop> {
        let path = self.path_from(base);
        let kind = fs.kind(base, &path)?;
        Ok(kind.filter(|dir| self.accepts(*dir)).map(|is_dir| Found {
            path,
            is_dir,
            base: base.to_path_buf(),
        }))
    }

    pub fn run(&self, fs: &mut dyn HuntFs) -> Hunted {
        match self.look(fs) {
            Ok(Some(found)) => Hunted::Found(found),
            Ok(None) => Hunted::Missing,
            Err(Stop::Several(one, other)) => Hunted::Several(one, other),
            Err(Stop::Unfinished) => Hunted::Unfinished,
        }
    }

    fn look(&self, fs: &mut dyn HuntFs) -> Result<Option<Found>, Stop> {
        let repo = (fs.repo_root(&self.cwd)?).filter(|root| !self.is_too_wide(root));
        // The pane's roots go by their own rule, the near one wins. They were
        // asked before the click came here, but maybe not about the repository.
        for base in std::iter::once(&self.cwd).chain(&repo) {
            if let Some(found) = self.at(base, fs)? {
                return Ok(Some(found));
            }
        }
        match self.in_own_tree(repo.as_deref(), fs)? {
            Some(found) => Ok(Some(found)),
            None => self.around(repo.as_deref().unwrap_or(&self.cwd), fs),
        }
    }

    fn in_own_tree(&self, repo: Option<&Path>, fs: &mut dyn HuntFs) -> Result<Option<Found>, Stop> {
        let mut finds = Finds::default();
        let Some(repo) = repo.filter(|root| is_within(self.style, &self.cwd, root)) else {
            fs.under(self, &self.cwd, &self.cwd, &mut finds)?;
            return Ok(finds.0);
        };
        for base in self.above(&self.cwd).take_while(|dir| dir != repo) {
            finds.add(self.at(&base, fs)?, fs)?;
        }
        // Its own first: what the repository leaves out is not entered from
        // there, and the pane may be in it.
        if self.cwd != repo {
            fs.under(self, &self.cwd, repo, &mut finds)?;
        }
        fs.under(self, repo, repo, &mut finds)?;
        Ok(finds.0)
    }

    fn around(&self, tree: &Path, fs: &mut dyn HuntFs) -> Result<Option<Found>, Stop> {
        let mut finds = Finds::default();
        let above: Vec<PathBuf> = self.above(tree).take(MAX_ANCESTORS).collect();
        for base in &above {
            finds.add(self.at(base, fs)?, fs)?;
        }
        if let Some(parent) = above.first() {
            let names = fs.child_dirs(parent)?;
            let beside: Vec<PathBuf> = (names.iter())
                .map(|name| self.style.join(parent, name))
                .filter(|dir| dir != tree)
                .collect();
            if beside.len() > MAX_SIBLINGS {
                return Err(Stop::Unfinished);
            }
            for base in &beside {
                finds.add(self.at(base, fs)?, fs)?;
            }
        }
        Ok(finds.0)
    }

    /// The directory `path` is the printed path measured from, when it ends in
    /// every one of the printed path's parts.
    fn base_of(&self, path: &Path) -> Option<PathBuf> {
        let text = path.to_string_lossy();
        let found: Vec<&str> = split(self.style, &text).collect();
        let keep = found.len().checked_sub(self.parts.len())?;
        let tail_matches = found[keep..]
            .iter()
            .zip(&self.parts)
            .all(|(a, b)| same_name(self.style, a, b));
        if !tail_matches || keep == 0 {
            return None;
        }
        // Cut the text itself rather than rebuilding it from parts, so the base
        // keeps the host's own spelling - a drive root, a leading `/`, a UNC
        // share - which a join of the parts would lose.
        let mut cut = text.as_ref();
        for _ in 0..self.parts.len() {
            let trimmed = cut.trim_end_matches(|c| is_sep(self.style, c));
            let at = trimmed.rfind(|c| is_sep(self.style, c))?;
            cut = &trimmed[..at];
        }
        match cut.is_empty() {
            true => Some(PathBuf::from(sep_str(self.style))),
            false => Some(PathBuf::from(cut)),
        }
    }
}

fn is_sep(style: PathStyle, c: char) -> bool {
    c == '/' || (style == PathStyle::Windows && c == '\\')
}

fn sep_str(style: PathStyle) -> &'static str {
    match style {
        PathStyle::Posix => "/",
        PathStyle::Windows => "\\",
    }
}

fn split(style: PathStyle, text: &str) -> impl Iterator<Item = &str> {
    text.split(move |c| is_sep(style, c))
        .filter(|part| !part.is_empty())
}

/// Windows names files without regard to case, so a path printed as
/// `Src/Main.rs` is the file Explorer shows as `src/main.rs`.
fn same_name(style: PathStyle, a: &str, b: &str) -> bool {
    match style {
        PathStyle::Posix => a == b,
        PathStyle::Windows => a.eq_ignore_ascii_case(b),
    }
}

/// The directory holding `dir`, in the host's own dialect - `None` once that
/// would be the top of a drive or of the filesystem, which no printed relative
/// path is ever measured from.
fn parent(style: PathStyle, dir: &Path) -> Option<PathBuf> {
    let text = dir.to_string_lossy();
    let trimmed = text.trim_end_matches(|c| is_sep(style, c));
    let at = trimmed.rfind(|c| is_sep(style, c))?;
    let up = &trimmed[..at];
    (!is_top(style, up)).then(|| PathBuf::from(up))
}

fn is_top(style: PathStyle, dir: &str) -> bool {
    match style {
        PathStyle::Posix => split(style, dir).next().is_none(),
        // `C:` (from `C:\Users`), or a UNC `\\server\share` with nothing below.
        PathStyle::Windows => {
            let shares = if dir.starts_with("\\\\") { 2 } else { 1 };
            split(style, dir).count() <= shares
        }
    }
}

/// Whether `path` is `dir` or below it.
fn is_within(style: PathStyle, path: &Path, dir: &Path) -> bool {
    let (path, dir) = (path.to_string_lossy(), dir.to_string_lossy());
    let mut path = split(style, &path);
    split(style, &dir).all(|part| path.next().is_some_and(|own| same_name(style, own, part)))
}

/// Starts `hunt` on the pane's host. An answer comes by `until`, or is of no
/// use any more; the hunt itself ends soon after that, and when the receiver is
/// dropped, unless the disk or the other machine keeps it.
pub(super) fn start(hunt: LinkHunt, host: SharedHost, until: Instant) -> Receiver<Hunted> {
    let (to, from) = smol::channel::bounded(1);
    let wanted = to.clone();
    let asked = local_fs::ask(&local_fs::HUNTS, to.clone(), move || {
        let over = || Instant::now() >= until || wanted.is_closed();
        hunt.run(&mut HostHuntFs::new(&*host, &over))
    });
    if !asked {
        let _ = to.try_send(Hunted::Unfinished);
    }
    from
}

/// [`HuntFs`] answered by the pane's host.
struct HostHuntFs<'a> {
    host: &'a dyn Host,
    /// This machine, if that is the host. Not the one the app shares: that
    /// keeps the ignore rules of every directory it has listed, and would hold
    /// on to those of the whole repository.
    here: Option<LocalHost>,
    /// Whether to look no further.
    over: &'a dyn Fn() -> bool,
    /// The directories listed on this machine: the pane's own is in its
    /// repository.
    seen: HashSet<PathBuf>,
}

impl<'a> HostHuntFs<'a> {
    fn new(host: &'a dyn Host, over: &'a dyn Fn() -> bool) -> Self {
        Self {
            host,
            here: host.id().is_local().then(LocalHost::default),
            over,
            seen: HashSet::new(),
        }
    }

    /// Asks the host about `path`. `None` is a no: there is no such thing, or
    /// none that this user may see.
    fn ask<T>(
        &self,
        path: &Path,
        question: impl FnOnce(&dyn Host) -> io::Result<T>,
    ) -> Result<Option<T>, Stop> {
        use io::ErrorKind::{InvalidFilename, NotADirectory, NotFound, PermissionDenied};

        if (self.over)() {
            return Err(Stop::Unfinished);
        }
        let _reading = match self.here {
            Some(_) => Some(local_fs::read(path).ok_or(Stop::Unfinished)?),
            None => None,
        };
        match question(self.host) {
            Ok(answer) => Ok(Some(answer)),
            Err(e) => match e.kind() {
                NotFound | NotADirectory | PermissionDenied | InvalidFilename => Ok(None),
                _ => Err(Stop::Unfinished),
            },
        }
    }

    /// What is in `dir`. A link in it to a disk that does not answer must not
    /// make `dir` look like one that does not: Tab would leave it out as well.
    fn list(&self, dir: &Path, rules: Option<&Path>) -> Result<Vec<Entry>, Stop> {
        let entries = self.ask(dir, |host| match &self.here {
            Some(here) => here.read_dir_not_past_links(dir, rules),
            None => host.read_dir(dir, rules),
        })?;
        Ok(entries.unwrap_or_default())
    }

    /// Breadth first, through directories that are not hidden, ignored or a
    /// link to another place. The path itself may go through any of those: it
    /// names the way.
    fn walk(
        &mut self,
        hunt: &LinkHunt,
        root: &Path,
        rules: &Path,
        finds: &mut Finds,
    ) -> Result<(), Stop> {
        let mut queue = VecDeque::from([root.to_path_buf()]);
        while let Some(dir) = queue.pop_front() {
            if self.seen.contains(&dir) {
                continue;
            }
            if self.seen.len() >= MAX_DIRS {
                return Err(Stop::Unfinished);
            }
            self.seen.insert(dir.clone());
            for entry in self.list(&dir, Some(rules))? {
                if !entry.is_dir && !entry.is_symlink {
                    continue;
                }
                if same_name(hunt.style, &entry.name, &hunt.parts[0]) {
                    finds.add(hunt.at(&dir, self)?, self)?;
                }
                if !entry.is_symlink && !entry.ignored && !entry.name.starts_with('.') {
                    queue.push_back(self.host.join(&dir, &entry.name));
                }
            }
        }
        Ok(())
    }

    /// The other machine walks by itself. It does not say whether it went
    /// everywhere, only what it found.
    fn search(&mut self, hunt: &LinkHunt, root: &Path, finds: &mut Finds) -> Result<(), Stop> {
        let Some(name) = hunt.parts.last() else {
            return Ok(());
        };
        let roots = [root.to_path_buf()];
        let hits = self
            .ask(root, |host| {
                host.search(&roots, name, SUBTREE_HIT_LIMIT, SUBTREE_MAX_DIRS, false)
            })?
            .unwrap_or_default();
        let cut = hits.len() >= SUBTREE_HIT_LIMIT;
        for hit in hits {
            if same_name(hunt.style, &hit.name, name)
                && hunt.accepts(hit.is_dir)
                && let Some(base) = hunt.base_of(&hit.path)
            {
                let found = Found {
                    path: hit.path,
                    is_dir: hit.is_dir,
                    base,
                };
                finds.add(Some(found), self)?;
            }
        }
        match cut {
            true => Err(Stop::Unfinished),
            false => Ok(()),
        }
    }
}

impl HuntFs for HostHuntFs<'_> {
    fn repo_root(&mut self, dir: &Path) -> Result<Option<PathBuf>, Stop> {
        Ok(self.ask(dir, |host| host.repo_root(dir))?.flatten())
    }

    fn kind(&mut self, base: &Path, path: &Path) -> Result<Option<bool>, Stop> {
        // The base first and by itself. If that does not answer, no path in it
        // is asked about again; if the path does not, through a link in it, the
        // base is not to blame.
        if self.here.is_some() && self.ask(base, |host| host.stat(base))?.is_none() {
            return Ok(None);
        }
        let meta = self.ask(path, |host| host.stat(path))?;
        Ok(meta.map(|meta| meta.is_dir))
    }

    fn child_dirs(&mut self, dir: &Path) -> Result<Vec<String>, Stop> {
        Ok(self
            .list(dir, None)?
            .into_iter()
            .filter(|e| e.is_dir && !e.is_symlink && !e.name.starts_with('.'))
            .map(|e| e.name)
            .collect())
    }

    fn under(
        &mut self,
        hunt: &LinkHunt,
        root: &Path,
        rules: &Path,
        finds: &mut Finds,
    ) -> Result<(), Stop> {
        match self.here {
            Some(_) => self.walk(hunt, root, rules, finds),
            // The rules it goes by are those from where it starts, so it would
            // enter what the repository leaves out.
            None if root != rules => Ok(()),
            None => self.search(hunt, root, finds),
        }
    }

    fn same(&mut self, a: &Path, b: &Path) -> Result<bool, Stop> {
        let real = |path: &Path| self.ask(path, |host| host.canonicalize(path));
        Ok(match (real(a)?, real(b)?) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A filesystem made of the paths it is given: every prefix of one is a
    /// directory.
    struct FakeFs {
        entries: BTreeMap<String, bool>,
        repo: Option<PathBuf>,
    }

    impl FakeFs {
        fn new(files: &[&str]) -> Self {
            let mut entries = BTreeMap::new();
            for file in files {
                let mut at = 0;
                while let Some(i) = file[at + 1..].find('/') {
                    at += i + 1;
                    entries.insert(file[..at].to_string(), true);
                }
                entries.insert(file.to_string(), false);
            }
            Self {
                entries,
                repo: None,
            }
        }
    }

    impl HuntFs for FakeFs {
        fn repo_root(&mut self, _dir: &Path) -> Result<Option<PathBuf>, Stop> {
            Ok(self.repo.clone())
        }

        fn kind(&mut self, _base: &Path, path: &Path) -> Result<Option<bool>, Stop> {
            Ok(path
                .to_str()
                .and_then(|path| self.entries.get(path).copied()))
        }

        fn child_dirs(&mut self, dir: &Path) -> Result<Vec<String>, Stop> {
            let prefix = format!("{}/", dir.display());
            Ok(self
                .entries
                .iter()
                .filter(|(path, is_dir)| **is_dir && path.starts_with(&prefix))
                .map(|(path, _)| &path[prefix.len()..])
                .filter(|rest| !rest.contains('/'))
                .map(str::to_string)
                .collect())
        }

        fn under(
            &mut self,
            hunt: &LinkHunt,
            root: &Path,
            _rules: &Path,
            finds: &mut Finds,
        ) -> Result<(), Stop> {
            for (path, is_dir) in self.entries.clone() {
                let path = PathBuf::from(path);
                if path.starts_with(root)
                    && hunt.accepts(is_dir)
                    && let Some(base) = hunt.base_of(&path)
                {
                    finds.add(Some(Found { path, is_dir, base }), self)?;
                }
            }
            Ok(())
        }

        fn same(&mut self, _a: &Path, _b: &Path) -> Result<bool, Stop> {
            Ok(false)
        }
    }

    fn candidate(path: &str) -> FileCandidate {
        FileCandidate {
            start: 0,
            end: path.chars().count().saturating_sub(1),
            path: path.to_string(),
            line: None,
            column: None,
        }
    }

    fn roots(cwd: &str) -> LinkRoots {
        LinkRoots {
            dirs: vec![PathBuf::from(cwd)],
            local_home: false,
            style: PathStyle::Posix,
        }
    }

    fn hunt(cwd: &str, repo: Option<&str>, printed: &str, fs: &mut FakeFs) -> Option<Found> {
        match hunted(cwd, repo, printed, fs) {
            Hunted::Found(found) => Some(found),
            _ => None,
        }
    }

    fn hunted(cwd: &str, repo: Option<&str>, printed: &str, fs: &mut FakeFs) -> Hunted {
        fs.repo = repo.map(PathBuf::from);
        LinkHunt::new(&candidate(printed), &roots(cwd), None)
            .expect("worth a hunt")
            .run(fs)
    }

    #[test]
    fn finds_a_path_printed_from_a_sibling_repository() {
        // The reported case: an agent started in job-finder working in the
        // repository next to it, naming files from that repository's root.
        let mut fs = FakeFs::new(&[
            "/r/job-finder/README.md",
            "/r/better-stack/round-2/research/deep-dive.md",
        ]);
        let found = hunt(
            "/r/job-finder",
            None,
            "round-2/research/deep-dive.md",
            &mut fs,
        )
        .expect("found next door");
        assert_eq!(
            found.path,
            PathBuf::from("/r/better-stack/round-2/research/deep-dive.md")
        );
        assert_eq!(found.base, PathBuf::from("/r/better-stack"));
        assert!(!found.is_dir);
    }

    #[test]
    fn finds_a_path_printed_from_the_workspace_above() {
        let mut fs = FakeFs::new(&["/r/better-stack/round-2/test-page/index.html"]);
        let found = hunt(
            "/r/job-finder",
            None,
            "better-stack/round-2/test-page/index.html",
            &mut fs,
        )
        .expect("found above");
        assert_eq!(found.base, PathBuf::from("/r"));
    }

    #[test]
    fn a_subdirectory_of_the_repository_beats_a_neighbour() {
        // `src/main.rs` printed by a tool in a member crate is that crate's,
        // even though the repository next door has one at its root.
        let mut fs = FakeFs::new(&["/r/app/crates/cli/src/main.rs", "/r/other/src/main.rs"]);
        let found = hunt("/r/app", Some("/r/app"), "src/main.rs", &mut fs).expect("found");
        assert_eq!(found.path, PathBuf::from("/r/app/crates/cli/src/main.rs"));
        assert_eq!(found.base, PathBuf::from("/r/app/crates/cli"));
    }

    /// Nothing says which of them was meant, and the wrong one would look like
    /// the right one.
    #[test]
    fn of_several_files_none_is_opened() {
        let two = |one: &str, other: &str| Hunted::Several(one.into(), other.into());
        let mut fs = FakeFs::new(&["/r/app/crates/a/src/main.rs", "/r/app/crates/b/src/main.rs"]);
        assert_eq!(
            hunted("/r/app", Some("/r/app"), "src/main.rs", &mut fs),
            two("/r/app/crates/a/src/main.rs", "/r/app/crates/b/src/main.rs"),
            "two in the pane's own tree"
        );

        let mut fs = FakeFs::new(&["/r/app/README.md", "/r/one/src/a.rs", "/r/two/src/a.rs"]);
        assert_eq!(
            hunted("/r/app", None, "src/a.rs", &mut fs),
            two("/r/one/src/a.rs", "/r/two/src/a.rs"),
            "two next door"
        );

        let mut fs = FakeFs::new(&["/r/app/README.md", "/r/src/a.rs", "/r/one/src/a.rs"]);
        assert_eq!(
            hunted("/r/app", None, "src/a.rs", &mut fs),
            two("/r/src/a.rs", "/r/one/src/a.rs"),
            "one above and one next door"
        );

        let mut fs = FakeFs::new(&["/r/app/docs/src/a.rs", "/r/app/x/src/a.rs"]);
        assert_eq!(
            hunted("/r/app/docs/api", Some("/r/app"), "src/a.rs", &mut fs),
            two("/r/app/docs/src/a.rs", "/r/app/x/src/a.rs"),
            "a directory above the pane's is one of its tree like any other"
        );
    }

    /// Checkouts of one repository side by side all hold the same paths.
    #[test]
    fn the_same_file_next_door_does_not_hide_the_one_in_the_panes_tree() {
        let mut fs = FakeFs::new(&[
            "/wt/fix-a/crates/cli/src/main.rs",
            "/wt/fix-b/crates/cli/src/main.rs",
            "/wt/fix-c/src/main.rs",
        ]);
        let found = hunt("/wt/fix-a", Some("/wt/fix-a"), "src/main.rs", &mut fs).expect("found");
        assert_eq!(
            found.path,
            PathBuf::from("/wt/fix-a/crates/cli/src/main.rs")
        );
    }

    #[test]
    fn a_file_the_panes_roots_hold_after_all_is_the_one() {
        // The repository had not been heard of when the click came.
        let mut fs = FakeFs::new(&["/r/app/src/a.rs", "/r/app/x/src/a.rs", "/r/app/docs/b.md"]);
        let found = hunt("/r/app/docs", Some("/r/app"), "src/a.rs", &mut fs).expect("found");
        assert_eq!(found.path, PathBuf::from("/r/app/src/a.rs"));
    }

    #[test]
    fn a_few_folders_above_are_tried_and_no_more() {
        for (top, found) in [("/r/1", true), ("/r", false)] {
            let mut fs = FakeFs::new(&["/r/1/2/3/4/app/x", &format!("{top}/src/a.rs")]);
            assert_eq!(
                hunt("/r/1/2/3/4/app", None, "src/a.rs", &mut fs).is_some(),
                found,
                "{top}"
            );
        }
    }

    #[test]
    fn home_and_what_is_above_it_are_not_searched() {
        let hunt = |cwd: &str, repo: Option<&str>, fs: &mut FakeFs| {
            fs.repo = repo.map(PathBuf::from);
            LinkHunt::new(
                &candidate("src/a.rs"),
                &roots(cwd),
                Some(PathBuf::from("/home/me")),
            )
            .map(|hunt| hunt.run(fs))
        };
        let mut fs = FakeFs::new(&["/home/me/app/x", "/home/me/other/src/a.rs"]);
        for cwd in ["/home/me", "/home", "/"] {
            assert_eq!(hunt(cwd, None, &mut fs), None, "a pane in {cwd}");
        }
        assert_eq!(
            hunt("/home/me/app", None, &mut fs),
            Some(Hunted::Missing),
            "what is beside a folder in home is home"
        );
        assert_eq!(
            hunt("/home/me/app", Some("/home/me"), &mut fs),
            Some(Hunted::Missing),
            "nor is home when it is a repository"
        );
        let mut fs = FakeFs::new(&["/home/me/work/app/x", "/home/me/work/other/src/a.rs"]);
        assert!(matches!(
            hunt("/home/me/work/app", None, &mut fs),
            Some(Hunted::Found(_))
        ));
        let mut fs = FakeFs::new(&["/home/me/work/app/x", "/home/me/src/a.rs"]);
        assert_eq!(
            hunt("/home/me/work/app", None, &mut fs),
            Some(Hunted::Missing)
        );
    }

    #[test]
    fn a_name_match_must_carry_the_whole_printed_path() {
        let mut fs = FakeFs::new(&["/r/app/docs/notes/deep-dive.md"]);
        assert_eq!(hunt("/r/app", None, "research/deep-dive.md", &mut fs), None);
    }

    #[test]
    fn siblings_are_measured_from_the_repository_not_a_subdirectory() {
        let mut fs = FakeFs::new(&["/r/app/src/lib.rs", "/r/notes/round-2/plan.md"]);
        let found = hunt("/r/app/src", Some("/r/app"), "round-2/plan.md", &mut fs).expect("found");
        assert_eq!(found.path, PathBuf::from("/r/notes/round-2/plan.md"));
    }

    #[test]
    fn a_line_number_will_not_land_on_a_directory() {
        let mut fs = FakeFs::new(&["/r/other/src/main.rs/keep"]);
        let mut printed = candidate("src/main.rs");
        printed.line = Some(3);
        let hunt = LinkHunt::new(&printed, &roots("/r/app"), None).expect("hunt");
        assert_eq!(hunt.run(&mut fs), Hunted::Missing);
    }

    #[test]
    fn tokens_not_worth_a_hunt() {
        let r = roots("/r/app");
        for printed in [
            "/etc/hosts",
            "~/notes/a.md",
            "../x/y.md",
            "README.md",
            "./README.md",
        ] {
            assert_eq!(
                LinkHunt::new(&candidate(printed), &r, None),
                None,
                "{printed}"
            );
        }
        assert!(LinkHunt::new(&candidate("./docs/a.md"), &r, None).is_some());
        let r = LinkRoots {
            style: PathStyle::Windows,
            ..roots(r"C:\r\app")
        };
        for (printed, worth) in [
            (r"\src\a.rs", false),
            ("/src/a.rs", false),
            (r"src\a.rs", true),
        ] {
            let hunt = LinkHunt::new(&candidate(printed), &r, None);
            assert_eq!(hunt.is_some(), worth, "{printed}");
        }
        assert_eq!(
            LinkHunt::new(&candidate("docs/a.md"), &LinkRoots::default(), None),
            None,
            "no directory to measure from"
        );
    }

    #[test]
    fn never_climbs_to_the_top_of_the_disk() {
        assert_eq!(parent(PathStyle::Posix, Path::new("/r")), None);
        assert_eq!(
            parent(PathStyle::Posix, Path::new("/r/app/")),
            Some(PathBuf::from("/r"))
        );
        assert_eq!(parent(PathStyle::Windows, Path::new(r"C:\Users")), None);
        assert_eq!(
            parent(PathStyle::Windows, Path::new(r"C:\Users\Owner\repo")),
            Some(PathBuf::from(r"C:\Users\Owner"))
        );
        assert_eq!(
            parent(PathStyle::Windows, Path::new(r"\\srv\share\proj")),
            None
        );
    }

    #[test]
    fn what_is_within_what_is_judged_by_whole_names() {
        let within =
            |style, path: &str, dir: &str| is_within(style, Path::new(path), Path::new(dir));
        assert!(within(PathStyle::Posix, "/r/app", "/r/app/"));
        assert!(within(PathStyle::Posix, "/r/app/src", "/r/app"));
        assert!(within(PathStyle::Posix, "/r/app", "/"));
        assert!(!within(PathStyle::Posix, "/r/app-two", "/r/app"));
        assert!(!within(PathStyle::Posix, "/r", "/r/app"));
        assert!(!within(PathStyle::Posix, "/R/app", "/r"));
        assert!(within(PathStyle::Windows, r"c:/users/me/x", r"C:\Users\me"));
        for (style, top) in [
            (PathStyle::Posix, "/"),
            (PathStyle::Windows, r"C:\"),
            (PathStyle::Windows, r"\\srv\share"),
        ] {
            assert!(is_top(style, top), "{top}");
        }
        assert!(!is_top(PathStyle::Windows, r"\\srv\share\proj"));
        assert!(!is_top(PathStyle::Posix, "/r"));
    }

    #[test]
    fn windows_tails_match_without_regard_to_case_or_slash() {
        let hunt = LinkHunt {
            parts: vec!["Round-2".into(), "Notes.md".into()],
            style: PathStyle::Windows,
            require_file: false,
            cwd: PathBuf::from(r"C:\r\app"),
            home: None,
        };
        assert_eq!(
            hunt.base_of(Path::new(r"C:\r\better-stack\round-2\notes.md")),
            Some(PathBuf::from(r"C:\r\better-stack"))
        );
        assert_eq!(hunt.base_of(Path::new(r"C:\r\x\round-3\notes.md")), None);
    }
}

/// The hunt over a real directory tree, as [`start`] runs it.
#[cfg(test)]
mod disk_tests {
    use tty7_core::host::HostId;

    use super::*;
    use crate::ui::mute_host::MuteHost;

    /// A directory with a repository `app` in it, gone with the test.
    struct Tree(PathBuf);

    impl Tree {
        fn new(what: &str, files: &[&str]) -> Self {
            let root =
                std::env::temp_dir().join(format!("tty7-hunt-{what}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("app/.git")).unwrap();
            // Temporary directories are links on macOS.
            let root = std::fs::canonicalize(&root).unwrap();
            let tree = Self(LocalHost::new().canonicalize(&root).unwrap());
            for file in files {
                tree.write(file, "");
            }
            tree
        }

        fn at(&self, path: &str) -> PathBuf {
            path.split('/')
                .fold(self.0.clone(), |dir, part| dir.join(part))
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.at(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn hunt(&self, cwd: &str, printed: &str) -> Hunted {
            self.hunt_on(LocalHost::shared(), cwd, printed)
        }

        fn hunt_on(&self, host: SharedHost, cwd: &str, printed: &str) -> Hunted {
            let hunt = self.prepared(cwd, printed);
            let until = Instant::now() + time();
            let from = start(hunt, host, until);
            local_fs::wait(&from, until).expect("an answer in time")
        }

        fn prepared(&self, cwd: &str, printed: &str) -> LinkHunt {
            let candidate = FileCandidate {
                start: 0,
                end: 0,
                path: printed.to_string(),
                line: None,
                column: None,
            };
            let roots = LinkRoots::local(vec![self.at(cwd)]);
            LinkHunt::new(&candidate, &roots, None).expect("worth a hunt")
        }

        fn found(&self, path: &str, base: &str) -> Hunted {
            Hunted::Found(Found {
                path: self.at(path),
                is_dir: false,
                base: self.at(base),
            })
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_panes_tree_is_asked_before_its_neighbours() {
        let tree = Tree::new(
            "order",
            &[
                "app/crates/cli/src/main.rs",
                "app/docs/a.md",
                "other/src/main.rs",
                "other/x/y.md",
            ],
        );
        let own = tree.found("app/crates/cli/src/main.rs", "app/crates/cli");
        assert_eq!(tree.hunt("app", "src/main.rs"), own);
        assert_eq!(tree.hunt("app/docs", "src/main.rs"), own);
        assert_eq!(
            tree.hunt("app", "x/y.md"),
            tree.found("other/x/y.md", "other")
        );
        assert_eq!(
            tree.hunt("app", "other/x/y.md"),
            Hunted::Found(Found {
                path: tree.at("other/x/y.md"),
                is_dir: false,
                base: tree.0.clone(),
            })
        );
        assert_eq!(tree.hunt("app", "x/gone.md"), Hunted::Missing);

        tree.write("app/crates/gui/src/main.rs", "");
        assert!(matches!(
            tree.hunt("app", "src/main.rs"),
            Hunted::Several(..)
        ));
    }

    /// `dist/` and `.github/` are named by what builds them and by what edits
    /// them. Where nobody named one, what is in it is somebody else's copy.
    #[test]
    fn an_ignored_or_hidden_directory_is_entered_only_by_name() {
        let tree = Tree::new(
            "ignored",
            &[
                "app/web/dist/index.html",
                "app/web/src/a.ts",
                "app/web/node_modules/dep/src/a.ts",
                "app/web/node_modules/dep/src/b.ts",
                "app/web/lib/src/b.ts",
                "app/web/node_modules/dep/src/c.ts",
                "app/web/.cache/src/a.ts",
                "app/tool/.github/ci.yml",
            ],
        );
        tree.write("app/.gitignore", "dist/\nnode_modules/\n");
        for cwd in ["app", "app/web"] {
            assert_eq!(
                tree.hunt(cwd, "dist/index.html"),
                tree.found("app/web/dist/index.html", "app/web")
            );
            assert_eq!(
                tree.hunt(cwd, "src/a.ts"),
                tree.found("app/web/src/a.ts", "app/web")
            );
        }
        assert_eq!(
            tree.hunt("app", ".github/ci.yml"),
            tree.found("app/tool/.github/ci.yml", "app/tool")
        );
        assert_eq!(
            tree.hunt("app/web/node_modules", "src/c.ts"),
            tree.found(
                "app/web/node_modules/dep/src/c.ts",
                "app/web/node_modules/dep"
            ),
            "unless the pane is in it"
        );

        // The rules are the repository's wherever in it the pane is.
        let far = HostId::from_connection_key("far");
        let hosts: [SharedHost; 2] = [LocalHost::shared(), MuteHost::new(far)];
        for host in hosts {
            for cwd in ["app", "app/web"] {
                let hunt = |printed| tree.hunt_on(host.clone(), cwd, printed);
                let lib = tree.found("app/web/lib/src/b.ts", "app/web/lib");
                assert_eq!(hunt("src/b.ts"), lib, "{cwd}");
                assert_eq!(hunt("src/c.ts"), Hunted::Missing, "{cwd}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_to_directories_are_neither_followed_round_nor_counted_twice() {
        let tree = Tree::new(
            "links",
            &[
                "app/real/src/a.rs",
                "app/b/c.md",
                "other/deep/src/z.rs",
                "other/src/n.rs",
            ],
        );
        let link = |to: &str, at: &str| {
            std::os::unix::fs::symlink(tree.at(to), tree.at(at)).unwrap();
        };
        // Followed, two of them make twice as many directories at each turn.
        link("app", "app/b/round");
        link("app", "app/b/and-round");
        link("app/real/src", "app/b/src");
        link("other", "app/b/away");
        link("other/deep", "next-door");
        assert!(
            matches!(
                tree.hunt("app", "src/a.rs"),
                Hunted::Found(Found { path, .. })
                    if path == tree.at("app/b/src/a.rs") || path == tree.at("app/real/src/a.rs")
            ),
            "one file, by two paths"
        );
        assert_eq!(tree.hunt("app", "x/gone.rs"), Hunted::Missing);
        assert_eq!(tree.hunt("app", "src/z.rs"), Hunted::Missing);
        assert_eq!(
            tree.hunt("app", "src/n.rs"),
            tree.found("other/src/n.rs", "other")
        );
    }

    #[test]
    fn a_hunt_that_was_cut_short_finds_nothing() {
        let tree = Tree::new("cut", &["app/crates/cli/src/main.rs", "other/src/main.rs"]);
        let host = LocalHost::new();
        // After which question it ends.
        let ended = |after: usize| {
            let asked = std::cell::Cell::new(0);
            let over = || asked.replace(asked.get() + 1) >= after;
            let hunt = tree.prepared("app", "src/main.rs");
            (hunt.run(&mut HostHuntFs::new(&*host, &over)), asked.get())
        };
        let (whole, asked) = ended(usize::MAX);
        assert_eq!(
            whole,
            tree.found("app/crates/cli/src/main.rs", "app/crates/cli")
        );
        assert!(asked > 0);
        for after in 0..asked {
            assert_eq!(
                ended(after).0,
                Hunted::Unfinished,
                "after {after} of {asked}"
            );
        }
    }

    #[test]
    fn only_a_plain_no_counts_as_one() {
        use io::ErrorKind::*;

        let over = || false;
        let host = LocalHost::new();
        let fs = HostHuntFs::new(&*host, &over);
        let asked = |kind: io::ErrorKind| {
            let answer = fs.ask(Path::new("/"), |_| Err::<(), _>(kind.into()));
            matches!(answer, Ok(None))
        };
        for kind in [NotFound, NotADirectory, PermissionDenied, InvalidFilename] {
            assert!(asked(kind), "{kind:?}");
        }
        for kind in [TimedOut, NotConnected, StaleNetworkFileHandle, Other] {
            assert!(!asked(kind), "{kind:?}");
        }
    }

    #[test]
    fn a_search_that_reached_a_limit_finds_nothing() {
        let tree = Tree::new("limits", &["app/lib/src/a.rs"]);
        let host = LocalHost::new();
        let hunt = tree.prepared("app", "src/a.rs");
        let over = || false;
        let mut fs = HostHuntFs::new(&*host, &over);
        fs.seen = (0..MAX_DIRS)
            .map(|i| PathBuf::from(i.to_string()))
            .collect();
        assert_eq!(hunt.run(&mut fs), Hunted::Unfinished, "directories");

        for i in 0..SUBTREE_HIT_LIMIT {
            tree.write(&format!("app/n{i}/a.rs"), "");
        }
        let mut fs = HostHuntFs::new(&*host, &over);
        assert!(
            matches!(
                fs.search(&hunt, &tree.at("app"), &mut Finds::default()),
                Err(Stop::Unfinished)
            ),
            "files of that name on another machine"
        );
    }

    #[test]
    fn too_many_neighbours_are_not_a_search() {
        let tree = Tree::new("neighbours", &["app/x", "zz/src/a.rs"]);
        for i in 0..MAX_SIBLINGS - 1 {
            std::fs::create_dir(tree.at(&format!("n{i}"))).unwrap();
        }
        assert_eq!(
            tree.hunt("app", "src/a.rs"),
            tree.found("zz/src/a.rs", "zz")
        );
        std::fs::create_dir(tree.at("one-more")).unwrap();
        assert_eq!(tree.hunt("app", "src/a.rs"), Hunted::Unfinished);
    }

    #[test]
    fn a_mount_that_does_not_answer_ends_the_hunt_and_holds_one_thread() {
        let tree = Tree::new("dead", &["app/x", "gone/y", "other/src/a.rs"]);
        let mount = local_fs::dead::Mount::at(tree.at("gone"), Duration::ZERO);
        let hunt = |printed: &str| {
            let until = Instant::now() + time();
            let from = start(tree.prepared("app", printed), LocalHost::shared(), until);
            local_fs::wait(&from, until)
        };
        assert_eq!(hunt("src/a.rs"), None, "it may be on the mount as well");
        for printed in ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"] {
            assert_eq!(hunt(printed), Some(Hunted::Unfinished), "{printed}");
        }
        assert_eq!((mount.asked(), mount.threads()), (1, 1));
    }

    /// What it is linked from goes on answering, for Tab as well.
    #[cfg(unix)]
    #[test]
    fn a_mount_behind_a_link_is_not_taken_for_the_directory_the_link_is_in() {
        let tree = Tree::new("dead-link", &["app/deep/x", "gone/y"]);
        std::os::unix::fs::symlink(tree.at("gone"), tree.at("app/deep/src")).unwrap();
        let mount = local_fs::dead::Mount::at(tree.at("app/deep/src"), Duration::ZERO);
        let until = Instant::now() + Duration::from_secs(20);
        let _from = start(tree.prepared("app", "src/a.rs"), LocalHost::shared(), until);
        while mount.threads() == 0 {
            assert!(Instant::now() < until, "it gets to the link");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(local_fs::STUCK_AFTER);
        for (path, answers) in [
            ("app", true),
            ("app/deep", true),
            ("app/deep/src/a.rs", false),
        ] {
            let read = local_fs::read(&tree.at(path));
            assert_eq!(read.is_some(), answers, "{path}");
        }
    }
}
