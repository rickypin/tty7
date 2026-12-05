//! What a pane looked like, kept where the daemon's own death cannot reach it.
//!
//! The replay ring already holds every pane's recent output so a reattaching
//! client can be shown the screen it left. It holds it in this process, which
//! makes it exactly as durable as this process: a crash, a `kill -9`, or a
//! reboot takes the panes and their scrollback together, and the window comes
//! back to a row of blank shells with no trace of what was in them.
//!
//! The planned upgrade path does not lose anything — see `daemon::handoff`,
//! which carries the live ptys and their rings into the new binary without the
//! shells ever noticing. This module is for the paths a handoff cannot cover,
//! where the process does not get to run any code on its way out. It cannot
//! keep the *processes*; nothing written to a file can. It keeps the picture.
//!
//! Consequences of that being the goal:
//!
//! - **The snapshot is periodic, not write-through.** Every pty byte reaching
//!   the disk would be an enormous amount of write amplification to buy a few
//!   seconds of freshness at the tail of a crash. The writer runs on a timer
//!   and skips panes whose ring has not changed.
//! - **It is capped far below the ring.** [`SNAPSHOT_CAP`] keeps what fills a
//!   screen or two, not the ring's whole 8 MiB. The value of scrollback decays
//!   steeply with distance from the bottom, and every byte here is a byte of
//!   someone's terminal sitting on disk.
//! - **It is not asked for.** These bytes include whatever was echoed into the
//!   pane: tokens, `env` output, an agent's transcript. In memory they die
//!   with the daemon; on disk they outlive it, which is the whole point and
//!   also the whole risk. It was a setting once, defaulting to off. That was
//!   wrong about *when* the choice gets made: the moment anyone learns they
//!   wanted this is the moment a daemon has already died, and by then the
//!   switch could only be flipped for next time. A feature that exists to
//!   survive an unscheduled event cannot be opt-in. So the cost is paid for
//!   everyone, and the two bullets below are what keep it small.
//! - **It is dropped as soon as it is meaningless.** A pane that is closed, or
//!   that no workspace refers to any more, has its file removed. Retention is
//!   by relevance, not by calendar: a snapshot of a pane nobody will reopen is
//!   not worth keeping for a month, or for an hour.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::daemon::protocol::WinSize;

/// How much of a pane's ring reaches the disk, per pane.
///
/// A screenful of dense output is on the order of 20 KiB once escape sequences
/// are counted, so this is "the last several screens" rather than "everything".
/// The in-memory ring stays at its own, much larger, cap: this bound is about
/// what is worth persisting, not what is worth keeping while running.
pub const SNAPSHOT_CAP: usize = 256 * 1024;

/// How often the writer looks for panes whose ring has moved.
pub const SNAPSHOT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

const MAGIC: &[u8; 8] = b"TTY7SB\x01\x00";

/// One geometry-homogeneous run of pane output, the unit the replay ring is
/// segmented into: replaying a segment means telling the client the size those
/// bytes were written at, then handing it the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub size: WinSize,
    pub bytes: Vec<u8>,
}

/// Drop bytes from the oldest segments until the total fits `cap`.
///
/// Trimming from the front is what makes a truncated snapshot still make sense:
/// terminal output is only interpretable forwards, so the tail can stand on its
/// own in a way the head cannot. A partially eaten segment keeps its geometry —
/// the bytes that remain were still written at that size.
pub fn trim_to(segments: &mut Vec<Segment>, cap: usize) {
    let total: usize = segments.iter().map(|s| s.bytes.len()).sum();
    let mut over = total.saturating_sub(cap);
    while over > 0 {
        let Some(head) = segments.first_mut() else {
            return;
        };
        let drop = over.min(head.bytes.len());
        head.bytes.drain(..drop);
        over -= drop;
        if !head.bytes.is_empty() {
            continue;
        }
        // The last segment is kept even when it is empty: the ring this feeds
        // back into is defined by always having a tail to append to.
        if segments.len() == 1 {
            return;
        }
        segments.remove(0);
    }
}

