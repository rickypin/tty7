//! Reads nobody asked for run nothing that only the repository names.
//!
//! Git runs programs to answer mere questions, and a repository's own
//! configuration can name them: `core.fsmonitor`, the filters of the files that
//! changed, a transport for an object that is missing. tty7 asks such questions
//! by itself, about whatever directory a pane is in, and `cd` is not leave to
//! run what somebody packed into an archive.
//!
//! So every git started here goes past [`guard`]. A command that changes the
//! repository is only ever started by the user and runs as configured, and so
//! does a read that carries [`ASKED`]. In any other, the programs only the
//! repository names are left out. Those of the user's own configuration stay:
//! a git-lfs installed for the user, a file system monitor.
//!
//! It is done here, where git is started, and not by the callers, so that a
//! caller somebody adds is covered as it is, and a remote server covers what
//! its clients ask, whichever version they are.
//!
//! What each command runs was tried out, with git 2.43 and 2.56, for those tty7
//! uses. One that is in neither list below is taken for a read of the working
//! tree like `diff`; before tty7 uses it, look at what else it runs.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use super::git_output;

/// Goes before the arguments of a read the user asked for, which then runs with
/// all of the repository's configuration.
///
/// A setting git has no use for, so that it reaches the server of a remote host
/// like any other argument, and does nothing on one that is older than this.
pub const ASKED: [&str; 2] = ["-c", "tty7.asked=true"];

/// `args` as a read the user asked for, if it is one.
pub fn asked_if<'a>(asked: bool, args: &[&'a str]) -> Vec<&'a str> {
    let mark: &[&str] = if asked { &ASKED } else { &[] };
    [mark, args].concat()
}

/// The commands that change a repository. They run its hooks, its filters and
/// its transports, as they do in a terminal.
const CHANGES: &[&str] = &[
    "add",
    "branch",
    "checkout",
    "cherry-pick",
    "clean",
    "commit",
    "commit-tree",
    "fetch",
    "init",
    "merge",
    "pull",
    "push",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
    "tag",
    "update-index",
    "update-ref",
    "write-tree",
];

/// Reads that do not look into the files of the working tree, as tty7 uses
/// them. They read no more configuration than it takes to find an object, so
/// they are spared the look at what the repository names.
const SHALLOW: &[&str] = &[
    "cat-file",
    "check-ignore",
    "for-each-ref",
    "log",
    "ls-files",
    "ls-tree",
    "merge-base",
    "rev-list",
    "rev-parse",
    "show",
    "stripspace",
    "symbolic-ref",
];

/// For every unasked read. A signature check runs `gpg.program`. `diff` writes
/// the index when it finds a file touched and not changed, whatever
/// `GIT_OPTIONAL_LOCKS` says, and there is a hook for that.
const SETTINGS: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "log.showSignature=false",
];

/// An object that is missing is fetched from the remote a partial clone names,
/// and a remote is a program in half a dozen ways. The list of transports that
/// may be used holds one that there is not; it outranks what the repository
/// allows. The other variable, of a newer git, spares the attempt.
const NO_TRANSPORT: [(&str, &str); 2] =
    [("GIT_ALLOW_PROTOCOL", "none"), ("GIT_NO_LAZY_FETCH", "1")];

/// How many submodules are asked what they name. Past that their content is
/// left out of the answer.
const SUBMODULES: usize = 32;

/// How to run a git command, given what it may run itself.
pub(super) struct Guarded {
    pub args: Vec<String>,
    pub env: &'static [(&'static str, &'static str)],
}

pub(super) fn guard(cwd: &Path, args: &[&str]) -> io::Result<Guarded> {
    let own = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let as_configured = Guarded {
        args: own(args),
        env: &[],
    };
    let Some(at) = verb_at(args) else {
        return Ok(as_configured);
    };
    let (verb, rest) = (args[at], &args[at + 1..]);
    let changes = match verb {
        // A look at the settings runs nothing, and must not find ours.
        "config" => true,
        "worktree" => rest.first() != Some(&"list"),
        "remote" => !matches!(rest.first(), None | Some(&"-v")),
        _ => CHANGES.contains(&verb),
    };
    if changes {
        return Ok(as_configured);
    }

    let mut out = own(&SETTINGS);
    let mut rest = own(rest);
    let mut options: Vec<&str> = Vec::new();
    if SHALLOW.contains(&verb) || matches!(verb, "worktree" | "remote") {
        out.extend(own(&["-c", "core.fsmonitor=false"]));
    } else {
        let mut named = Named::new();
        programs_named_in(cwd, &mut named)?;
        if matches!(verb, "status" | "diff") && !submodules(cwd, &mut named) {
            let paths = rest.iter().position(|a| a == "--").unwrap_or(rest.len());
            let mut nth = 0;
            rest.retain(|a| {
                nth += 1;
                nth > paths || !a.starts_with("--ignore-submodules")
            });
            options.push(IGNORE_DIRTY);
        }
        out.extend(without(cwd, named)?);
    }
    if matches!(verb, "diff" | "log" | "show") {
        options.extend(["--no-ext-diff", "--no-textconv", "--submodule=short"]);
    }
    out.extend(own(&args[..=at]));
    out.extend(own(&options));
    out.extend(rest);
    Ok(Guarded {
        args: out,
        env: &NO_TRANSPORT,
    })
}

