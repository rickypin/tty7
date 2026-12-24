//! Whether a path a pane printed actually exists — which no pane can say on
//! the spot.
//!
//! A pane whose paths live on another machine pays a round trip for the
//! answer, and the mouse event that wanted it is long gone by the time it
//! lands. A path on this machine is a system call away, but on a network mount
//! that has gone that call does not come back, so the mouse event cannot wait
//! for it either. So a pane keeps this cache. A lookup either finds a recorded
//! answer or reports [`Probe::Unknown`](super::search::Probe::Unknown) and
//! remembers the path as wanted; the view then asks for everything wanted and
//! files the replies here, so the *next* hover — a mouse-move away — is a hit.
//!
//! What a remote host said is kept until the pane's host changes. This
//! machine is asked again: see [`LinkProbeCache::probe_here`].
//!
//! Answers are kept per host, because two hosts can disagree about the same
//! absolute path, and dropped whenever the pane's host changes underneath
//! them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ui::host_ops::HostId;

use super::search::Probe;

/// What a host said about one path. A directory is kept apart from a file
/// because a token carrying a line number can only be answered by a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Existence {
    File,
    Dir,
    Missing,
}

impl Existence {
    fn answers(self, require_file: bool) -> Probe {
        match (self, require_file) {
            (Existence::File, _) => Probe::Hit { is_dir: false },
            (Existence::Dir, false) => Probe::Hit { is_dir: true },
            (Existence::Dir, true) | (Existence::Missing, _) => Probe::Miss,
        }
    }
}

/// How many answers one pane keeps. Every hover over a path-shaped word adds
/// at most a handful, and the whole point is to answer the *next* mouse event,
/// so the working set is tiny; the cap only exists so a pane printing
/// thousands of distinct paths cannot grow this without bound.
const MAX_ANSWERS: usize = 512;

/// How long an answer about this machine's own disk goes unquestioned. Looking
/// is cheap here, and a pane is where files come and go.
const FRESH_FOR: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct LinkProbeCache {
    host: Option<HostId>,
    answers: HashMap<PathBuf, (Existence, Instant)>,
    /// Paths a lookup wanted and could not answer. Drained by the view, which
    /// turns them into one host call.
    wanted: HashSet<PathBuf>,
    /// Paths already out with the host, so a hover repeated every mouse-move
    /// asks once rather than once per frame.
    in_flight: HashSet<PathBuf>,
    /// What [`Self::probe_here`] knew before this is not good enough for it.
    insisting: Option<Instant>,
    /// Whether a lookup since [`Self::insist`] got no answer.
    unanswered: bool,
}

impl LinkProbeCache {
    /// Whether what is in here is about `host`.
    pub fn is_about(&self, host: HostId) -> bool {
        self.host == Some(host)
    }

    /// Points the cache at `host`, clearing it if that is not the host the
    /// answers came from. Answers about one machine say nothing about another.
    pub fn retarget(&mut self, host: HostId) {
        if self.host == Some(host) {
            return;
        }
        self.host = Some(host);
        self.answers.clear();
        self.wanted.clear();
        self.in_flight.clear();
    }

    /// The cached answer for `path`, recording it as wanted when there is none.
    pub fn probe(&mut self, path: &Path, require_file: bool) -> Probe {
        if let Some((known, _)) = self.answers.get(path) {
            return known.answers(require_file);
        }
        if !self.in_flight.contains(path) {
            self.wanted.insert(path.to_path_buf());
        }
        Probe::Unknown
    }

    /// The same for a path on this machine. An answer older than [`FRESH_FOR`]
    /// is wanted again, and used until the new one is here, so that the
    /// underline stays on under a moving pointer; a lookup that
    /// [insists](Self::insist) goes without it.
    pub fn probe_here(&mut self, path: &Path, require_file: bool) -> Probe {
        let known = self.answers.get(path).copied();
        let fresh = known.is_some_and(|(_, at)| match self.insisting {
            Some(since) => at >= since,
            None => at.elapsed() < FRESH_FOR,
        });
        if !fresh && !self.in_flight.contains(path) {
            self.wanted.insert(path.to_path_buf());
        }
        match known {
            Some((known, _)) if fresh || self.insisting.is_none() => known.answers(require_file),
            _ => {
                self.unanswered = true;
                Probe::Unknown
            }
        }
    }

    /// Starts a lookup that takes no answer from before `since`, or ends it.
    /// Says whether the one that ends here went without an answer it wanted.
    pub fn insist(&mut self, since: Option<Instant>) -> bool {
        self.insisting = since;
        std::mem::take(&mut self.unanswered)
    }