pub fn encode(segments: &[Segment], title: Option<&str>) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        MAGIC.len() + 4 + segments.iter().map(|s| s.bytes.len() + 12).sum::<usize>(),
    );
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    for seg in segments {
        out.extend_from_slice(&seg.size.cols.to_le_bytes());
        out.extend_from_slice(&seg.size.rows.to_le_bytes());
        out.extend_from_slice(&seg.size.cell_w.to_le_bytes());
        out.extend_from_slice(&seg.size.cell_h.to_le_bytes());
        out.extend_from_slice(&(seg.bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&seg.bytes);
    }
    // Trailing, so a file with no title is byte-identical to the old format:
    // the old reader stopped after the segments and never checked for a tail,
    // which is also what lets it skip a tail it does not know about.
    if let Some(title) = title {
        out.extend_from_slice(&(title.len() as u32).to_le_bytes());
        out.extend_from_slice(title.as_bytes());
    }
    out
}

/// `None` for anything that is not a snapshot this build wrote.
///
/// A truncated file is the ordinary failure here — the writer renames into
/// place, but a filesystem that reordered the rename against the data, or a
/// half-written file from an older scheme, both land as a short read. There is
/// nothing to salvage and nothing at stake in refusing: the pane comes back
/// blank, which is what it did before this module existed.
pub fn decode(raw: &[u8]) -> Option<(Vec<Segment>, Option<String>)> {
    let mut cur = raw.strip_prefix(MAGIC.as_slice())?;
    let count = u32::from_le_bytes(take(&mut cur, 4)?.try_into().ok()?) as usize;
    let mut segments = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        let cols = u16::from_le_bytes(take(&mut cur, 2)?.try_into().ok()?);
        let rows = u16::from_le_bytes(take(&mut cur, 2)?.try_into().ok()?);
        let cell_w = u16::from_le_bytes(take(&mut cur, 2)?.try_into().ok()?);
        let cell_h = u16::from_le_bytes(take(&mut cur, 2)?.try_into().ok()?);
        let len = u32::from_le_bytes(take(&mut cur, 4)?.try_into().ok()?) as usize;
        let bytes = take(&mut cur, len)?.to_vec();
        segments.push(Segment {
            size: WinSize {
                cols,
                rows,
                cell_w,
                cell_h,
            },
            bytes,
        });
    }
    // A file from before titles were stored ends here; a damaged tail costs
    // only the title, never the screen.
    let title = (|| {
        let len = u32::from_le_bytes(take(&mut cur, 4)?.try_into().ok()?) as usize;
        String::from_utf8(take(&mut cur, len)?.to_vec()).ok()
    })();
    Some((segments, title))
}

fn take<'a>(cur: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if cur.len() < n {
        return None;
    }
    let (head, rest) = cur.split_at(n);
    *cur = rest;
    Some(head)
}

fn dir() -> Option<PathBuf> {
    crate::core::config::config_path("scrollback")
}

fn path_for(pane_id: u64) -> Option<PathBuf> {
    Some(dir()?.join(format!("{pane_id}.bin")))
}

/// The writers' turns, and per pane the mark of the newest screen this
/// process has stored for it.
///
/// Two writers can be at one pane at once: the periodic writer, and a sleep,
/// a shutdown or a restore storing the screen exactly. They staged into the
/// same file (`{pane}.{pid}.tmp`), so the two could interleave in it, and the
/// one renamed first could put the other's half-written bytes in place. In
/// turns they cannot. Each screen also comes with the mark it was taken at,
/// so one taken before another but written after it does not replace it:
/// the periodic writer, slower to its turn, could otherwise put a stale
/// screen over the exact copy a shutdown had just stored.
///
/// The screens are taken before the turn, not in it. Taking one waits on its
/// pane's state, and a pane stuck there would otherwise hold up every write
/// and every forget.
static STORED: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());

/// The turn, whole even if a panic poisoned it: nothing under it can leave
/// the map half-changed.
fn turn() -> std::sync::MutexGuard<'static, BTreeMap<u64, u64>> {
    STORED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Store a pane's screen, taken at `mark`, in place of whatever was stored
/// for it, if `wanted` still says so once it is this caller's turn.
///
/// `None` when `wanted` said no. Otherwise whether this screen, or one taken
/// after it, is what is stored now: a later one already stored is left in
/// place. One taken at the same mark is written again, as before: the file
/// may have gone from under it, and once a pane has its fill of segments, a
/// resize merges the oldest without moving the mark (of two such screens, the
/// one written last stays). A failure is the caller's to report and to try
/// again: nothing stored before is touched by it.
pub fn store(
    pane_id: u64,
    mark: u64,
    segments: &[Segment],
    title: Option<&str>,
    wanted: impl FnOnce() -> bool,
) -> Option<io::Result<()>> {
    let mut stored = turn();
    if !wanted() {
        return None;
    }
    if stored.get(&pane_id).is_some_and(|&newest| newest > mark) {
        return Some(Ok(()));
    }
    let written = match dir() {
        Some(dir) => save_in(&dir, pane_id, segments, title),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "there is no configuration directory to keep it in",
        )),
    };
    if written.is_ok() {
        stored.insert(pane_id, mark);
    }
    Some(written)
}