/// Git asks a submodule about its files by running `git status` in it, with the
/// submodule's own configuration.
const IGNORE_DIRTY: &str = "--ignore-submodules=dirty";

/// Where the command is among the options before it, unless the user asked for
/// it or there is none.
fn verb_at(args: &[&str]) -> Option<usize> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        match *arg {
            "-c" if args.get(at + 1) == Some(&ASKED[1]) => return None,
            "-c" | "-C" => at += 2,
            a if a.starts_with('-') => at += 1,
            _ => return Some(at),
        }
    }
    None
}

/// Keys of the settings to put something else for.
type Named = BTreeSet<Vec<u8>>;

/// Adds the settings of the repository `dir` is in, and of nobody else, that
/// name a program a read of its files would run.
fn programs_named_in(dir: &Path, named: &mut Named) -> io::Result<()> {
    let mut own_worktree = false;
    for (key, value) in settings(dir, &["--local"])? {
        own_worktree |=
            key == b"extensions.worktreeconfig" && !value.eq_ignore_ascii_case(b"false");
        named.extend(names_a_program(key, &value));
    }
    // A linked worktree can have settings of its own on top.
    if own_worktree {
        let found = settings(dir, &["--worktree"])?.into_iter();
        named.extend(found.filter_map(|(key, value)| names_a_program(key, &value)));
    }
    Ok(())
}

/// Key and value of the settings in the files `scope` says.
///
/// All of them, to be looked through here. A pattern for git would have to match
/// the name of a filter, and in a UTF-8 locale none matches a name that is not
/// UTF-8, which git runs all the same.
fn settings(dir: &Path, scope: &[&str]) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let args = [
        &["config", "--null", "--includes"],
        scope,
        &["--get-regexp", "."],
    ];
    let out = git_output(dir, &args.concat())?;
    match out.status {
        Some(0) => Ok(out
            .stdout
            .split(|b| *b == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                // A key without a value is `true`.
                let end = entry.iter().position(|b| *b == b'\n');
                let (key, value) = entry.split_at(end.unwrap_or(entry.len()));
                (key.to_vec(), value.get(1..).unwrap_or(b"true").to_vec())
            })
            .collect()),
        // There are none.
        Some(1) => Ok(Vec::new()),
        _ => Err(io::Error::other(out.stderr_trimmed())),
    }
}

/// The key to put something else for, if this setting has a read run a program,
/// or fail without it.
fn names_a_program(key: Vec<u8>, value: &[u8]) -> Option<Vec<u8>> {
    // Git's own monitor is asked for with a truth value.
    if key == b"core.fsmonitor" {
        let own = [&b"true"[..], b"false"].contains(&&*value.to_ascii_lowercase());
        return (!own).then_some(key);
    }
    let last = key.iter().rposition(|b| *b == b'.')?;
    let (name, what) = (&key[..last], &key[last + 1..]);
    // A hook of the configuration, which `core.hooksPath` has no say over. One
    // without a command is an error, so it is switched off instead.
    if name.starts_with(b"hook.") {
        return Some([name, b".enabled"].concat());
    }
    // `required` runs nothing, but has git give up on a file whose filter is gone.
    let filter = [&b"clean"[..], b"process", b"required"].contains(&what);
    // git-lfs has filters of its own, from all of the configuration.
    let named = (name.starts_with(b"filter.") && filter)
        || (name.starts_with(b"lfs.extension.") && what == b"clean");
    named.then_some(key)
}

/// The options that put for each of `named` what the user's own configuration
/// has for it, or else nothing: no program, and not `required`.
fn without(cwd: &Path, named: Named) -> io::Result<Vec<String>> {
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let mut users = users_settings(cwd);
    let mut out = Vec::new();
    for key in named {
        let value = users.remove(&key).unwrap_or_default();
        let (Ok(key), Ok(mut value)) = (String::from_utf8(key), String::from_utf8(value)) else {
            return Err(cannot_leave_out());
        };
        // `-c` takes the first `=` for the end of the key.
        if key.contains('=') {
            return Err(cannot_leave_out());
        }
        // The hook is the repository's, even if the user has one by that name.
        if key.starts_with("hook.") {
            value = "false".to_string();
        }
        out.extend(["-c".to_string(), format!("{key}={value}")]);
    }
    Ok(out)
}

fn cannot_leave_out() -> io::Error {
    io::Error::other(
        "the configuration of this repository names a program to run on its files \
         that cannot be left out",
    )
}

