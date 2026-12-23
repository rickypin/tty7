//! Optional bounded local history for virtual agent sessions.
//!
//! Off by default. When enabled, each session keeps a private JSONL file under
//! `<config>/agent-session-history/`: normalized event entries only, already
//! sanitized and clipped by the shared session rules. Raw payloads, full
//! transcripts, environment variables, summaries, and machine-tree fields are
//! never written. Files are per-session bounded by count and bytes, globally
//! bounded, and cleaned up with the summary lifecycle (dismiss, workspace
//! removal, session TTL, orphaned files at daemon recovery). The directory is
//! mode 0700 and files are written atomically with mode 0600.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::core::agent_session::{
    AgentSessionId, AgentSessionLogEntry, MAX_AGENT_SESSION_LOG_ENTRIES,
    normalize_agent_session_event,
};
use crate::core::regular_file;

pub const HISTORY_DIR_NAME: &str = "agent-session-history";
pub const HISTORY_FILE_SUFFIX: &str = ".jsonl";

pub const DEFAULT_HISTORY_MAX_ENTRIES: usize = MAX_AGENT_SESSION_LOG_ENTRIES;
pub const MIN_HISTORY_MAX_ENTRIES: usize = 1;
pub const MAX_HISTORY_MAX_ENTRIES: usize = 1_000;

pub const DEFAULT_HISTORY_MAX_BYTES_PER_SESSION: usize = 64 * 1024;
pub const MIN_HISTORY_MAX_BYTES_PER_SESSION: usize = 1024;
pub const MAX_HISTORY_MAX_BYTES_PER_SESSION: usize = 1024 * 1024;

pub const DEFAULT_HISTORY_MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_HISTORY_MAX_TOTAL_BYTES: usize = 4 * 1024;
pub const MAX_HISTORY_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

pub const DEFAULT_HISTORY_TTL_SECS: u64 = 86_400;
pub const MIN_HISTORY_TTL_SECS: u64 = 60;
pub const MAX_HISTORY_TTL_SECS: u64 = 7 * 86_400;

pub fn clamp_history_max_entries(value: u64) -> usize {
    (value.clamp(
        MIN_HISTORY_MAX_ENTRIES as u64,
        MAX_HISTORY_MAX_ENTRIES as u64,
    )) as usize
}

pub fn clamp_history_max_bytes_per_session(value: u64) -> usize {
    value.clamp(
        MIN_HISTORY_MAX_BYTES_PER_SESSION as u64,
        MAX_HISTORY_MAX_BYTES_PER_SESSION as u64,
    ) as usize
}

pub fn clamp_history_max_total_bytes(value: u64) -> usize {
    value.clamp(
        MIN_HISTORY_MAX_TOTAL_BYTES as u64,
        MAX_HISTORY_MAX_TOTAL_BYTES as u64,
    ) as usize
}

pub fn clamp_history_ttl_secs(value: u64) -> u64 {
    value.clamp(MIN_HISTORY_TTL_SECS, MAX_HISTORY_TTL_SECS)
}

/// Effective local-history settings after clamping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionHistorySettings {
    pub enabled: bool,
    pub max_entries: usize,
    pub max_bytes_per_session: usize,
    pub max_total_bytes: usize,
    pub ttl_ms: u64,
}

impl Default for AgentSessionHistorySettings {
    fn default() -> Self {
        Self::disabled()
    }
}

impl AgentSessionHistorySettings {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            max_entries: DEFAULT_HISTORY_MAX_ENTRIES,
            max_bytes_per_session: DEFAULT_HISTORY_MAX_BYTES_PER_SESSION,
            max_total_bytes: DEFAULT_HISTORY_MAX_TOTAL_BYTES,
            ttl_ms: DEFAULT_HISTORY_TTL_SECS * 1000,
        }
    }

    pub fn from_values(
        enabled: bool,
        max_entries: u64,
        max_bytes_per_session: u64,
        max_total_bytes: u64,
        ttl_secs: u64,
    ) -> Self {
        let max_bytes_per_session = clamp_history_max_bytes_per_session(max_bytes_per_session);
        let max_total_bytes =
            clamp_history_max_total_bytes(max_total_bytes).max(max_bytes_per_session);
        Self {
            enabled,
            max_entries: clamp_history_max_entries(max_entries),
            max_bytes_per_session,
            max_total_bytes,
            ttl_ms: clamp_history_ttl_secs(ttl_secs).saturating_mul(1000),
        }
    }
}

