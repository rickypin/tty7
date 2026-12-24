//! Which projects the code editor may start a language server in.
//!
//! A language server runs what the project it is started in tells it to: build
//! scripts and macros, plugins, the project's own copy of the compiler. So the
//! user is asked about each project first, and the answers are kept here.
//!
//! They have a file of their own: `config.json` is rewritten whole by whichever
//! version of tty7 saves it, without the keys that version does not know. A file
//! that is missing, cannot be read or is not understood holds no answers, and
//! no answer means no server. It is read each time it matters, so that what
//! another tty7 has written counts here as well.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::config::{config_path, write_atomic_private};
use super::path_spelling::local_spelling_buf;

const FILE: &str = "lsp-projects.json";

/// What marks the top of a version-control checkout.
pub const CHECKOUT_MARKERS: &[&str] = &[".git", ".hg", ".jj"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    Allow,
    Deny,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Answers {
    /// By [`address`], for the projects on this machine. Servers run on no
    /// other; if they ever do, the answers for that one go under its own name.
    #[serde(default)]
    local: BTreeMap<String, Answer>,
}

/// The path an answer about `root` is kept under: the same one however `root`
/// was reached, through a symlink or in other letter case.
pub fn real_path(root: &Path) -> PathBuf {
    local_spelling_buf(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
}

/// The answer that holds for `project`, a [`real_path`]: the one given for it,
/// or else the nearest one given for a directory above it in the same checkout.
///
/// So a package goes by what was said about its repository, but a project in a
/// checkout further down, a submodule or a worktree, is asked about by itself.
/// Outside of any checkout nothing is handed down: a script in a downloads
/// folder makes that folder a project, and allowing it says nothing about what
/// is unpacked there later. `home` is not taken for a checkout either, since it
/// may well be one, of dotfiles.
pub fn answer(project: &Path, home: Option<&Path>) -> Option<Answer> {
    read(&config_path(FILE)?).for_project(project, home.map(real_path).as_deref())
}

pub fn record(project: &Path, answer: Answer) -> io::Result<()> {
    record_in(&file()?, project, answer)
}

pub fn forget_all() -> io::Result<()> {
    write(&file()?, &Answers::default())
}

fn file() -> io::Result<PathBuf> {
    config_path(FILE).ok_or_else(|| io::Error::other("configuration directory is unavailable"))
}

fn record_in(file: &Path, project: &Path, answer: Answer) -> io::Result<()> {
    let key = address(project)
        .ok_or_else(|| io::Error::other(format!("{} has no address", project.display())))?;
    let mut answers = read(file);
    answers.local.insert(key, answer);
    write(file, &answers)
}

fn read(file: &Path) -> Answers {
    let answers = match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::from),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Answers::default(),
        Err(e) => Err(e),
    };
    answers.unwrap_or_else(|e| {
        log::warn!("{}: {e}; asking about every project again", file.display());
        Answers::default()
    })
}

fn write(file: &Path, answers: &Answers) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_atomic_private(file, &serde_json::to_vec_pretty(answers)?)
}

/// `path` as a `file://` address, in which two paths that are not UTF-8 are
/// still two.
fn address(path: &Path) -> Option<String> {
    Some(url::Url::from_file_path(path).ok()?.into())
}