/// The settings that do not come from the repository. None from a git that
/// cannot tell which do.
fn users_settings(cwd: &Path) -> HashMap<Vec<u8>, Vec<u8>> {
    let args = ["config", "--null", "--show-scope", "--get-regexp", "."];
    let Ok(out) = git_output(cwd, &args) else {
        return HashMap::new();
    };
    if !out.success() {
        return HashMap::new();
    }
    let fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    fields
        .chunks_exact(2)
        .filter(|pair| ![&b"local"[..], b"worktree"].contains(&pair[0]))
        .map(|pair| {
            let end = pair[1].iter().position(|b| *b == b'\n');
            let (key, value) = pair[1].split_at(end.unwrap_or(pair[1].len()));
            (key.to_vec(), value.get(1..).unwrap_or(b"true").to_vec())
        })
        .collect()
}

/// Adds what the submodules checked out in `cwd`'s repository name, and theirs
/// in turn. `false` if that is not known of every one.
///
/// Only with a `.gitmodules`: without, a repository inside is there by accident,
/// and not worth reading the whole index for.
fn submodules(cwd: &Path, named: &mut Named) -> bool {
    let listed = |dir: &Path| dir.join(".gitmodules").exists();
    if !cwd.ancestors().any(listed) {
        return false;
    }
    let mut found = Named::new();
    let mut dirs = vec![cwd.to_path_buf()];
    let mut asked = 0;
    while let Some(dir) = dirs.pop() {
        let Some(inside) = checked_out_in(&dir) else {
            return false;
        };
        asked += inside.len();
        if asked > SUBMODULES {
            return false;
        }
        for sub in inside {
            if programs_named_in(&sub, &mut found).is_err() {
                return false;
            }
            dirs.push(sub);
        }
    }
    named.append(&mut found);
    true
}

/// The submodules git would look into for a status of `dir`, by the index and
/// not by `.gitmodules`: git does not ask that one either.
fn checked_out_in(dir: &Path) -> Option<Vec<PathBuf>> {
    let out = git_output(dir, &["ls-files", "-z", "--stage", "--", ":/"]).ok()?;
    if !out.success() {
        return None;
    }
    let mut found = Vec::new();
    // `<mode> <object> <stage>\t<path>`
    for entry in out.stdout.split(|b| *b == 0) {
        if !entry.starts_with(b"160000 ") {
            continue;
        }
        let name = entry.splitn(2, |b| *b == b'\t').nth(1)?;
        // `dir` itself: git can do nothing with its `.git`, and answers for the
        // repository around it.
        if name == b"./" {
            return None;
        }
        let path = dir.join(path_of(name)?);
        if path.join(".git").exists() {
            found.push(path);
        }
    }
    Some(found)
}

#[cfg(unix)]
fn path_of(name: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Some(std::ffi::OsStr::from_bytes(name).into())
}