/// Lifecycle state supplied to history cleanup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSessionHistoryState {
    Active,
    Terminal { since_ms: u64 },
}

/// File-backed local history store. Safe for concurrent callers in this
/// process: every read/write/cleanup is serialized by one lock and each file
/// is replaced atomically.
#[derive(Clone, Debug)]
pub struct AgentSessionHistoryStore {
    dir: PathBuf,
    settings: AgentSessionHistorySettings,
}

static HISTORY_LOCK: Mutex<()> = Mutex::new(());

fn turn() -> std::sync::MutexGuard<'static, ()> {
    HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl AgentSessionHistoryStore {
    pub fn new(dir: PathBuf, settings: AgentSessionHistorySettings) -> Self {
        Self { dir, settings }
    }

    pub fn settings(&self) -> &AgentSessionHistorySettings {
        &self.settings
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, id: AgentSessionId) -> PathBuf {
        history_path_in(&self.dir, id)
    }

    fn check_dir(&self) -> io::Result<bool> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "agent session history path is not a private directory",
                    ));
                }
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn ensure_dir(&self) -> io::Result<()> {
        if !self.check_dir()? {
            std::fs::create_dir_all(&self.dir)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    /// Atomically replace one session's history with the newest bounded subset
    /// of `entries`, then enforce the global byte cap.
    pub fn write_session(
        &self,
        id: AgentSessionId,
        entries: &[AgentSessionLogEntry],
    ) -> io::Result<()> {
        if !self.settings.enabled {
            return Ok(());
        }
        let _guard = turn();
        self.write_locked(id, entries)
    }

    fn write_locked(&self, id: AgentSessionId, entries: &[AgentSessionLogEntry]) -> io::Result<()> {
        let bytes = encode_entries(&self.settings, entries);
        if bytes.is_empty() {
            if !self.check_dir()? {
                return Ok(());
            }
            let path = self.path_for(id);
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            self.trim_global_locked()?;
            return Ok(());
        }
        self.ensure_dir()?;
        let path = self.path_for(id);
        let tmp = self
            .dir
            .join(format!(".{}.{}.tmp", id, uuid::Uuid::new_v4()));
        let staged = (|| -> io::Result<()> {
            use std::io::Write as _;
            let mut open = std::fs::OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                open.mode(0o600);
            }
            let mut file = open.open(&tmp)?;
            file.write_all(&bytes)?;
            file.flush()?;
            let _ = file.sync_all();
            drop(file);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            std::fs::rename(&tmp, &path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(())
        })();
        if staged.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        staged?;
        self.trim_global_locked()?;
        Ok(())
    }

    /// Read a session's retained entries oldest to newest. Missing or
    /// non-regular files read as empty; malformed lines are skipped.
    pub fn read_session(&self, id: AgentSessionId) -> io::Result<Vec<AgentSessionLogEntry>> {
        let _guard = turn();
        if !self.check_dir()? {
            return Ok(Vec::new());
        }
        let path = self.path_for(id);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "agent session history entry is not a regular file",
            ));
        }
        if meta.len() > self.settings.max_bytes_per_session as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "agent session history file exceeds the configured cap",
            ));
        }
        let bytes = regular_file::read(&path, self.settings.max_bytes_per_session as u64)?;
        let mut out = Vec::new();
        for line in bytes.split(|b| *b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(mut entry) = serde_json::from_slice::<AgentSessionLogEntry>(line) else {
                continue;
            };
            entry.event = normalize_agent_session_event(&entry.event);
            out.push(entry);
        }
        Ok(out)
    }

    pub fn remove_session(&self, id: AgentSessionId) {
        let _guard = turn();
        if !matches!(self.check_dir(), Ok(true)) {
            return;
        }
        let _ = std::fs::remove_file(self.path_for(id));
    }

    /// Remove orphaned files and terminal-session history past its TTL,
    /// then enforce the global size cap.
    pub fn sweep(&self, states: &HashMap<AgentSessionId, AgentSessionHistoryState>, now_ms: u64) {
        let _guard = turn();
        if !matches!(self.check_dir(), Ok(true)) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let ttl_ms = self.settings.ttl_ms;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(stem) = name.strip_suffix(HISTORY_FILE_SUFFIX) else {
                continue;
            };
            let Ok(id) = stem.parse::<AgentSessionId>() else {
                continue;
            };
            let remove = match states.get(&id) {
                None => true,
                Some(AgentSessionHistoryState::Active) => false,
                Some(AgentSessionHistoryState::Terminal { since_ms }) => {
                    let last_at =
                        last_entry_at_ms(&path, self.settings.max_bytes_per_session as u64)
                            .unwrap_or(*since_ms);
                    let reference = (*since_ms).max(last_at);
                    now_ms >= reference.saturating_add(ttl_ms)
                }
            };
            if remove {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = self.trim_global_locked();
    }

    /// Total bytes currently held in recognized history files.
    pub fn bytes_on_disk(&self) -> u64 {
        let _guard = turn();
        if !matches!(self.check_dir(), Ok(true)) {
            return 0;
        }
        history_files(&self.dir)
            .into_iter()
            .filter_map(|(_, size, _)| Some(size))
            .sum()
    }

    fn trim_global_locked(&self) -> io::Result<()> {
        let cap = self.settings.max_total_bytes as u64;
        let mut files = history_files(&self.dir);
        let mut total: u64 = files.iter().map(|(_, size, _)| *size).sum();
        if total <= cap {
            return Ok(());
        }
        files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        for (path, size, _) in files {
            if total <= cap {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(size);
            }
        }
        Ok(())
    }
}