/// Write one pane's snapshot into `dir`, replacing whatever was there. Only
/// [`store`] calls this outside the tests, in its turn.
///
/// Renamed into place so a reader never sees a half-written file, and mode 0600
/// from creation rather than after the fact — a window in which someone else's
/// terminal output is world-readable is not one worth leaving open.
fn save_in(dir: &Path, pane_id: u64, segments: &[Segment], title: Option<&str>) -> io::Result<()> {
    let context = |what: &str, e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"));
    std::fs::create_dir_all(dir).map_err(|e| context("no scrollback directory", e))?;
    let path = dir.join(format!("{pane_id}.bin"));
    let temp = dir.join(format!("{pane_id}.{}.tmp", std::process::id()));
    if let Err(e) = write_private(&temp, &encode(segments, title)) {
        let _ = std::fs::remove_file(&temp);
        return Err(context("could not stage it", e));
    }
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(context("could not put it in place", e));
    }
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    // Windows inherits the config directory's ACL, which is already per-user.
    std::fs::write(path, bytes)
}

pub fn load(pane_id: u64) -> Option<(Vec<Segment>, Option<String>)> {
    let raw = std::fs::read(path_for(pane_id)?).ok()?;
    match decode(&raw) {
        Some(snapshot) => Some(snapshot),
        None => {
            log::debug!("pane {pane_id}'s stored scrollback is not readable by this build");
            None
        }
    }
}