#[cfg(not(unix))]
fn path_of(name: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(name).ok().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::super::diff::{DiffRequest, probe_diff_asked};
    use super::super::log::{GraphScope, commit_files, load_commit, load_page};
    use super::super::status::{StatusProbe, probe_status, probe_status_asked};
    use super::super::test_support::{PINS, one_spelling, pin_repo_config};
    use super::super::{RepoProbe, probe_repo, probe_repo_asked};
    use super::*;
    use crate::host::{SharedHost, local::LocalHost};
    use std::collections::BTreeMap;

    /// Repositories that name programs, and what is left of those that ran.
    struct Lab {
        dir: tempfile::TempDir,
        host: SharedHost,
    }

    impl Lab {
        /// `None` without a git.
        fn new() -> Option<Lab> {
            let dir = tempfile::tempdir().unwrap();
            git_output(dir.path(), &["--version"]).ok()?;
            Some(Lab {
                dir,
                host: LocalHost::new(),
            })
        }

        fn at(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        /// A program for a setting: a mark by the name of `mark`, then `rest`.
        fn program(&self, mark: &str, rest: &str) -> String {
            format!(
                "echo x >'{}'; {rest}",
                one_spelling(&self.at(&format!("ran-{mark}")))
            )
        }

        /// Which programs ran since the last time.
        fn ran(&self) -> Vec<String> {
            let mut ran = Vec::new();
            for entry in std::fs::read_dir(self.dir.path()).unwrap() {
                let entry = entry.unwrap();
                if let Some(mark) = entry.file_name().to_string_lossy().strip_prefix("ran-") {
                    ran.push(mark.to_string());
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }
            ran.sort();
            ran
        }

        /// A repository with one commit, and a line more in `a` since.
        fn repo(&self, name: &str) -> PathBuf {
            let repo = self.at(name);
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "--quiet"]);
            assert!(pin_repo_config(&repo));
            for file in ["a", "b", "c", "touched"] {
                std::fs::write(repo.join(file), "one\n").unwrap();
            }
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "--quiet", "-m", "one"]);
            std::fs::write(repo.join("a"), "one\ntwo\n").unwrap();
            repo
        }

        /// The files with a mark.
        fn changed(&self, dir: &Path) -> Vec<String> {
            let StatusProbe::Status(status) = probe_status(&*self.host, dir) else {
                panic!("no status of {}", dir.display());
            };
            let entries = status.entries.iter();
            entries.map(|e| e.path.as_str().to_string()).collect()
        }

        fn counts(&self, dir: &Path) -> Option<(u32, u32)> {
            match probe_repo(&*self.host, dir) {
                RepoProbe::Repo(found) => found.counts,
                other => panic!("no repository at {}: {other:?}", dir.display()),
            }
        }

        /// What tty7 reads of the repository `dir` is in, by itself or for a
        /// user who `asked`, and which programs ran for each. And reads that
        /// nothing in tty7 makes unasked, but something might.
        fn reads(&self, dir: &Path, asked: bool) -> BTreeMap<String, Vec<String>> {
            let host = &*self.host;
            let by = |_: &Path| asked;
            let mut reads = BTreeMap::new();
            let mut read = |name: &str, run: &dyn Fn()| {
                touch(dir);
                self.ran();
                run();
                reads.insert(name.to_string(), self.ran());
            };
            read("counts", &|| drop(probe_repo_asked(host, dir, &by)));
            read("marks", &|| drop(probe_status_asked(host, dir, &by)));
            let head = DiffRequest::default();
            read("patch", &|| drop(probe_diff_asked(host, dir, &head, &by)));
            // Nothing there is for somebody who asked.
            read("graph", &|| {
                drop(load_page(host, dir, &GraphScope::All, 10))
            });
            for args in [
                &["show", ":./a"][..],
                &["show", "HEAD:a"],
                &["show", "HEAD"],
                &["log", "-p", "--format=%H"],
                &["check-ignore", "a"],
                &["ls-files", "--others", "--exclude-standard"],
                &["remote", "-v"],
                &["worktree", "list", "--porcelain"],
                &["status", "--short"],
                &["diff", "HEAD"],
                &["diff"],
                &["-c", "color.ui=never", "--no-pager", "diff", "--stat"],
            ] {
                let name = args.join(" ");
                let args = asked_if(asked, args);
                read(&name, &|| drop(host.git(dir, &args)));
                read(&format!("{name}, streamed"), &|| {
                    drop(host.git_lines(dir, &args, &mut |_| {}))
                });
            }
            reads
        }

        /// Nothing runs for any read that nobody asked for.
        fn look_at(&self, dir: &Path, what: &str) {
            for (read, ran) in self.reads(dir, false) {
                assert_eq!(ran, [""; 0], "{what}: nobody asked for `{read}`");
            }
        }

        /// For a user who asked each program runs, and for each of its reads.
        fn ask_for(&self, dir: &Path, what: &str, runs: &[(&str, &[&[&str]])]) {
            let reads = self.reads(dir, true);
            for (program, runs_for) in runs {
                for read in runs_for.concat() {
                    let ran = &reads[read];
                    assert!(
                        ran.contains(&program.to_string()),
                        "{what}: asked for `{read}`, and only {ran:?} ran"
                    );
                }
            }
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = git_output(dir, &[&PINS[..], args].concat()).unwrap();
        assert!(out.success(), "git {args:?}: {}", out.stderr_trimmed());
    }

    fn append(path: &Path, text: &str) {
        let old = std::fs::read(path).unwrap_or_default();
        std::fs::write(path, [&old, text.as_bytes()].concat()).unwrap();
    }

    /// Gives a file that did not change another time than the index has, so that
    /// git looks into it. One in the repository, and in each of its submodules.
    fn touch(dir: &Path) {
        for path in ["touched", "sub/touched", "sub/deep/touched"] {
            let Ok(file) = std::fs::File::options().write(true).open(dir.join(path)) else {
                continue;
            };
            let time = file.metadata().unwrap().modified().unwrap();
            let earlier = time - std::time::Duration::from_secs(60);
            file.set_modified(earlier).unwrap();
        }
    }

    /// Some of [`Lab::reads`], by what they have git do: look into the files,
    /// and also compare them, and also print it.
    const STATUS: &[&str] = &["marks", "status --short", "status --short, streamed"];
    const DIFF: &[&str] = &[
        "counts",
        "patch",
        "diff HEAD",
        "diff HEAD, streamed",
        "diff",
        "diff, streamed",
        "-c color.ui=never --no-pager diff --stat",
        "-c color.ui=never --no-pager diff --stat, streamed",
    ];
    const PRINTED: &[&str] = &["diff HEAD", "diff HEAD, streamed", "diff", "diff, streamed"];
    /// Of commits.
    const HISTORY: &[&str] = &[
        "show HEAD",
        "show HEAD, streamed",
        "log -p --format=%H",
        "log -p --format=%H, streamed",
    ];

    /// A way to name a program, which leaves a mark by that name, and the reads
    /// it runs for.
    type Names<'a> = (&'a str, &'a dyn Fn(&Path), &'a [&'a [&'a str]]);

    fn executable(path: &Path, script: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_look_at_a_repository_runs_no_program_it_names() {
        let Some(lab) = Lab::new() else { return };
        let set = |repo: &Path, key: &str, program: String| git(repo, &["config", key, &program]);
        let attributes = |repo: &Path, line: &str| {
            append(&repo.join(".git/info/attributes"), &format!("{line}\n"));
        };
        let ways: &[Names] = &[
            (
                "monitor",
                &|repo| set(repo, "core.fsmonitor", lab.program("monitor", "exit 1")),
                &[STATUS, DIFF],
            ),
            (
                "clean",
                &|repo| {
                    set(repo, "filter.Some.clean", lab.program("clean", "cat"));
                    git(repo, &["config", "filter.Some.required", "true"]);
                    attributes(repo, "* filter=Some");
                },
                &[STATUS, DIFF],
            ),
            (
                "process",
                &|repo| {
                    append(&repo.join(".gitattributes"), "* filter=p\n");
                    git(repo, &["add", ".gitattributes"]);
                    git(repo, &["commit", "--quiet", "-m", "attributes"]);
                    set(repo, "filter.p.process", lab.program("process", "exit 1"));
                },
                &[STATUS, DIFF],
            ),
            (
                "driver",
                &|repo| {
                    set(repo, "diff.d.command", lab.program("driver", "true"));
                    attributes(repo, "a diff=d");
                },
                &[PRINTED],
            ),
            (
                "external",
                &|repo| set(repo, "diff.external", lab.program("external", "true")),
                &[PRINTED],
            ),
            (
                "textconv",
                &|repo| {
                    set(repo, "diff.t.textconv", lab.program("textconv", "cat"));
                    attributes(repo, "a diff=t");
                },
                &[PRINTED, HISTORY],
            ),
            (
                "hook",
                &|repo| {
                    let hooks = repo.join(".git/hooks");
                    std::fs::create_dir_all(&hooks).unwrap();
                    let hook = hooks.join("post-index-change");
                    executable(&hook, &lab.program("hook", "true"));
                },
                &[DIFF],
            ),
            // A git that is new enough has them; for an older one these are
            // settings like any other.
            (
                "configured hook",
                &|repo| {
                    git(repo, &["config", "hook.h.event", "post-index-change"]);
                    set(repo, "hook.h.command", lab.program("configured", "true"));
                },
                &[],
            ),
            (
                "included",
                &|repo| {
                    let program = lab.program("included", "cat");
                    git(repo, &["config", "-f", "more", "filter.i.clean", &program]);
                    git(repo, &["config", "include.path", "../more"]);
                    append(&repo.join(".git/info/exclude"), "more\n");
                    attributes(repo, "* filter=i");
                },
                &[STATUS, DIFF],
            ),
            (
                "worktree",
                &|repo| {
                    git(repo, &["config", "extensions.worktreeConfig", "true"]);
                    let program = lab.program("worktree", "cat");
                    git(repo, &["config", "--worktree", "filter.w.clean", &program]);
                    attributes(repo, "* filter=w");
                },
                &[STATUS, DIFF],
            ),
        ];
        for (way, name_it, runs) in ways {
            let repo = lab.repo(way);
            name_it(&repo);
            lab.look_at(&repo, way);
            assert_eq!(
                lab.counts(&repo),
                Some((1, 0)),
                "{way}: the counts are there"
            );
            assert_eq!(lab.changed(&repo), ["a"], "{way}: and so are the marks");
            assert_eq!(lab.ran(), [""; 0], "{way}: nobody asked for those either");

            lab.ask_for(&repo, way, &[(way, runs)]);
        }
    }

    /// `-c` has no way to say these. No answer, then, until somebody asks.
    #[test]
    fn a_program_that_cannot_be_left_out_keeps_the_answer_back() {
        let Some(lab) = Lab::new() else { return };
        // Not UTF-8, which git for Windows has no names in.
        let names: &[&[u8]] = &[
            b"a=b",
            #[cfg(unix)]
            b"a\xff",
        ];
        for (nth, name) in names.iter().enumerate() {
            let repo = lab.repo(&format!("repo{nth}"));
            let program = lab.program("clean", "cat");
            let file = |path: &str, parts: [&[u8]; 3]| {
                let path = repo.join(".git").join(path);
                let old = std::fs::read(&path).unwrap_or_default();
                std::fs::write(&path, [&old, &parts.concat()[..]].concat()).unwrap();
            };
            file("config", [b"[filter \"", name, b"\"]\n"]);
            file("config", [b"clean = \"", program.as_bytes(), b"\"\n"]);
            file("info/attributes", [b"* filter=", name, b"\n"]);

            lab.look_at(&repo, &format!("{name:?}"));
            assert_eq!(lab.counts(&repo), None);
            let status = probe_status(&*lab.host, &repo);
            let StatusProbe::Unreachable(why) = status else {
                panic!("{name:?}: {status:?}");
            };
            assert!(why.contains("cannot be left out"), "{why}");

            lab.ask_for(&repo, &format!("{name:?}"), &[("clean", &[STATUS, DIFF])]);
        }
    }

    /// Git runs a `git status` in a submodule, and that one another.
    #[test]
    fn nor_what_a_submodule_of_it_names() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let sub = lab.repo("repo/sub");
        let deep = lab.repo("repo/sub/deep");
        git(&sub, &["add", "deep"]);
        git(&sub, &["commit", "--quiet", "-m", "deep"]);
        git(&repo, &["add", "sub"]);
        git(&repo, &["commit", "--quiet", "-m", "sub"]);
        for (at, mark) in [(&sub, "sub"), (&deep, "deep")] {
            let monitor = lab.program(&format!("{mark}-monitor"), "exit 1");
            git(at, &["config", "core.fsmonitor", &monitor]);
            let clean = lab.program(&format!("{mark}-clean"), "cat");
            git(at, &["config", &format!("filter.{mark}.clean"), &clean]);
            let convert = lab.program(&format!("{mark}-convert"), "cat");
            git(at, &["config", &format!("diff.{mark}.textconv"), &convert]);
            let attributes = format!("* filter={mark} diff={mark}\n");
            append(&at.join(".git/info/attributes"), &attributes);
        }
        // Which has git run a `git diff` there too.
        git(&repo, &["config", "diff.submodule", "diff"]);

        // One that git was never told about, but goes into.
        lab.look_at(&repo, "without a .gitmodules");
        assert_eq!(lab.changed(&repo), ["a"], "it is not looked into");
        let runs: &[(&str, &[&[&str]])] = &[
            ("sub-monitor", &[STATUS, DIFF]),
            ("sub-clean", &[STATUS, DIFF]),
            ("deep-monitor", &[STATUS, DIFF]),
            ("deep-clean", &[STATUS, DIFF]),
            ("sub-convert", &[PRINTED]),
        ];
        lab.ask_for(&repo, "submodules", runs);

        let module = "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = none\n";
        std::fs::write(repo.join(".gitmodules"), module).unwrap();
        git(&repo, &["add", ".gitmodules"]);
        git(&repo, &["commit", "--quiet", "-m", "module"]);
        lab.look_at(&repo, "with one");
        assert_eq!(lab.changed(&repo), ["a", "sub"], "and its changes show");
        assert_eq!(lab.counts(&repo), Some((1, 0)));
        // From a directory in the repository, where git has other names for it.
        std::fs::create_dir(repo.join("inside")).unwrap();
        lab.look_at(&repo.join("inside"), "from further down");
        assert_eq!(lab.changed(&repo.join("inside")), ["a", "sub"]);
    }

    /// The setting that says so decides for every read alike, or the counts
    /// would not agree with the diff beside them.
    #[test]
    fn a_submodule_to_be_ignored_is() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let sub = lab.repo("repo/sub");
        git(&repo, &["add", "sub"]);
        let module = "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n";
        std::fs::write(repo.join(".gitmodules"), module).unwrap();
        git(&repo, &["add", ".gitmodules"]);
        git(&repo, &["commit", "--quiet", "-m", "sub"]);
        git(&sub, &["commit", "--quiet", "-a", "-m", "another commit"]);
        let both = |asked: bool| {
            let by = |_: &Path| asked;
            let RepoProbe::Repo(found) = probe_repo_asked(&*lab.host, &repo, &by) else {
                panic!("no repository");
            };
            let head = DiffRequest::default();
            let patch = probe_diff_asked(&*lab.host, &repo, &head, &by).unwrap();
            assert_eq!(found.counts, Some(patch.totals()), "asked: {asked}");
            patch.totals()
        };
        assert_eq!([both(false), both(true)], [(2, 1); 2], "it counts");
        for (key, unset) in [
            ("submodule.sub.ignore", true),
            ("diff.ignoreSubmodules", false),
        ] {
            git(&repo, &["config", key, "all"]);
            assert_eq!([both(false), both(true)], [(1, 0); 2], "{key}");
            assert_eq!(lab.changed(&repo), ["a"], "{key}");
            if unset {
                git(&repo, &["config", "--unset", key]);
            }
        }
    }

    #[test]
    fn the_changes_in_a_submodule_are_only_left_out_of_the_answer_by_an_option() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let args = |args: &[&str]| {
            let out = guard(&repo, args).unwrap().args;
            let at = out.iter().position(|a| a == args[0]).unwrap();
            out[at..].to_vec()
        };
        let named_like_one = ["--", "--ignore-submodules=none"];
        assert_eq!(
            args(
                &[
                    &["status", "--ignore-submodules=none", "-z"],
                    &named_like_one[..]
                ]
                .concat()
            ),
            [&["status", IGNORE_DIRTY, "-z"], &named_like_one[..]].concat(),
        );
        std::fs::write(repo.join(".gitmodules"), "").unwrap();
        let none = ["status", "--ignore-submodules=none"];
        assert_eq!(args(&none), none, "they are known, and there are none");
    }

    /// The remote a partial clone names is asked for what is missing.
    #[test]
    fn a_missing_object_is_not_fetched() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let mark = one_spelling(&lab.at("ran-transport"));
        for (key, value) in [
            ("remote.origin.url", format!("ext::touch {mark}").as_str()),
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
            ("extensions.partialClone", "origin"),
            ("core.repositoryformatversion", "1"),
            ("protocol.ext.allow", "always"),
            ("protocol.allow", "always"),
        ] {
            git(&repo, &["config", key, value]);
        }
        let blob = git_output(&repo, &["rev-parse", "HEAD:a"]).unwrap();
        let blob = blob.stdout_trimmed();
        let object = repo.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        std::fs::rename(&object, object.with_extension("gone")).unwrap();

        lab.look_at(&repo, "an object missing");
        assert_eq!(lab.counts(&repo), None, "which takes the object");

        let runs: &[(&str, &[&[&str]])] = &[("transport", &[DIFF, HISTORY])];
        lab.ask_for(&repo, "an object missing", runs);
        lab.ran();
        commit_files(&*lab.host, &repo, "HEAD");
        assert_eq!(lab.ran(), ["transport"], "asked for a commit's files");
        load_commit(&*lab.host, &repo, &"1".repeat(40));
        assert_eq!(lab.ran(), ["transport"], "asked for a commit");
    }

    /// A monitor and a filter of the user's own are used, and in the place of
    /// one the repository has by the same name.
    #[test]
    fn what_the_user_configured_stays() {
        const VAR: &str = "TTY7_TEST_USERS_GIT_CONFIG";
        if std::env::var_os(VAR).is_none() {
            let Some(lab) = Lab::new() else { return };
            let own = lab.at("own-config");
            let own = own.to_str().unwrap();
            let run = |repo_or_not: &str| {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "core::git::unasked::tests::what_the_user_configured_stays",
                        "--nocapture",
                    ])
                    .env(VAR, repo_or_not)
                    .env("GIT_CONFIG_GLOBAL", own)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
            };
            std::fs::write(own, "").unwrap();
            run("");
            return;
        }
        let lab = Lab::new().unwrap();
        let users = std::env::var("GIT_CONFIG_GLOBAL").unwrap();
        let set = |key: &str, program: &str| {
            git(&lab.at(""), &["config", "-f", &users, key, program]);
        };
        set("core.fsmonitor", &lab.program("monitor", "exit 1"));
        set("filter.f.clean", &lab.program("clean", "sed s/two/2/"));
        set("filter.f.required", "true");
        set("hook.h.command", &lab.program("hook", "true"));
        set("hook.h.enabled", "true");

        for redefined in [false, true] {
            let repo = lab.repo(&format!("repo-{redefined}"));
            append(&repo.join(".git/info/attributes"), "* filter=f\n");
            if redefined {
                let theirs = lab.program("theirs", "cat");
                for key in ["core.fsmonitor", "filter.f.clean", "hook.h.command"] {
                    git(&repo, &["config", key, &theirs]);
                }
                git(&repo, &["config", "filter.f.required", "false"]);
                git(&repo, &["config", "hook.h.event", "post-index-change"]);
                git(&repo, &["config", "hook.h.enabled", "true"]);
            }
            let users = ["clean", "monitor"];
            for (read, ran) in lab.reads(&repo, false) {
                let of_the_files = [STATUS, DIFF].concat().contains(&&*read);
                assert!(
                    if of_the_files {
                        ran == users
                    } else {
                        ran.iter().all(|p| users.contains(&&**p))
                    },
                    "`{read}`, redefined: {redefined}: {ran:?} ran"
                );
            }
            assert_eq!(lab.counts(&repo), Some((1, 0)));
        }
    }

    /// git-lfs runs the extensions of all of the configuration it finds.
    #[test]
    fn an_extension_of_git_lfs_is_left_out() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        git(&repo, &["config", "lfs.extension.x.clean", "program"]);
        for args in [["status", "-z"], ["diff", "HEAD"]] {
            let out = guard(&repo, &args).unwrap().args;
            assert!(
                out.contains(&"lfs.extension.x.clean=".to_string()),
                "{out:?}"
            );
        }
    }

    /// Asked about one repository is not asked about another one, which may
    /// be the one that is found.
    #[test]
    fn it_is_the_repository_that_is_found_that_was_asked_about() {
        let Some(lab) = Lab::new() else { return };
        let (outer, inner) = (lab.repo("outer"), lab.repo("outer/inner"));
        for repo in [&outer, &inner] {
            append(&repo.join(".git/info/attributes"), "* filter=f\n");
            git(
                repo,
                &["config", "filter.f.clean", &lab.program("clean", "cat")],
            );
        }
        let real = |path: &Path| std::fs::canonicalize(path).unwrap();
        let asked = |root: &Path| real(root) == real(&outer);
        let ran = |dir: &Path| {
            touch(dir);
            probe_repo_asked(&*lab.host, dir, &asked);
            let counts = lab.ran();
            touch(dir);
            probe_status_asked(&*lab.host, dir, &asked);
            let marks = lab.ran();
            touch(dir);
            probe_diff_asked(&*lab.host, dir, &DiffRequest::default(), &asked).unwrap();
            [counts, marks, lab.ran()]
        };
        lab.ran();
        assert_eq!(ran(&inner), [vec![""; 0], vec![], vec![]]);
        assert_eq!(ran(&outer), [["clean"], ["clean"], ["clean"]]);
    }

    /// The name of a directory can hold what git ends a line with. What stands
    /// before it is the path of another repository then, and that one may have
    /// been asked about. Over a link the counts take git to find the root.
    #[cfg(unix)]
    #[test]
    fn a_repository_is_not_taken_for_one_whose_path_its_own_begins_with() {
        use crate::host::{remote::RemoteHost, server::serve};
        let Some(mut lab) = Lab::new() else { return };
        let filtered = |lab: &Lab, name: &str| {
            let repo = lab.repo(name);
            append(&repo.join(".git/info/attributes"), "* filter=f\n");
            let clean = lab.program("clean", "cat");
            git(&repo, &["config", "filter.f.clean", &clean]);
            std::fs::canonicalize(repo).unwrap()
        };
        let known = filtered(&lab, "a");
        let others = ["a\nb", "a\n", "a\r", "a\r\nb"].map(|name| filtered(&lab, name));
        for over_a_link in [false, true] {
            if over_a_link {
                let (server, client) = std::os::unix::net::UnixStream::pair().unwrap();
                std::thread::spawn(move || serve(server, LocalHost::new()));
                let hello = crate::daemon::control::ControlHello::host_rpc("t", "h");
                lab.host = RemoteHost::over_unix(client, "test:unasked", &hello).unwrap();
            }
            let head = DiffRequest::default();
            let read = |dir: &Path, asked: &Path| {
                let by = |root: &Path| root == asked;
                let mut found = Vec::new();
                lab.ran();
                touch(dir);
                match probe_repo_asked(&*lab.host, dir, &by) {
                    RepoProbe::Repo(repo) => found.push((repo.root, lab.ran())),
                    other => panic!("{dir:?}: {other:?}"),
                }
                touch(dir);
                match probe_status_asked(&*lab.host, dir, &by) {
                    StatusProbe::Status(status) => found.push((status.root, lab.ran())),
                    other => panic!("{dir:?}: {other:?}"),
                }
                touch(dir);
                let patch = probe_diff_asked(&*lab.host, dir, &head, &by).unwrap();
                found.push((patch.root, lab.ran()));
                found
            };
            for other in &others {
                let unasked = vec![(other.clone(), vec![]); 3];
                assert_eq!(read(other, &known), unasked, "over a link: {over_a_link}");
                let asked = vec![(other.clone(), vec!["clean".to_string()]); 3];
                assert_eq!(read(other, other), asked, "over a link: {over_a_link}");
            }
        }
    }

    /// What a git before 2.31 answers, which prints the option it does not know.
    #[test]
    fn the_root_is_found_among_more_lines_than_were_asked_for() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let three = "/r\n/r/.git\n/r/.git\n";
        let root = |printed: &str| crate::core::git::root_of(&*lab.host, &repo, printed).unwrap();
        assert_eq!(root(three), Path::new("/r"));
        assert_eq!(
            one_spelling(&root(&format!("--path-format=absolute\n{three}"))),
            one_spelling(&std::fs::canonicalize(&repo).unwrap())
        );
    }

    /// The status reads two names that are not UTF-8 as one, so neither is ever
    /// taken for a repository that was asked about. Not every file system has
    /// such names.
    #[cfg(unix)]
    #[test]
    fn a_repository_whose_name_cannot_be_told_was_not_asked_about() {
        use std::os::unix::ffi::OsStrExt;
        let Some(lab) = Lab::new() else { return };
        let mut repo = lab.repo("repo");
        append(&repo.join(".git/info/attributes"), "* filter=f\n");
        let clean = lab.program("clean", "cat");
        git(&repo, &["config", "filter.f.clean", &clean]);
        // The other one has a name like any, though it looks like the first
        // does once it is read.
        let names: [(&[u8], &[&str]); 2] = [("r\u{fffd}".as_bytes(), &["clean"]), (b"r\xff", &[])];
        for (name, runs) in names {
            let named = lab.at("").join(std::ffi::OsStr::from_bytes(name));
            if std::fs::rename(&repo, &named).is_err() {
                return;
            }
            repo = named;
            touch(&repo);
            lab.ran();
            let status = probe_status_asked(&*lab.host, &repo, &|_| true);
            assert!(matches!(status, StatusProbe::Status(_)), "{status:?}");
            assert_eq!(lab.ran(), runs, "{name:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_signature_is_not_checked() {
        let Some(lab) = Lab::new() else { return };
        let repo = lab.repo("repo");
        let (sign, check) = (lab.at("sign"), lab.at("check"));
        let signature = "-----BEGIN PGP SIGNATURE-----\n\nx\n-----END PGP SIGNATURE-----\n";
        let created = "echo '[GNUPG:] SIG_CREATED ' >&2";
        executable(
            &sign,
            &format!("cat >/dev/null; {created}; printf '%s' '{signature}'"),
        );
        executable(&check, &lab.program("check", "exit 1"));
        let [sign, check] = [sign, check].map(|path| path.to_str().unwrap().to_string());
        let sign = format!("gpg.program={sign}");
        git(
            &repo,
            &["-c", &sign, "commit", "--quiet", "-S", "-a", "-m", "signed"],
        );
        git(&repo, &["config", "gpg.program", &check]);
        git(&repo, &["config", "log.showSignature", "true"]);

        lab.look_at(&repo, "signed");
        lab.ask_for(&repo, "signed", &[("check", &[HISTORY])]);
    }
}