/// Canonical path for one session's history file. The id is a UUID, so the
/// file name cannot escape the directory.
pub fn history_path_in(dir: &Path, id: AgentSessionId) -> PathBuf {
    dir.join(format!("{id}{HISTORY_FILE_SUFFIX}"))
}

/// Read a session's local history straight from the config directory without
/// going through the daemon or any remote link.
pub fn read_local_history(
    dir: &Path,
    id: AgentSessionId,
    settings: AgentSessionHistorySettings,
) -> io::Result<Vec<AgentSessionLogEntry>> {
    AgentSessionHistoryStore::new(dir.to_path_buf(), settings).read_session(id)
}

fn encode_entries(
    settings: &AgentSessionHistorySettings,
    entries: &[AgentSessionLogEntry],
) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    for entry in entries.iter().rev() {
        if lines.len() >= settings.max_entries {
            break;
        }
        let Ok(mut line) = serde_json::to_vec(entry) else {
            continue;
        };
        line.push(b'\n');
        if line.len() > settings.max_bytes_per_session {
            continue;
        }
        if total.saturating_add(line.len()) > settings.max_bytes_per_session {
            break;
        }
        total += line.len();
        lines.push(line);
    }
    lines.reverse();
    let mut out = Vec::with_capacity(total);
    for line in lines {
        out.extend_from_slice(&line);
    }
    out
}

fn last_entry_at_ms(path: &Path, max_bytes: u64) -> Option<u64> {
    let bytes = regular_file::read(path, max_bytes).ok()?;
    bytes
        .split(|b| *b == b'\n')
        .rev()
        .find(|line| line.iter().any(|b| !b.is_ascii_whitespace()))
        .and_then(|line| serde_json::from_slice::<AgentSessionLogEntry>(line).ok())
        .map(|entry| entry.at_ms)
}

