//! A machine that stops answering, for tests of what is said and done then.
//!
//! It is this one, except that a change to its files can be left without an
//! answer: made or not made, which is what nobody on this side can tell. So can
//! a look at one of them.

#![cfg(test)]

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tty7_core::daemon::control::Unanswered;
use tty7_core::host::local::LocalHost;
use tty7_core::host::{
    ContentLimits, ContentQuery, ContentResults, Entry, Host, HostId, Meta, Output, SearchHit,
    SharedHost, ShellInventory, WatchHandle, WatchSub,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Silent {
    Made,
    NotMade,
    /// Not silent at all: it answers that it will not.
    Refused,
}

type Meanwhile = Box<dyn FnOnce() + Send>;

pub(crate) struct MuteHost {
    id: HostId,
    machine: SharedHost,
    /// What becomes of a change of a kind, counted from 0, if not the usual.
    silent: Mutex<HashMap<(&'static str, usize), Silent>>,
    /// What somebody else does over there just before a change of a kind.
    meanwhile: Mutex<HashMap<(&'static str, usize), Meanwhile>>,
    /// The changes it was asked for, in that order.
    asked: Mutex<Vec<&'static str>>,
    /// How many looks it was asked for. They go by `"stat"` in the two maps.
    looks: AtomicUsize,
    /// `None` for a machine that watches nothing.
    watches: Mutex<Option<Arc<Watches>>>,
}

/// Watches like this machine does, but may say that one of the directories
/// could not be.
#[derive(Default)]
pub(crate) struct Watches {
    pub(crate) refused: Mutex<Option<io::ErrorKind>>,
    /// Why it does not open a watch at all, if it does not. Whoever holds this
    /// keeps it from answering that.
    pub(crate) unopened: Mutex<Option<io::ErrorKind>>,
    /// The sets of directories it was asked to watch.
    pub(crate) asked: Mutex<Vec<Vec<PathBuf>>>,
    /// Whoever holds this keeps it from answering.
    pub(crate) answers: Mutex<()>,
    /// To how many of those it was asked for it has answered.
    pub(crate) answered: AtomicUsize,
}

struct Watching(WatchSub, Arc<Watches>);

impl WatchHandle for Watching {
    fn set_dirs(&self, dirs: &[PathBuf]) -> io::Result<()> {
        self.0.set_dirs(dirs)?;
        self.1.asked.lock().unwrap().push(dirs.to_vec());
        drop(self.1.answers.lock());
        let refused = *self.1.refused.lock().unwrap();
        self.1.answered.fetch_add(1, Ordering::SeqCst);
        refused.map_or(Ok(()), |why| Err(why.into()))
    }
}

impl MuteHost {
    pub(crate) fn new(id: HostId) -> Arc<Self> {
        Arc::new(MuteHost {
            id,
            machine: LocalHost::shared(),
            silent: Mutex::default(),
            meanwhile: Mutex::default(),
            asked: Mutex::default(),
            looks: AtomicUsize::new(0),
            watches: Mutex::default(),
        })
    }

    pub(crate) fn watches(&self, refused: Option<io::ErrorKind>) -> Arc<Watches> {
        let watches = Arc::new(Watches::default());
        *watches.refused.lock().unwrap() = refused;
        *self.watches.lock().unwrap() = Some(watches.clone());
        watches
    }

    pub(crate) fn stay_silent(&self, change: &'static str, nth: usize, silent: Silent) {
        self.silent.lock().unwrap().insert((change, nth), silent);
    }

    pub(crate) fn meanwhile(
        &self,
        change: &'static str,
        nth: usize,
        done: impl FnOnce() + Send + 'static,
    ) {
        let done = Box::new(done);
        self.meanwhile.lock().unwrap().insert((change, nth), done);
    }

    /// Lets the others go first, and tells what becomes of the change.
    fn fate(&self, change: &'static str, nth: usize) -> Option<Silent> {
        let done = self.meanwhile.lock().unwrap().remove(&(change, nth));
        if let Some(done) = done {
            done();
        }
        self.silent.lock().unwrap().get(&(change, nth)).copied()
    }

    pub(crate) fn asked(&self) -> Vec<&'static str> {
        self.asked.lock().unwrap().clone()
    }

    fn change<T>(&self, what: &'static str, make: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            asked.push(what);
            asked.iter().filter(|asked| **asked == what).count() - 1
        };
        match self.fate(what, nth) {
            None => return make(),
            Some(Silent::Refused) => return Err(io::ErrorKind::PermissionDenied.into()),
            Some(Silent::Made) => drop(make()?),
            Some(Silent::NotMade) => {}
        }
        let late = io::Error::new(io::ErrorKind::TimedOut, "no answer");
        Err(Unanswered::error(late))
    }
}

impl Host for MuteHost {
    fn id(&self) -> HostId {
        self.id
    }

    fn separator(&self) -> char {
        self.machine.separator()
    }

    fn is_absolute(&self, p: &Path) -> bool {
        self.machine.is_absolute(p)
    }

    fn read_dir(&self, dir: &Path, root: Option<&Path>) -> io::Result<Vec<Entry>> {
        self.machine.read_dir(dir, root)
    }

    fn stat(&self, p: &Path) -> io::Result<Meta> {
        match self.fate("stat", self.looks.fetch_add(1, Ordering::SeqCst)) {
            None => self.machine.stat(p),
            Some(Silent::Refused) => Err(io::ErrorKind::PermissionDenied.into()),
            // Not `Unanswered`: a look changes nothing.
            Some(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")),
        }
    }

    fn read_file(&self, p: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
        self.machine.read_file(p, max_bytes)
    }

    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.machine.canonicalize(p)
    }

    fn search(
        &self,
        roots: &[PathBuf],
        query: &str,
        limit: usize,
        max_dirs: usize,
        show_hidden: bool,
    ) -> io::Result<Vec<SearchHit>> {
        self.machine
            .search(roots, query, limit, max_dirs, show_hidden)
    }

    fn search_content(
        &self,
        roots: &[PathBuf],
        query: &ContentQuery,
        limits: &ContentLimits,
    ) -> io::Result<ContentResults> {
        self.machine.search_content(roots, query, limits)
    }

    fn write_file(&self, p: &Path, bytes: &[u8]) -> io::Result<Meta> {
        self.change("write", || self.machine.write_file(p, bytes))
    }

    fn create_file_new(&self, p: &Path) -> io::Result<()> {
        self.change("create", || self.machine.create_file_new(p))
    }

    fn create_dir(&self, p: &Path, recursive: bool) -> io::Result<()> {
        self.change("create_dir", || self.machine.create_dir(p, recursive))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.change("rename", || self.machine.rename(from, to))
    }

    fn remove(&self, p: &Path, recursive: bool) -> io::Result<()> {
        self.change("remove", || self.machine.remove(p, recursive))
    }

    fn repo_root(&self, p: &Path) -> io::Result<Option<PathBuf>> {
        self.machine.repo_root(p)
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> io::Result<Output> {
        self.machine.git(cwd, args)
    }

    fn shells(&self) -> io::Result<ShellInventory> {
        self.machine.shells()
    }

    /// Nor does it tell of a change by itself, unless it [`Self::watches`].
    fn watch(&self, dirs: &[PathBuf]) -> io::Result<WatchSub> {
        let Some(watches) = self.watches.lock().unwrap().clone() else {
            return self.machine.watch(&[]);
        };
        if let Some(why) = *watches.unopened.lock().unwrap() {
            return Err(why.into());
        }
        let sub = self.machine.watch(dirs)?;
        let events = sub.events().clone();
        Ok(WatchSub::new(events, Box::new(Watching(sub, watches))))
    }
}