    /// Whether an answer is still to come.
    pub fn is_waiting(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Takes back a path [`Self::take_wanted`] gave out that could not be
    /// asked about after all, so that a later lookup wants it again.
    pub fn not_asked(&mut self, path: &Path) {
        self.in_flight.remove(path);
    }

    /// The paths to ask the host about, moved into the in-flight set so the
    /// next lookup does not ask for them again.
    pub fn take_wanted(&mut self) -> Vec<PathBuf> {
        let wanted: Vec<PathBuf> = self.wanted.drain().collect();
        self.in_flight.extend(wanted.iter().cloned());
        wanted
    }

    /// Files what the host said. Returns whether anything the cache did not
    /// already know came back — a caller that re-resolves on every answer
    /// would otherwise repaint for replies that change nothing.
    pub fn land(&mut self, answers: Vec<(PathBuf, Existence)>) -> bool {
        let now = Instant::now();
        self.land_here(answers.into_iter().map(|(p, e)| (p, e, now)).collect())
    }

    /// The same for paths on this machine, each with when it was looked for:
    /// what was there then may be gone by the time the answer is here.
    pub fn land_here(&mut self, answers: Vec<(PathBuf, Existence, Instant)>) -> bool {
        let mut news = false;
        for (path, existence, at) in answers {
            self.in_flight.remove(&path);
            let before = self.answers.insert(path, (existence, at));
            news |= before.map(|(before, _)| before) != Some(existence);
        }
        // Cheaper than tracking use order, and correct for the same reason the
        // cap is generous: what a hover needs was written microseconds ago, so
        // starting over costs one more round trip at worst.
        if self.answers.len() > MAX_ANSWERS {
            self.answers.clear();
        }
        news
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> HostId {
        HostId::LOCAL
    }

    #[test]
    fn an_unknown_path_is_asked_for_once() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());

        assert_eq!(cache.probe(Path::new("/a/b.rs"), true), Probe::Unknown);
        assert_eq!(cache.take_wanted(), vec![PathBuf::from("/a/b.rs")]);

        // Still unknown, but already out with the host — asking again would
        // put one call per frame on the wire for as long as the mouse rests.
        assert_eq!(cache.probe(Path::new("/a/b.rs"), true), Probe::Unknown);
        assert!(cache.take_wanted().is_empty());
    }

    #[test]
    fn a_directory_cannot_answer_a_token_carrying_a_line_number() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());
        cache.land(vec![(PathBuf::from("/a/logs"), Existence::Dir)]);

        assert_eq!(
            cache.probe(Path::new("/a/logs"), false),
            Probe::Hit { is_dir: true }
        );
        assert_eq!(cache.probe(Path::new("/a/logs"), true), Probe::Miss);
    }

    #[test]
    fn a_miss_is_an_answer_and_is_not_asked_for_again() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());
        cache.land(vec![(PathBuf::from("/a/nope"), Existence::Missing)]);

        assert_eq!(cache.probe(Path::new("/a/nope"), false), Probe::Miss);
        assert!(cache.take_wanted().is_empty());
    }

    #[test]
    fn landing_reports_only_answers_that_change_something() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());

        assert!(cache.land(vec![(PathBuf::from("/a/b.rs"), Existence::File)]));
        assert!(!cache.land(vec![(PathBuf::from("/a/b.rs"), Existence::File)]));
        assert!(cache.land(vec![(PathBuf::from("/a/b.rs"), Existence::Missing)]));
    }

    /// A click is about what is there when it lands, so a look that was under
    /// way by then does not do, however new its answer is.
    #[test]
    fn a_click_takes_no_answer_from_before_it() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());
        let path = Path::new("/a/b.rs");
        let hit = Probe::Hit { is_dir: false };
        let asked = |cache: &mut LinkProbeCache| cache.take_wanted() == [path.to_path_buf()];
        let land = |cache: &mut LinkProbeCache, there, looked| {
            cache.land_here(vec![(path.to_path_buf(), there, looked)])
        };
        let clicked = Instant::now();
        let before = clicked - Duration::from_millis(1);
        assert_eq!(cache.probe_here(path, false), Probe::Unknown);
        assert!(asked(&mut cache));
        land(&mut cache, Existence::Missing, before);
        assert_eq!(cache.probe_here(path, false), Probe::Miss);
        assert!(!asked(&mut cache), "the pointer is fine with it");

        cache.insist(Some(clicked));
        assert_eq!(cache.probe_here(path, false), Probe::Unknown);
        assert!(asked(&mut cache));
        land(&mut cache, Existence::Missing, before);
        assert_eq!(cache.probe_here(path, false), Probe::Unknown);
        assert!(asked(&mut cache), "that one does not say");
        land(&mut cache, Existence::File, clicked);
        assert_eq!(cache.probe_here(path, false), hit);
        assert!(cache.insist(None), "it had to go without at first");
        assert!(!cache.insist(None));
    }

    #[test]
    fn answers_do_not_survive_a_change_of_host() {
        let mut cache = LinkProbeCache::default();
        cache.retarget(local());
        cache.land(vec![(PathBuf::from("/etc/hosts"), Existence::File)]);
        assert_eq!(
            cache.probe(Path::new("/etc/hosts"), false),
            Probe::Hit { is_dir: false }
        );

        cache.retarget(HostId::from_connection_key("ssh-direct:me@box:22"));
        assert_eq!(cache.probe(Path::new("/etc/hosts"), false), Probe::Unknown);
    }
}