/// Drop a pane's stored screen.
///
/// In the same turns as [`store`], so a write already under way cannot put
/// the file back after it was dropped: whichever comes second is what stays.
pub fn forget(pane_id: u64) {
    let mut stored = turn();
    stored.remove(&pane_id);
    if let Some(path) = path_for(pane_id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Drop snapshots for panes that nothing refers to any more.
///
/// Called with whether a pane id is one something can still ask to see again.
/// A file outside it belongs to a pane that was closed, or that lived in a
/// workspace since deleted; either way nobody can ask to restore it, so
/// keeping it is only a way to leave terminal output on disk indefinitely.
///
/// `keep` is asked in this caller's turn, after every write before it, so a
/// caller that asks its registry there keeps a pane started since it drew up
/// its list, and the screen that pane has stored. A restored pane stores its
/// screen as soon as it runs, and its window's tree names it rather than its
/// predecessor from then on.
pub fn sweep(keep: impl Fn(u64) -> bool) {
    let mut stored = turn();
    stored.retain(|id, _| keep(*id));
    let Some(dir) = dir() else {
        return;
    };
    sweep_in(&dir, keep);
}

fn sweep_in(dir: &Path, keep: impl Fn(u64) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(id) = name
            .strip_suffix(".bin")
            .and_then(|stem| stem.parse::<u64>().ok())
        else {
            continue;
        };
        if !keep(id) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cols: u16, rows: u16) -> WinSize {
        WinSize {
            cols,
            rows,
            cell_w: 8,
            cell_h: 17,
        }
    }

    fn seg(cols: u16, bytes: &[u8]) -> Segment {
        Segment {
            size: size(cols, 24),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn segments_survive_the_round_trip_with_their_geometry() {
        let segments = vec![seg(80, b"before the resize"), seg(120, b"after it")];
        let decoded = decode(&encode(&segments, None))
            .map(|(s, _)| s)
            .expect("what we wrote is readable");
        assert_eq!(
            decoded, segments,
            "a replayed snapshot has to say which size each run of bytes was written at, \
             or the client rewraps old output to the current width"
        );
    }

    #[test]
    fn a_truncated_or_foreign_file_decodes_to_nothing() {
        let raw = encode(&[seg(80, b"hello")], None);
        assert!(
            decode(&raw[..raw.len() - 2]).is_none(),
            "a short read must not be mistaken for a shorter snapshot"
        );
        assert!(decode(b"").is_none(), "an empty file is not a snapshot");
        assert!(
            decode(b"PLAIN TEXT, NOT OURS").is_none(),
            "only files this scheme wrote are read back"
        );
    }

    #[test]
    fn trimming_keeps_the_tail_and_the_geometry_of_what_it_keeps() {
        let mut segments = vec![seg(80, b"0123456789"), seg(120, b"abcdefghij")];
        trim_to(&mut segments, 12);
        let kept: Vec<u8> = segments.iter().flat_map(|s| s.bytes.clone()).collect();
        assert_eq!(
            kept, b"89abcdefghij",
            "terminal output only reads forwards, so a cap has to eat the head"
        );
        assert_eq!(
            segments[0].size,
            size(80, 24),
            "the bytes left in a partly eaten segment were still written at its size"
        );
    }

    #[test]
    fn trimming_below_one_segment_still_leaves_something_to_replay() {
        let mut segments = vec![seg(80, b"0123456789")];
        trim_to(&mut segments, 0);
        assert_eq!(
            segments.len(),
            1,
            "the ring always has a tail; so does this"
        );
        assert!(segments[0].bytes.is_empty());
    }

    /// What the daemon's writers do, for a screen these tests make up, each
    /// one taken after the last.
    fn save(pane_id: u64, segments: &[Segment], title: Option<&str>) {
        static MARK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mark = MARK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        store(pane_id, mark, segments, title, || true)
            .expect("wanted")
            .expect("the config dir takes the file");
    }

    #[test]
    fn a_screen_that_cannot_be_kept_says_so() {
        let dir = std::env::temp_dir().join(format!("tty7-unwritable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let screen = [seg(80, b"x")];

        // Where the directory would be, a file.
        let blocked = dir.join("not-a-dir");
        std::fs::write(&blocked, b"").unwrap();
        let err = save_in(&blocked.join("scrollback"), 90_006, &screen, None)
            .expect_err("nothing can be made under a file");
        assert!(
            err.to_string().starts_with("no scrollback directory: "),
            "{err}"
        );

        // Where the snapshot would go, a directory: staged, then not put in
        // place, and the staged copy is not left behind.
        let room = dir.join("scrollback");
        std::fs::create_dir_all(room.join("90007.bin").join("in-the-way")).unwrap();
        let err =
            save_in(&room, 90_007, &screen, None).expect_err("a file does not replace a directory");
        assert!(
            err.to_string().starts_with("could not put it in place: "),
            "{err}"
        );
        let left: Vec<_> = std::fs::read_dir(&room)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["90007.bin"], "the staged copy is cleaned up");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A screen taken before another does not replace it, whichever is
    /// written last. One taken at the same mark is written again. A forget
    /// starts the pane over.
    #[test]
    fn an_older_screen_does_not_replace_a_newer_one() {
        pin_config_dir();
        let pane = 90_008;
        let put = |mark, bytes: &[u8]| {
            store(pane, mark, &[seg(80, bytes)], None, || true)
                .expect("wanted")
                .expect("stored")
        };
        let on_disk = || load(pane).map(|(s, _)| s);
        put(5, b"taken second");
        put(4, b"taken first");
        assert_eq!(on_disk(), Some(vec![seg(80, b"taken second")]));
        // What an outside hand can do without the mark moving.
        std::fs::remove_file(path_for(pane).expect("a config dir")).unwrap();
        put(5, b"the same mark, resized");
        assert_eq!(
            on_disk(),
            Some(vec![seg(80, b"the same mark, resized")]),
            "written again"
        );
        forget(pane);
        put(1, b"a pane by that id again");
        assert_eq!(on_disk(), Some(vec![seg(80, b"a pane by that id again")]));
        forget(pane);
    }

    /// A screen that could not be stored says so, and does not count as
    /// stored: one taken before it is still written after it.
    #[test]
    fn a_screen_not_stored_is_not_counted_as_stored() {
        pin_config_dir();
        let pane = 90_010;
        let path = path_for(pane).expect("a config dir");
        // Where the snapshot would go, a directory.
        std::fs::create_dir_all(path.join("in-the-way")).unwrap();
        let err = store(pane, 7, &[seg(80, b"taken second")], None, || true)
            .expect("wanted")
            .expect_err("a file does not replace a directory");
        assert!(
            err.to_string().starts_with("could not put it in place: "),
            "{err}"
        );
        std::fs::remove_dir_all(&path).unwrap();
        store(pane, 6, &[seg(80, b"taken first")], None, || true)
            .expect("wanted")
            .expect("stored");
        assert_eq!(
            load(pane).map(|(s, _)| s),
            Some(vec![seg(80, b"taken first")]),
            "the failed write left nothing that outranks it"
        );
        forget(pane);
    }

    /// A forget waits for a write under way, so the write cannot put the file
    /// back after it: the one that comes second is what stays.
    #[test]
    fn a_forget_waits_for_a_write_under_way() {
        pin_config_dir();
        let pane = 90_009;
        let order = std::sync::Mutex::new(Vec::new());
        let (inside, go) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                store(pane, 1, &[seg(80, b"x")], None, || {
                    inside.send(()).unwrap();
                    // Long enough for the forget below to be waiting.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    order.lock().unwrap().push("writing");
                    true
                })
            });
            go.recv().unwrap();
            forget(pane);
            order.lock().unwrap().push("forgot");
            writer.join().unwrap().expect("wanted").expect("stored");
        });
        assert_eq!(*order.lock().unwrap(), ["writing", "forgot"]);
        assert!(load(pane).is_none(), "the forget came second, so it stands");
    }

    /// The same shared temp directory every other module's tests pin, by the
    /// same name: the override is a process-wide `OnceLock`, so the first
    /// caller decides for all of them and agreeing on the path is what keeps
    /// that harmless.
    fn pin_config_dir() {
        let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        crate::core::config::set_config_dir(dir);
    }

    #[test]
    fn a_stored_screen_comes_back_and_can_be_dropped() {
        pin_config_dir();
        let pane = 90_001;
        save(pane, &[seg(80, b"what the pane had on it")], None);
        assert_eq!(
            load(pane)
                .map(|(s, _)| s)
                .expect("a saved screen is readable"),
            vec![seg(80, b"what the pane had on it")],
        );
        forget(pane);
        assert!(
            load(pane).is_none(),
            "a pane the user closed leaves nothing behind to restore"
        );
    }

    #[test]
    fn saving_twice_replaces_rather_than_appends() {
        pin_config_dir();
        let pane = 90_002;
        save(pane, &[seg(80, b"first")], None);
        save(pane, &[seg(80, b"second")], None);
        assert_eq!(
            load(pane).map(|(s, _)| s).expect("still readable"),
            vec![seg(80, b"second")],
            "each write is the pane's current screen, not another slice of history"
        );
        forget(pane);
    }

    /// In a directory of its own: a sweep of the shared one deletes every
    /// other test's snapshot mid-test, which is how `saving_twice_…` flaked.
    #[test]
    fn the_sweep_keeps_only_panes_something_can_still_ask_for() {
        let dir = std::env::temp_dir().join(format!("tty7-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, dropped) = (90_003, 90_004);
        for id in [kept, dropped] {
            std::fs::write(
                dir.join(format!("{id}.bin")),
                encode(&[seg(80, b"x")], None),
            )
            .unwrap();
        }
        sweep_in(&dir, |id| id == kept);
        let left = |id: u64| dir.join(format!("{id}.bin")).exists();
        assert!(left(kept), "a pane a tree still names is restorable");
        assert!(
            !left(dropped),
            "nobody can ask to restore a pane no tree refers to, so its output must not sit on disk"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_stored_screen_is_not_readable_by_anyone_else() {
        use std::os::unix::fs::PermissionsExt as _;
        pin_config_dir();
        let pane = 90_005;
        save(pane, &[seg(80, b"a token someone echoed")], None);
        let mode = std::fs::metadata(path_for(pane).expect("a path under the config dir"))
            .expect("the file exists")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "this file is a copy of someone's terminal; group and other get nothing"
        );
        forget(pane);
    }

    #[test]
    fn the_title_rides_the_snapshot() {
        let segments = vec![seg(80, b"a screenful")];
        let (decoded, title) = decode(&encode(&segments, Some("✳ fixing the switcher")))
            .expect("what we wrote is readable");
        assert_eq!(decoded, segments);
        assert_eq!(
            title.as_deref(),
            Some("✳ fixing the switcher"),
            "the OSC bytes that set the title were trimmed out of the ring long ago; \
             the snapshot has to carry the title itself or a restored pane comes back \
             under the default name"
        );
    }

    #[test]
    fn a_snapshot_without_a_title_still_decodes() {
        // A file written before titles were stored ends right after its
        // segments; it must read back whole, just untitled.
        let segments = vec![seg(80, b"an old file")];
        let (decoded, title) = decode(&encode(&segments, None)).expect("still a valid snapshot");
        assert_eq!(decoded, segments);
        assert_eq!(title, None);
    }

    #[test]
    fn an_empty_snapshot_round_trips() {
        assert_eq!(
            decode(&encode(&[], None))
                .map(|(s, _)| s)
                .expect("still a valid snapshot"),
            Vec::new(),
            "a pane that has printed nothing is not a corrupt file"
        );
    }
}