impl Answers {
    fn for_project(&self, project: &Path, home: Option<&Path>) -> Option<Answer> {
        let own = |dir: &Path| self.local.get(&address(dir)?).copied();
        own(project).or_else(|| {
            let checkout = project
                .ancestors()
                .take_while(|dir| dir.parent().is_some() && Some(*dir) != home)
                .find(|dir| CHECKOUT_MARKERS.iter().any(|m| dir.join(m).exists()))?;
            project
                .ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(checkout))
                .find_map(own)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Answer::{Allow, Deny};
    use super::*;

    struct Disk {
        _dir: tempfile::TempDir,
        root: PathBuf,
        file: PathBuf,
    }

    impl Disk {
        /// With these directories, and answers for some of them.
        fn new(dirs: &[&str], answers: &[(&str, Answer)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = real_path(dir.path());
            let file = root.join("config").join(FILE);
            for dir in dirs {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            for (project, answer) in answers {
                record_in(&file, &root.join(project), *answer).unwrap();
            }
            Self {
                _dir: dir,
                root,
                file,
            }
        }

        fn answer(&self, project: &str) -> Option<Answer> {
            let home = self.root.join("home");
            read(&self.file).for_project(&real_path(&self.root.join(project)), Some(&home))
        }
    }

    #[test]
    fn an_answer_is_kept_for_its_project_and_no_other() {
        let d = Disk::new(&["a", "ab", "b", "c"], &[("a", Allow), ("b", Deny)]);
        assert_eq!(d.answer("a"), Some(Allow));
        assert_eq!(d.answer("b"), Some(Deny));
        assert_eq!(d.answer("c"), None);
        assert_eq!(d.answer("ab"), None);

        record_in(&d.file, &d.root.join("a"), Deny).unwrap();
        assert_eq!(d.answer("a"), Some(Deny), "the last word counts");
        assert_eq!(d.answer("b"), Some(Deny), "and leaves the others alone");
        write(&d.file, &Answers::default()).unwrap();
        assert_eq!(d.answer("a"), None);
    }

    #[test]
    fn a_checkout_hands_its_answer_down_but_not_to_another_one() {
        let d = Disk::new(
            &[
                "repo/.git",
                "repo/web/src",
                "repo/tools/gen",
                "repo/vendor/lib/.git",
                "repo/vendor/lib/pkg",
            ],
            &[("repo", Allow), ("repo/tools", Deny)],
        );
        assert_eq!(d.answer("repo/web"), Some(Allow));
        assert_eq!(d.answer("repo/tools/gen"), Some(Deny), "the nearest one");
        assert_eq!(d.answer("repo/vendor"), Some(Allow));
        assert_eq!(d.answer("repo/vendor/lib"), None);
        assert_eq!(d.answer("repo/vendor/lib/pkg"), None);
    }

    #[test]
    fn an_answer_does_not_spread_up_or_sideways() {
        let d = Disk::new(&["repo/.git", "repo/a", "repo/b"], &[("repo/a", Allow)]);
        assert_eq!(d.answer("repo"), None);
        assert_eq!(d.answer("repo/b"), None);
    }

    #[test]
    fn nothing_is_handed_down_outside_of_a_checkout() {
        let d = Disk::new(
            &[
                "downloads/unpacked",
                "code/clone/.git",
                "home/.git",
                "home/downloads/unpacked",
            ],
            &[
                ("downloads", Allow),
                ("code", Allow),
                ("home", Allow),
                ("home/downloads", Allow),
            ],
        );
        assert_eq!(d.answer("downloads"), Some(Allow));
        assert_eq!(d.answer("downloads/unpacked"), None);
        assert_eq!(d.answer("code/clone"), None);
        assert_eq!(
            d.answer("home/downloads/unpacked"),
            None,
            "a home directory kept in git is not one project"
        );
    }

    #[test]
    fn a_file_that_makes_no_sense_allows_nothing() {
        let d = Disk::new(&["a", "b"], &[("a", Allow)]);
        let good = std::fs::read_to_string(&d.file).unwrap();
        let cut = &good[..good.len() / 2];
        let word = good.replace("allow", "perhaps");
        for bad in ["", "null", "true", "[]", r#"{"local":"allow"}"#, cut, &word] {
            std::fs::write(&d.file, bad).unwrap();
            assert_eq!(d.answer("a"), None, "{bad:?}");
            assert_eq!(d.answer("b"), None, "{bad:?}");
        }
        // The next answer is kept all the same.
        record_in(&d.file, &d.root.join("b"), Allow).unwrap();
        assert_eq!(d.answer("b"), Some(Allow));
        assert_eq!(d.answer("a"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_the_directory_it_leads_to() {
        let d = Disk::new(&["real", "other"], &[("real", Allow)]);
        let link = d.root.join("link");
        std::os::unix::fs::symlink(d.root.join("real"), &link).unwrap();
        assert_eq!(d.answer("link"), Some(Allow));
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(d.root.join("other"), &link).unwrap();
        assert_eq!(d.answer("link"), None);
    }

    /// macOS and Windows take no such names.
    #[cfg(target_os = "linux")]
    #[test]
    fn names_that_are_not_utf8_are_not_taken_for_each_other() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = Disk::new(&[], &[]);
        let [one, two] = [b"p\xfe", b"p\xff"].map(|name| {
            let dir = d.root.join(std::ffi::OsStr::from_bytes(name));
            std::fs::create_dir(&dir).unwrap();
            dir
        });
        record_in(&d.file, &one, Allow).unwrap();
        let answers = read(&d.file);
        assert_eq!(answers.for_project(&one, None), Some(Allow));
        assert_eq!(answers.for_project(&two, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_for_the_user_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = Disk::new(&["a"], &[("a", Allow)]);
        let mode = std::fs::metadata(&d.file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