fn history_files(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(stem) = name.strip_suffix(HISTORY_FILE_SUFFIX) else {
            continue;
        };
        if stem.parse::<AgentSessionId>().is_err() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        out.push((entry.path(), meta.len(), modified));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::{
        ActivityPhase, AgentSessionEventKind, SessionOutcome, WaitingKind,
    };
    use std::sync::Arc;

    fn settings() -> AgentSessionHistorySettings {
        AgentSessionHistorySettings::from_values(true, 200, 64 * 1024, 4 * 1024 * 1024, 3600)
    }

    fn entry(seq: u64, event: AgentSessionEventKind) -> AgentSessionLogEntry {
        AgentSessionLogEntry {
            seq,
            at_ms: seq * 1000,
            event,
        }
    }

    fn sample(id: u64) -> AgentSessionId {
        format!("00000000-0000-4000-8000-{id:012x}")
            .parse()
            .unwrap()
    }

    #[test]
    fn settings_clamp_every_bound_and_default_is_disabled() {
        let default = AgentSessionHistorySettings::default();
        assert!(!default.enabled);
        assert_eq!(default.max_entries, 200);
        assert_eq!(default.max_bytes_per_session, 64 * 1024);
        assert_eq!(default.max_total_bytes, 4 * 1024 * 1024);
        assert_eq!(default.ttl_ms, 86_400_000);

        let clamped = AgentSessionHistorySettings::from_values(true, 0, 0, 0, 0);
        assert_eq!(clamped.max_entries, MIN_HISTORY_MAX_ENTRIES);
        assert_eq!(
            clamped.max_bytes_per_session,
            MIN_HISTORY_MAX_BYTES_PER_SESSION
        );
        assert_eq!(
            clamped.max_total_bytes,
            MIN_HISTORY_MAX_BYTES_PER_SESSION.max(MIN_HISTORY_MAX_TOTAL_BYTES)
        );
        assert_eq!(clamped.ttl_ms, MIN_HISTORY_TTL_SECS * 1000);

        let clamped =
            AgentSessionHistorySettings::from_values(true, u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(clamped.max_entries, MAX_HISTORY_MAX_ENTRIES);
        assert_eq!(
            clamped.max_bytes_per_session,
            MAX_HISTORY_MAX_BYTES_PER_SESSION
        );
        assert_eq!(clamped.max_total_bytes, MAX_HISTORY_MAX_TOTAL_BYTES);
        assert_eq!(clamped.ttl_ms, MAX_HISTORY_TTL_SECS * 1000);

        // Global cap never drops below the per-session cap.
        let floor = AgentSessionHistorySettings::from_values(true, 10, 64 * 1024, 4 * 1024, 60);
        assert_eq!(floor.max_total_bytes, 64 * 1024);
    }

    #[test]
    fn writes_are_private_bounded_and_read_back_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let history_dir = dir.path().join(HISTORY_DIR_NAME);
        let store = AgentSessionHistoryStore::new(
            history_dir.clone(),
            AgentSessionHistorySettings::from_values(true, 3, 64 * 1024, 1024 * 1024, 3600),
        );
        let id = sample(1);
        let entries = vec![
            entry(1, AgentSessionEventKind::Start),
            entry(
                2,
                AgentSessionEventKind::Prompt {
                    text: "hello".into(),
                },
            ),
            entry(
                3,
                AgentSessionEventKind::Activity {
                    phase: ActivityPhase::Start,
                    tool: Some("Bash".into()),
                    summary: "cargo test".into(),
                    call: None,
                },
            ),
            entry(
                4,
                AgentSessionEventKind::Reply {
                    text: "done".into(),
                },
            ),
        ];
        store.write_session(id, &entries).unwrap();
        let read = store.read_session(id).unwrap();
        assert_eq!(
            read.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![2, 3, 4],
            "newest max_entries survive"
        );
        assert_eq!(
            read[0].event,
            AgentSessionEventKind::Prompt {
                text: "hello".into()
            }
        );
        assert_eq!(
            store.bytes_on_disk(),
            std::fs::metadata(store.path_for(id)).unwrap().len()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = std::fs::metadata(&history_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = std::fs::metadata(store.path_for(id))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "history dir is private");
            assert_eq!(file_mode, 0o600, "history file is private");
        }
        let temps: Vec<_> = std::fs::read_dir(&history_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(temps.is_empty(), "atomic write leaves no temp files");
    }

    #[test]
    fn per_session_byte_cap_keeps_the_newest_fitting_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentSessionHistoryStore::new(
            dir.path().join(HISTORY_DIR_NAME),
            AgentSessionHistorySettings::from_values(true, 100, 1024, 8192, 3600),
        );
        let id = sample(2);
        let mut entries = Vec::new();
        for seq in 1..=20 {
            entries.push(entry(
                seq,
                AgentSessionEventKind::Prompt {
                    text: format!("{}", "x".repeat(100)),
                },
            ));
        }
        store.write_session(id, &entries).unwrap();
        let bytes = std::fs::metadata(store.path_for(id)).unwrap().len();
        assert!(bytes <= 1024, "file was {bytes} bytes");
        let read = store.read_session(id).unwrap();
        assert!(!read.is_empty());
        assert_eq!(read.last().unwrap().seq, 20);
        assert!(read.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    #[test]
    fn global_cap_evicts_oldest_files_and_ttl_sweep_removes_terminal_history() {
        let dir = tempfile::tempdir().unwrap();
        let history_dir = dir.path().join(HISTORY_DIR_NAME);
        // 2 KiB per session, 4 KiB global: room for two sessions.
        let store = AgentSessionHistoryStore::new(
            history_dir.clone(),
            AgentSessionHistorySettings::from_values(true, 100, 2048, 4096, 3600),
        );
        let one = sample(10);
        let two = sample(11);
        let three = sample(12);
        let big = |text: &str| {
            vec![entry(
                1,
                AgentSessionEventKind::Reply {
                    text: text.to_string(),
                },
            )]
        };
        store.write_session(one, &big(&"a".repeat(1400))).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.write_session(two, &big(&"b".repeat(1400))).unwrap();
        assert_eq!(store.bytes_on_disk() <= 4096, true);
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.write_session(three, &big(&"c".repeat(1400))).unwrap();
        assert!(store.bytes_on_disk() <= 4096);
        assert!(
            !store.path_for(one).exists(),
            "oldest session evicted globally"
        );
        assert!(store.path_for(two).exists());
        assert!(store.path_for(three).exists());

        let mut states = HashMap::new();
        states.insert(one, AgentSessionHistoryState::Active);
        states.insert(two, AgentSessionHistoryState::Terminal { since_ms: 1000 });
        states.insert(three, AgentSessionHistoryState::Active);
        // Orphan: no summary state.
        store.write_session(sample(99), &big("orphan")).unwrap();
        store.sweep(&states, 1000 + 3_600_000 - 1);
        assert!(store.path_for(two).exists(), "TTL not elapsed yet");
        assert!(!store.path_for(sample(99)).exists(), "orphan removed");
        store.sweep(&states, 1000 + 3_600_000);
        assert!(
            !store.path_for(two).exists(),
            "terminal history expired at TTL"
        );
        assert!(
            store.path_for(three).exists(),
            "active history never TTL-expires"
        );

        // Dismissal/removal deletes the file.
        store.remove_session(three);
        assert!(!store.path_for(three).exists());
        assert_eq!(store.read_session(three).unwrap(), Vec::new());
    }

    #[test]
    fn entries_are_normalized_and_no_unknown_payload_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let store = AgentSessionHistoryStore::new(dir.path().join(HISTORY_DIR_NAME), settings());
        let id = sample(20);
        let entries = vec![
            entry(
                1,
                AgentSessionEventKind::Waiting {
                    kind: WaitingKind::Permission,
                    summary: Some("Allow Bash?\x1b[31m".into()),
                    request_id: Some("req-1".into()),
                },
            ),
            entry(
                2,
                AgentSessionEventKind::Error {
                    message: "boom\nmore".into(),
                },
            ),
            entry(
                3,
                AgentSessionEventKind::End {
                    outcome: SessionOutcome::Failed,
                },
            ),
        ];
        store.write_session(id, &entries).unwrap();
        let raw = std::fs::read_to_string(store.path_for(id)).unwrap();
        assert!(raw.contains("\"waiting\""));
        assert!(!raw.contains("\u{1b}"));
        for forbidden in ["SECRET", "TOKEN", "transcript", "machine", "api_key"] {
            assert!(!raw.contains(forbidden), "{raw}");
        }
        let read = store.read_session(id).unwrap();
        assert_eq!(read.len(), 3);
        assert_eq!(
            read[2].event,
            AgentSessionEventKind::End {
                outcome: SessionOutcome::Failed
            }
        );
    }

    #[test]
    fn read_rejects_symlink_or_oversized_files_and_skips_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let history_dir = dir.path().join(HISTORY_DIR_NAME);
        let store = AgentSessionHistoryStore::new(
            history_dir.clone(),
            AgentSessionHistorySettings::from_values(true, 10, 1024, 8192, 3600),
        );
        let id = sample(30);
        store
            .write_session(id, &[entry(1, AgentSessionEventKind::Start)])
            .unwrap();
        // Append a malformed line: still readable, bad line skipped.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(store.path_for(id))
                .unwrap();
            f.write_all(b"not json\n").unwrap();
        }
        assert_eq!(store.read_session(id).unwrap().len(), 1);

        // A huge file is refused rather than read into memory.
        let huge = sample(31);
        std::fs::write(store.path_for(huge), vec![b'x'; 4096]).unwrap();
        let err = store.read_session(huge).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // A symlink is refused and never followed.
        #[cfg(unix)]
        {
            let victim = dir.path().join("victim");
            std::fs::write(&victim, "secret").unwrap();
            let link_id = sample(32);
            std::os::unix::fs::symlink(&victim, store.path_for(link_id)).unwrap();
            let err = store.read_session(link_id).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_history_directory_is_refused_for_reads_writes_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let victim_file = victim.path().join("secret.jsonl");
        std::fs::write(&victim_file, b"victim data\n").unwrap();
        let link = dir.path().join(HISTORY_DIR_NAME);
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        let store = AgentSessionHistoryStore::new(link.clone(), settings());
        let id = sample(50);
        let err = store
            .write_session(id, &[entry(1, AgentSessionEventKind::Start)])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // An empty write must not unlink through a symlinked directory either.
        let err = store.write_session(id, &[]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let err = store.read_session(id).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        store.remove_session(id);
        store.sweep(&HashMap::new(), u64::MAX);
        assert!(
            victim_file.is_file(),
            "cleanup never follows a symlinked dir"
        );
    }

    #[test]
    fn concurrent_writes_leave_valid_private_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(AgentSessionHistoryStore::new(
            dir.path().join(HISTORY_DIR_NAME),
            settings(),
        ));
        let id = sample(40);
        let mut handles = Vec::new();
        for thread in 0..8u64 {
            let store = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for round in 0..8u64 {
                    let seq = thread * 100 + round + 1;
                    let entries = vec![
                        entry(seq.saturating_sub(1), AgentSessionEventKind::Start),
                        entry(seq, AgentSessionEventKind::TurnDone),
                    ];
                    store.write_session(id, &entries).unwrap();
                    let _ = store.read_session(id).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let read = store.read_session(id).unwrap();
        assert!(!read.is_empty());
        assert!(read.windows(2).all(|w| w[0].seq <= w[1].seq));
        let leftover: Vec<_> = std::fs::read_dir(store.dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover.is_empty());
    }
}
