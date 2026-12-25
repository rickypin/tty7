use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::core::ssh_profile::{
    ForwardKind, ForwardRule, HostPort, SshProfile as ManagedProfile, parse_quick_connect,
    proxy_jump_hops,
};

/// As deep as `ssh` follows them, before it gives up on files that include each
/// other.
const MAX_INCLUDE_DEPTH: usize = 16;
/// Files read in one parse. One that is included in several places is read, and
/// counted, for each of them.
const MAX_CONFIG_READS: usize = 1024;

pub const IMPORTED_GROUP: &str = "Imported from ssh_config";

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    }
}

fn expand_hostname_tokens(hostname: &str, alias: &str) -> String {
    let mut out = String::with_capacity(hostname.len());
    let mut chars = hostname.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('h') => out.push_str(alias),
            Some('%') => out.push('%'),
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// A line as OpenSSH cuts it: the keyword, then whitespace or one `=` with or
/// without whitespace around it, then the rest. A quoted value starts with its
/// quote here; [`split_words`] takes it apart.
pub(crate) fn split_keyword(line: &str) -> Option<(&str, &str)> {
    const BLANK: [char; 3] = [' ', '\t', '\r'];
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line
        .find(|ch| ch == '=' || BLANK.contains(&ch))
        .unwrap_or(line.len());
    let rest = line[end..].trim_start_matches(BLANK);
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    Some((
        line[..end].trim_matches('"'),
        rest.trim_start_matches(BLANK),
    ))
}

/// The arguments of a line, as OpenSSH's `argv_split` finds them: quoted with
/// `"` or `'`, up to a `#` that starts one. A backslash escapes a quote, another
/// backslash and, outside quotes, a space; before anything else it is a
/// character like the others, as in a Windows path.
///
/// None at all for a quote that is never closed. `ssh` refuses the whole file
/// for that, so there is no meaning to guess at.
fn split_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (_, '\\') => {
                let escaped = chars
                    .next_if(|&c| matches!(c, '\'' | '"' | '\\') || (quote.is_none() && c == ' '));
                current.push(escaped.unwrap_or(ch));
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => quote = Some(ch),
            (None, '#') if current.is_empty() => break,
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            (None, c) => current.push(c),
        }
    }
    if quote.is_some() {
        return Vec::new();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn concrete_host_alias(alias: &str) -> bool {
    !alias.is_empty()
        && !alias.starts_with('!')
        && !alias.chars().any(|ch| matches!(ch, '*' | '?' | '[' | ']'))
}

/// A relative path is relative to `~/.ssh`, also in a file that is somewhere
/// else itself.
fn expand_include(pattern: &str, home: &Path) -> Vec<PathBuf> {
    let pattern = expand_path(&PathBuf::from(pattern), home);
    let pattern = if pattern.is_absolute() {
        pattern
    } else {
        home.join(".ssh").join(pattern)
    };
    let text = pattern.to_string_lossy();
    if !text.contains('*') && !text.contains('?') {
        return vec![pattern];
    }

    expand_one_glob(&pattern)
}

fn expand_path(path: &Path, home: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn expand_one_glob(pattern: &Path) -> Vec<PathBuf> {
    let Some(parent) = pattern.parent() else {
        return Vec::new();
    };
    let Some(file_pattern) = pattern.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // A wildcard does not stand for the dot of a hidden file.
        let hidden = name.starts_with('.') && !file_pattern.starts_with('.');
        if !hidden && glob_match(file_pattern, name) {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn glob_match(pattern: &str, text: &str) -> bool {
    fn inner(p: &[u8], t: &[u8]) -> bool {
        match (p.split_first(), t.split_first()) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some((&b'*', rest)), _) => inner(rest, t) || (!t.is_empty() && inner(p, &t[1..])),
            (Some((&b'?', rest)), Some(_)) => inner(rest, &t[1..]),
            (Some((&pc, rest)), Some((&tc, tail))) if pc == tc => inner(rest, tail),
            _ => false,
        }
    }
    inner(pattern.as_bytes(), text.as_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedProfile {
    pub profile: ManagedProfile,
    pub proxy_jump: Option<String>,
}

/// A keyword the file sets for a host tty7 is importing, that no `SshProfile`
/// field can hold — `IdentityAgent`, `CertificateFile`, `AddKeysToAgent` and
/// the rest of what `resolve_alias` walks past.
///
/// Grouped by keyword rather than by host because that is the question someone
/// reads the report to answer — "what did it not keep?" — and because the same
/// keyword under a two-alias `Host` line is one omission, not two.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoredOption {
    /// Spelled as the file spells it. A report that says `identityagent` when
    /// the file says `IdentityAgent` sends the reader hunting for a typo that
    /// is tty7's, not theirs. With its value when tty7 does keep others: that
    /// `ForwardAgent` has no setting would not be true.
    pub option: String,
    pub hosts: Vec<String>,
}

/// Everything one pass over `~/.ssh/config` found, including the parts of it
/// that went nowhere.
///
/// `import_profiles_from` answers only the first field, because it is also on a
/// render path; the import button wants the rest so it can say what happened
/// instead of leaving the person to diff the host list by eye.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReport {
    pub profiles: Vec<ImportedProfile>,
    pub ignored: Vec<IgnoredOption>,
    pub source: PathBuf,
    /// Whether `source` itself could be opened. An `Include` that matches
    /// nothing is ordinary — most of these files carry one for a directory
    /// that may or may not exist — but a root that cannot be read is the whole
    /// import, and the two are indistinguishable in `profiles`, which comes
    /// back empty either way.
    pub source_read: bool,
    /// `source` plus every `Include` that resolved to a file that was read,
    /// for the log line. Someone who edited the wrong `conf.d` fragment finds
    /// out here that tty7 never opened it.
    pub files_read: usize,
}

#[allow(dead_code)]
pub fn import_profiles() -> Vec<ImportedProfile> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    import_profiles_from(home.join(".ssh/config"), &home)
}

pub fn import_profiles_from(root: PathBuf, home: &Path) -> Vec<ImportedProfile> {
    profiles_from_blocks(&parse_config(&root, home).blocks)
}

pub fn import_report() -> ImportReport {
    let Some(home) = home_dir() else {
        // Without a home directory there is no path to have failed at, and the
        // caller still has to name one. `~/.ssh/config` is the name the button
        // itself uses, so it is the name the failure uses too.
        return ImportReport {
            profiles: Vec::new(),
            ignored: Vec::new(),
            source: PathBuf::from("~/.ssh/config"),
            source_read: false,
            files_read: 0,
        };
    };
    import_report_from(home.join(".ssh/config"), &home)
}

pub fn import_report_from(root: PathBuf, home: &Path) -> ImportReport {
    let parsed = parse_config(&root, home);
    ImportReport {
        profiles: profiles_from_blocks(&parsed.blocks),
        ignored: ignored_options(&parsed.blocks),
        source: root,
        source_read: parsed.root_read,
        files_read: parsed.files.len(),
    }
}

fn profiles_from_blocks(blocks: &[HostBlock]) -> Vec<ImportedProfile> {
    let mut aliases: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for block in blocks {
        for alias in named_hosts(block) {
            if seen.insert(alias.clone()) {
                aliases.push(alias.clone());
            }
        }
    }
    aliases.sort();

    aliases
        .into_iter()
        .map(|alias| {
            let resolved = resolve_alias(&alias, blocks);
            let mut profile = ManagedProfile::new(alias.clone());
            profile.group = Some(IMPORTED_GROUP.to_string());
            let proxy_jump = apply_resolved(&mut profile, &alias, resolved);
            ImportedProfile {
                profile,
                proxy_jump,
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAlias {
    pub profile: ManagedProfile,
    pub proxy_jump: Option<String>,
}

pub fn resolve_alias_to_profile(alias: &str) -> Option<ResolvedAlias> {
    let home = home_dir()?;
    resolve_alias_to_profile_from(home.join(".ssh/config"), &home, alias)
}

pub fn resolve_alias_to_profile_from(
    root: PathBuf,
    home: &Path,
    alias: &str,
) -> Option<ResolvedAlias> {
    let blocks = parse_config(&root, home).blocks;
    if !alias_resolves_in(&blocks, alias) {
        return None;
    }
    let resolved = resolve_alias(alias, &blocks);
    let mut profile = ManagedProfile::new(alias.to_string());
    let proxy_jump = apply_resolved(&mut profile, alias, resolved);
    Some(ResolvedAlias {
        profile,
        proxy_jump,
    })
}

fn alias_resolves_in(blocks: &[HostBlock], alias: &str) -> bool {
    let matched = blocks.iter().any(|block| block_matches(block, alias));
    matched || resolve_alias(alias, blocks).hostname.is_some()
}

/// "Does this alias still resolve", asked by the route supervisor four times
/// a second for every open alias workspace (#485). Re-parsing per tick would
/// be the only file IO on that hot path, so the parse is cached by mtime:
/// an edit made outside tty7 is seen on the first tick after the file
/// changes, and an untouched file costs one stat.
/// The parse behind [`alias_still_resolves`], kept only as long as none of
/// the files it came from has moved.
///
/// Watching `~/.ssh/config` alone was not enough (#525): `Include` is common,
/// and editing an included file leaves the including file's mtime exactly
/// where it was — so an alias put back where it used to live went on reading
/// as gone, and its workspaces stayed parked with nothing to say why. The
/// stamps cover every file the parse read, and the root even when it could
/// not be read, so a config that appears later is noticed too.
///
/// Not covered: a brand-new *filename* arriving in a glob include that
/// matched it before. Catching that means watching the directories a glob
/// resolves through, which is a wider net than this needs.
#[derive(Default)]
struct AliasCache {
    stamps: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    blocks: Vec<HostBlock>,
    parsed: bool,
}

impl AliasCache {
    fn resolves(&mut self, root: &Path, home: &Path, alias: &str) -> bool {
        if !self.parsed || self.stamps != stamps_of(self.sources(root)) {
            let parsed = parse_config(root, home);
            let mut sources = parsed.files;
            if !sources.iter().any(|p| p == root) {
                sources.push(root.to_path_buf());
            }
            self.stamps = stamps_of(sources);
            self.blocks = parsed.blocks;
            self.parsed = true;
        }
        alias_resolves_in(&self.blocks, alias)
    }

    fn sources(&self, root: &Path) -> Vec<PathBuf> {
        match self.stamps.is_empty() {
            true => vec![root.to_path_buf()],
            false => self.stamps.iter().map(|(p, _)| p.clone()).collect(),
        }
    }
}

/// A file that cannot be stat'ed stamps as `None`, which is a value like any
/// other: a config that appears, or disappears, moves the stamp either way.
fn stamps_of(paths: Vec<PathBuf>) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    paths
        .into_iter()
        .map(|path| {
            let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            (path, mtime)
        })
        .collect()
}

pub fn alias_still_resolves(alias: &str) -> bool {
    static CACHE: std::sync::Mutex<Option<AliasCache>> = std::sync::Mutex::new(None);

    let Some(home) = home_dir() else {
        return false;
    };
    let root = home.join(".ssh/config");
    let mut cache = match CACHE.lock() {
        Ok(c) => c,
        Err(_) => return false,
    };
    cache
        .get_or_insert_with(AliasCache::default)
        .resolves(&root, &home, alias)
}

fn apply_resolved(profile: &mut ManagedProfile, alias: &str, r: ResolvedHost) -> Option<String> {
    profile.host = r
        .hostname
        .map(|h| expand_hostname_tokens(&h, alias))
        .unwrap_or_else(|| alias.to_string());
    profile.user = r.user.unwrap_or_default();
    profile.port = r.port.unwrap_or(22);
    profile.identity_files = r.identity_files;
    profile.proxy_command = r.proxy_command;
    profile.agent_forward = r.forward_agent.unwrap_or(false);
    profile.connect_timeout_s = r.connect_timeout;
    profile.keepalive_interval_s = r.keepalive_interval;
    profile.keepalive_count_max = r.keepalive_count_max;
    profile.verify_host_keys = r.verify_host_keys;
    profile.algorithms.cipher = r.ciphers.unwrap_or_default();
    profile.algorithms.mac = r.macs.unwrap_or_default();
    profile.algorithms.kex = r.kex.unwrap_or_default();
    profile.algorithms.hostkey = r.hostkey_algorithms.unwrap_or_default();
    // Blank already means compressed (see the daemon's `DEFAULT_COMPRESSION`),
    // so the line that has to be written down is the one that turns it off.
    profile.algorithms.compression = match r.compression {
        Some(true) => vec![
            "zlib@openssh.com".to_string(),
            "zlib".to_string(),
            "none".to_string(),
        ],
        Some(false) => vec!["none".to_string()],
        None => Vec::new(),
    };
    profile.forwards = r.forwards;
    r.proxy_jump
}

/// What a merge did, in the three counts the person who pressed the button is
/// owed: a host that arrived, one whose details moved, and one that already
/// said the right thing.
///
/// The third is the one worth having. Importing the same unedited file twice
/// changes nothing — the suite pins that — and a report that called those
/// hosts "updated" would be the old silence with a number on it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeStats {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
}

/// Options of one saved host, spelled as in an ssh config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostOptions {
    pub host: String,
    pub options: Vec<String>,
}

impl std::fmt::Display for HostOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.host, self.options.join(", "))
    }
}

/// The counts of a merge, and what became of the hosts that were saved before.
///
/// Nothing in a saved host says whether a value came from an earlier import or
/// was put there by hand, the jump aside. So the person who pressed the button
/// is told which ones the file replaced (`changed`), and which ones still differ
/// from it (`kept`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub stats: MergeStats,
    pub changed: Vec<HostOptions>,
    pub kept: Vec<HostOptions>,
}

/// What one saved host took from the file, and what it did not.
#[derive(Default)]
struct Merged {
    changed: Vec<String>,
    kept: Vec<String>,
}

impl Merged {
    fn take<T: PartialEq>(&mut self, saved: &mut T, file: T, option: &str) {
        if *saved != file {
            *saved = file;
            self.changed.push(option.to_string());
        }
    }
}

/// Bring the saved hosts up to date with the file, and add the ones it has and
/// tty7 does not.
///
/// The file has the say in every option it can set, and leaving one out is
/// saying that it is not set: a line that was removed is not to stay with the
/// host for good (#997). Three things are not the file's alone:
///
/// - host key checking is not turned off for a host that was saved with it on;
/// - a jump host set in the form stays, and no jump is taken away: without it
///   the host's address would be dialled from here;
/// - port forwards are added and led to where the file has them go, but none is
///   taken away, and one that was switched off stays off.
#[allow(dead_code)]
pub fn merge_imported(
    existing: &mut Vec<ManagedProfile>,
    imported: Vec<ImportedProfile>,
) -> MergeReport {
    let mut report = MergeReport::default();
    let stats = &mut report.stats;
    // The jumps wait until the hosts are all in, because one may name a host
    // that comes later. A host that is new has nothing to report.
    let mut jumps: Vec<(usize, Option<String>, Option<Merged>)> = Vec::new();

    for entry in imported {
        let ImportedProfile {
            profile,
            proxy_jump,
        } = entry;
        match existing.iter().position(|p| p.name == profile.name) {
            Some(ix) => {
                let mut merged = Merged::default();
                follow_file(&mut existing[ix], profile, &mut merged);
                jumps.push((ix, proxy_jump, Some(merged)));
            }
            None => {
                stats.added += 1;
                existing.push(profile);
                jumps.push((existing.len() - 1, proxy_jump, None));
            }
        }
    }

    for (ix, raw, merged) in jumps {
        let saved = merged.is_some();
        let mut merged = merged.unwrap_or_default();
        follow_jump(existing, ix, raw.as_deref(), &mut merged);
        if !saved {
            continue;
        }
        if merged.changed.is_empty() {
            stats.unchanged += 1;
        } else {
            stats.updated += 1;
        }
        for (options, hosts) in [
            (merged.changed, &mut report.changed),
            (merged.kept, &mut report.kept),
        ] {
            if !options.is_empty() {
                hosts.push(HostOptions {
                    host: existing[ix].name.clone(),
                    options,
                });
            }
        }
    }

    report
}

fn follow_file(saved: &mut ManagedProfile, file: ManagedProfile, merged: &mut Merged) {
    merged.take(&mut saved.host, file.host, "HostName");
    merged.take(&mut saved.port, file.port, "Port");
    merged.take(&mut saved.user, file.user, "User");
    merged.take(
        &mut saved.identity_files,
        file.identity_files,
        "IdentityFile",
    );
    merged.take(&mut saved.proxy_command, file.proxy_command, "ProxyCommand");
    merged.take(&mut saved.agent_forward, file.agent_forward, "ForwardAgent");
    merged.take(
        &mut saved.connect_timeout_s,
        file.connect_timeout_s,
        "ConnectTimeout",
    );
    merged.take(
        &mut saved.keepalive_interval_s,
        file.keepalive_interval_s,
        "ServerAliveInterval",
    );
    merged.take(
        &mut saved.keepalive_count_max,
        file.keepalive_count_max,
        "ServerAliveCountMax",
    );
    let (algorithms, wanted) = (&mut saved.algorithms, file.algorithms);
    merged.take(&mut algorithms.cipher, wanted.cipher, "Ciphers");
    merged.take(&mut algorithms.mac, wanted.mac, "MACs");
    merged.take(&mut algorithms.kex, wanted.kex, "KexAlgorithms");
    merged.take(&mut algorithms.hostkey, wanted.hostkey, "HostKeyAlgorithms");
    merged.take(
        &mut algorithms.compression,
        wanted.compression,
        "Compression",
    );
    // An import only ever saves `None` or `Some(false)`, so `Some(true)` is the
    // user's own, and nothing in a file is a reason to replace it.
    let off = |verify: Option<bool>| verify == Some(false);
    const CHECKING: &str = "StrictHostKeyChecking";
    match (off(saved.verify_host_keys), off(file.verify_host_keys)) {
        (true, false) => merged.take(&mut saved.verify_host_keys, file.verify_host_keys, CHECKING),
        (false, true) => merged.kept.push(CHECKING.to_string()),
        _ => {}
    }
    follow_forwards(&mut saved.forwards, &file.forwards, merged);
}

fn follow_forwards(saved: &mut Vec<ForwardRule>, file: &[ForwardRule], merged: &mut Merged) {
    let keyword = |rule: &ForwardRule| match rule.kind {
        ForwardKind::Local => "LocalForward",
        ForwardKind::Remote => "RemoteForward",
        ForwardKind::Dynamic => "DynamicForward",
    };
    // Two rules cannot listen at one address, so that is what tells them apart.
    // Port 0 is whichever is free, so there it takes the target as well.
    let same = |a: &ForwardRule, b: &ForwardRule| {
        let host = |rule: &ForwardRule| match rule.bind.host.as_str() {
            "" | "localhost" => "127.0.0.1".to_string(),
            host => host.to_string(),
        };
        (a.kind, a.bind.port, host(a)) == (b.kind, b.bind.port, host(b))
            && (a.bind.port != 0 || a.target == b.target)
    };
    for rule in saved.iter() {
        if rule.enabled && !file.iter().any(|f| same(f, rule)) {
            let option = format!("{} {}", keyword(rule), rule.bind.port);
            merged.kept.push(option);
        }
    }
    for (ix, rule) in file.iter().enumerate() {
        if file[..ix].iter().any(|earlier| same(earlier, rule)) {
            continue;
        }
        match saved.iter_mut().find(|s| same(s, rule)) {
            Some(known) if known.target == rule.target => continue,
            Some(known) => known.target = rule.target.clone(),
            None => saved.push(rule.clone()),
        }
        if !merged.changed.iter().any(|option| option == keyword(rule)) {
            merged.changed.push(keyword(rule).to_string());
        }
    }
}

fn follow_jump(existing: &mut [ManagedProfile], ix: usize, raw: Option<&str>, merged: &mut Merged) {
    const JUMP: &str = "ProxyJump";
    let Some(raw) = raw else {
        let host = &existing[ix];
        if !host.jump_chosen && (host.jump_host.is_some() || host.proxy_jump.is_some()) {
            merged.kept.push(JUMP.to_string());
        }
        return;
    };
    if jump_was_chosen(&existing[ix], raw, existing) {
        return;
    }
    let (jump_host, proxy_jump) = jump_from_config(existing[ix].id, raw, existing);
    let current = &mut existing[ix];
    // Where the link came from is a note for the next import, not a change
    // to the host.
    let way = |jump: Option<Uuid>, text: &Option<String>| match jump {
        Some(id) => (Some(id), None),
        None => (None, text.clone()),
    };
    if way(current.jump_host, &current.proxy_jump) != way(jump_host, &proxy_jump) {
        merged.changed.push(JUMP.to_string());
    }
    current.jump_host = jump_host;
    current.proxy_jump = proxy_jump;
    current.jump_chosen = false;
}

/// What a `ProxyJump` value makes of the host `own`: the saved host to link it
/// to, if there is one, and the value itself.
///
/// A link is one hop to a host as it is saved. `a,b`, `me@bastion:2222` for a
/// bastion saved with another user or port, and an address nobody saved all say
/// more than that, so for them there is only the value, which the connection
/// is then built from.
///
/// A host that names itself, as `Host *` makes the bastion do, has no jump, or
/// there would be no way to it.
pub fn jump_from_config(
    own: Uuid,
    raw: &str,
    profiles: &[ManagedProfile],
) -> (Option<Uuid>, Option<String>) {
    let link = match proxy_jump_hops(raw)[..] {
        [hop] => parse_quick_connect(hop).and_then(|hop| {
            let named = profiles.iter().find(|p| p.name == hop.host)?;
            let as_saved = hop.user.is_none_or(|user| user == named.user)
                && hop.port.is_none_or(|port| port == named.port);
            as_saved.then_some(named.id)
        }),
        _ => None,
    };
    if link == Some(own) {
        return (None, None);
    }
    (link, Some(raw.to_string()))
}

/// Whether `host`'s jump is one somebody chose, which an import must not
/// replace with the file's.
///
/// Hosts saved before `jump_chosen` existed cannot say. What an import made of
/// `raw` then was a link to the host its first hop names, so any other link was
/// made by hand. A link to a host that is no longer saved is nobody's choice
/// any more, and the file may mend it.
fn jump_was_chosen(host: &ManagedProfile, raw: &str, profiles: &[ManagedProfile]) -> bool {
    let Some(id) = host.jump_host else {
        return host.jump_chosen;
    };
    if !profiles.iter().any(|p| p.id == id) {
        return false;
    }
    let first_hop = proxy_jump_hops(raw)
        .first()
        .and_then(|hop| parse_quick_connect(hop))
        .and_then(|hop| profiles.iter().find(|p| p.name == hop.host));
    host.jump_chosen
        || (host.proxy_jump.is_none() && first_hop.is_none_or(|imported| imported.id != id))
}

struct HostBlock {
    /// The patterns of each `Host` line that has to match for `options` to
    /// count: the one they stand under, after the ones around the `Include`s
    /// that led to their file. None for options before any of them, which are
    /// for every host.
    hosts: Vec<Vec<String>>,
    options: Vec<ConfigOption>,
}

/// One `Keyword value` line, kept twice over: `key` is what the resolver
/// matches on, `spelled` is what the import report shows a human.
struct ConfigOption {
    key: String,
    spelled: String,
    value: String,
}

#[derive(Default)]
struct ResolvedHost {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_files: Vec<String>,
    proxy_jump: Option<String>,
    proxy_command: Option<String>,
    forward_agent: Option<bool>,
    connect_timeout: Option<u32>,
    keepalive_interval: Option<u32>,
    keepalive_count_max: Option<u32>,
    ciphers: Option<Vec<String>>,
    macs: Option<Vec<String>>,
    kex: Option<Vec<String>>,
    hostkey_algorithms: Option<Vec<String>>,
    compression: Option<bool>,
    verify_host_keys: Option<bool>,
    strict_seen: bool,
    forwards: Vec<ForwardRule>,
}

impl ResolvedHost {
    fn add_forward(&mut self, rule: Option<ForwardRule>) {
        self.forwards
            .extend(rule.filter(|rule| !self.forwards.contains(rule)));
    }
}

struct ParsedConfig {
    blocks: Vec<HostBlock>,
    root_read: bool,
    /// Every file the parse actually read, root and includes alike. A count
    /// is enough to report an import; watching for a change needs the paths
    /// (#525), because an edit to an included file leaves the file that
    /// included it untouched.
    files: Vec<PathBuf>,
}

fn parse_config(root: &Path, home: &Path) -> ParsedConfig {
    let mut parser = Parser {
        home,
        reads: 0,
        blocks: Vec::new(),
        files: Vec::new(),
    };
    let root_read = parser.read(root, &[], 0);
    ParsedConfig {
        blocks: parser.blocks,
        root_read,
        files: parser.files,
    }
}

/// Reads the files in the order `ssh` does, an included one where its `Include`
/// stands, so that the first value among `blocks` is the one that counts.
struct Parser<'a> {
    home: &'a Path,
    reads: usize,
    blocks: Vec<HostBlock>,
    files: Vec<PathBuf>,
}

impl Parser<'_> {
    /// Returns whether this file was read, which only the root's answer is worth
    /// anything: an include that resolves to nothing is a normal config, a root
    /// that does not is a failed import.
    ///
    /// `hosts` are the `Host` lines around the `Include` that names this file.
    fn read(&mut self, path: &Path, hosts: &[Vec<String>], depth: usize) -> bool {
        if depth > MAX_INCLUDE_DEPTH || self.reads >= MAX_CONFIG_READS {
            return false;
        }
        let path = expand_path(path, self.home);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return false;
        };
        self.reads += 1;
        if !self.files.contains(&path) {
            self.files.push(path);
        }

        let block = |hosts: &[Vec<String>]| HostBlock {
            hosts: hosts.to_vec(),
            options: Vec::new(),
        };
        // `None` under a `Match`, whose conditions tty7 cannot answer.
        let mut current = Some(block(hosts));
        for line in text.lines() {
            let Some((key, rest)) = split_keyword(line) else {
                continue;
            };
            if key.eq_ignore_ascii_case("host") {
                self.close(current.take());
                let mut under = block(hosts);
                under.hosts.push(split_words(rest));
                current = Some(under);
            } else if key.eq_ignore_ascii_case("match") {
                self.close(current.take());
            } else if key.eq_ignore_ascii_case("include") {
                let Some(before) = current.take() else {
                    continue;
                };
                // What follows the `Include` is still under the same `Host`.
                let after = block(&before.hosts);
                self.close(Some(before));
                for token in split_words(rest) {
                    for include in expand_include(&token, self.home) {
                        self.read(&include, &after.hosts, depth + 1);
                    }
                }
                current = Some(after);
            } else if let Some(block) = current.as_mut() {
                block.options.push(ConfigOption {
                    key: key.to_ascii_lowercase(),
                    spelled: key.to_string(),
                    value: rest.to_string(),
                });
            }
        }
        self.close(current);
        true
    }

    fn close(&mut self, block: Option<HostBlock>) {
        // A file that starts with a `Host` line has nothing to say about every
        // host, and a block that did would make any name an alias.
        self.blocks
            .extend(block.filter(|b| !(b.hosts.is_empty() && b.options.is_empty())));
    }
}

/// The aliases a block's own `Host` line spells out, less those that the line
/// itself or one around its file rules out.
fn named_hosts(block: &HostBlock) -> impl Iterator<Item = &String> {
    block
        .hosts
        .last()
        .into_iter()
        .flatten()
        .filter(|pat| concrete_host_alias(pat) && block_matches(block, pat))
}

/// Group the options no `SshProfile` field can hold, by keyword, over the
/// blocks that name at least one host tty7 is actually importing.
///
/// Grouping happens here rather than in `resolve_alias` because `resolve_alias`
/// runs once per alias: an option set under a pattern that matches ten hosts
/// would be reported ten times, and the `Host *` block would drag every
/// keyword in the file into the report for hosts that never set it.
///
/// `Host *` and `Match` blocks are left out for the same reason. A shared
/// config's `SendEnv LANG` at the top is not something the import dropped from
/// anyone's host; it is a line about hosts tty7 was never asked to import.
fn ignored_options(blocks: &[HostBlock]) -> Vec<IgnoredOption> {
    let mut by_option: BTreeMap<(&str, String), IgnoredOption> = BTreeMap::new();
    for block in blocks {
        let mut hosts: Vec<&String> = named_hosts(block).collect();
        if hosts.is_empty() {
            continue;
        }
        hosts.sort();
        hosts.dedup();
        for opt in &block.options {
            if option_is_kept(opt) {
                continue;
            }
            let value = match opt.key.as_str() {
                "forwardagent" | "forwardx11" => first_word(&opt.value).unwrap_or_default(),
                _ => String::new(),
            };
            let option = format!("{} {value}", opt.spelled);
            // Keyed on the lowercased form so `IdentityAgent` under one host
            // and `identityagent` under another are one entry; the spelling
            // shown is the first one the file uses.
            by_option
                .entry((&opt.key, value))
                .or_insert_with(|| IgnoredOption {
                    option: option.trim_end().to_string(),
                    hosts: Vec::new(),
                })
                .hosts
                .extend(hosts.iter().map(|host| (*host).clone()));
        }
    }
    by_option
        .into_values()
        .map(|mut entry| {
            entry.hosts.sort();
            entry.hosts.dedup();
            entry
        })
        .collect()
}

/// Whether the import loses nothing of this line, which for two keywords is up
/// to the value.
fn option_is_kept(opt: &ConfigOption) -> bool {
    let value = first_word(&opt.value).unwrap_or_default();
    match opt.key.as_str() {
        // tty7 has no X11 forwarding, so turning it off is no loss.
        "forwardx11" => !yes_no(&value),
        // The rest name the socket of another agent than the one tty7 uses.
        "forwardagent" => {
            ["yes", "true", "no", "false"].contains(&value.to_ascii_lowercase().as_str())
        }
        key => option_is_supported(key),
    }
}

/// The keywords `resolve_alias` below knows how to carry into an `SshProfile`.
///
/// A list of its own rather than a second one written out inside
/// `ignored_options`, because the report and the resolver have to answer the
/// same question and a hand-copied pair of lists is a thing that drifts.
/// `every_supported_keyword_is_kept` sets all nineteen of these in one config and
/// fails if any of them comes back in the report as dropped.
fn option_is_supported(key: &str) -> bool {
    matches!(
        key,
        "hostname"
            | "user"
            | "port"
            | "identityfile"
            | "proxyjump"
            | "proxycommand"
            | "forwardagent"
            | "connecttimeout"
            | "serveraliveinterval"
            | "serveralivecountmax"
            | "ciphers"
            | "macs"
            | "kexalgorithms"
            | "hostkeyalgorithms"
            | "compression"
            | "stricthostkeychecking"
            | "localforward"
            | "remoteforward"
            | "dynamicforward"
    )
}

fn resolve_alias(alias: &str, blocks: &[HostBlock]) -> ResolvedHost {
    let mut r = ResolvedHost::default();
    for block in blocks {
        if !block_matches(block, alias) {
            continue;
        }
        for ConfigOption {
            key, value: val, ..
        } in &block.options
        {
            match key.as_str() {
                "hostname" if r.hostname.is_none() => {
                    r.hostname = first_word(val);
                }
                "user" if r.user.is_none() => {
                    r.user = first_word(val);
                }
                "port" if r.port.is_none() => {
                    r.port = first_word(val).and_then(|p| p.parse::<u16>().ok());
                }
                "identityfile" => {
                    if let Some(file) = first_word(val) {
                        if !r.identity_files.contains(&file) {
                            r.identity_files.push(file);
                        }
                    }
                }
                // The first of the two is the way to the host, and `none` is a
                // value like any other until all of them have been seen. The
                // one exception is `ssh`'s own: a command counts after a
                // `ProxyJump none`.
                "proxyjump" if r.proxy_jump.is_none() && r.proxy_command.is_none() => {
                    r.proxy_jump = val
                        .split([' ', '\t', '#'])
                        .next()
                        .filter(|v| !v.is_empty())
                        .map(str::to_string);
                }
                "proxycommand"
                    if r.proxy_command.is_none() && r.proxy_jump.as_deref().is_none_or(is_none) =>
                {
                    let v = val.trim_start_matches([' ', '\t', '=']);
                    r.proxy_command = (!v.is_empty()).then(|| v.to_string());
                }
                "forwardagent" if r.forward_agent.is_none() => {
                    r.forward_agent = first_word(val).map(|v| yes_no(&v));
                }
                "connecttimeout" if r.connect_timeout.is_none() => {
                    r.connect_timeout = first_word(val).and_then(|v| seconds(&v));
                }
                "serveraliveinterval" if r.keepalive_interval.is_none() => {
                    r.keepalive_interval = first_word(val).and_then(|v| seconds(&v));
                }
                "serveralivecountmax" if r.keepalive_count_max.is_none() => {
                    r.keepalive_count_max = first_word(val).and_then(|v| v.parse::<u32>().ok());
                }
                "ciphers" if r.ciphers.is_none() => {
                    r.ciphers = Some(parse_algorithm_list(val));
                }
                "macs" if r.macs.is_none() => {
                    r.macs = Some(parse_algorithm_list(val));
                }
                "kexalgorithms" if r.kex.is_none() => {
                    r.kex = Some(parse_algorithm_list(val));
                }
                "hostkeyalgorithms" if r.hostkey_algorithms.is_none() => {
                    r.hostkey_algorithms = Some(parse_algorithm_list(val));
                }
                "compression" if r.compression.is_none() => {
                    r.compression = first_word(val).map(|v| yes_no(&v));
                }
                "stricthostkeychecking" if !r.strict_seen => {
                    r.strict_seen = true;
                    if first_word(val).is_some_and(|v| {
                        matches!(v.to_ascii_lowercase().as_str(), "no" | "off" | "false")
                    }) {
                        r.verify_host_keys = Some(false);
                    }
                }
                "localforward" => {
                    r.add_forward(parse_forward_rule(ForwardKind::Local, val));
                }
                "remoteforward" => {
                    r.add_forward(parse_forward_rule(ForwardKind::Remote, val));
                }
                "dynamicforward" => {
                    r.add_forward(parse_forward_rule(ForwardKind::Dynamic, val));
                }
                _ => {}
            }
        }
    }
    r.proxy_jump = r.proxy_jump.filter(|v| !is_none(v));
    r.proxy_command = r.proxy_command.filter(|v| !is_none(v));
    r
}

/// Whether a `ProxyJump` or `ProxyCommand` says that there is none.
pub(crate) fn is_none(value: &str) -> bool {
    value.eq_ignore_ascii_case("none")
}

/// A time as OpenSSH writes one: seconds, or numbers with a unit that add up,
/// as in `1m30s`.
fn seconds(value: &str) -> Option<u32> {
    let mut total = 0u32;
    let mut rest = value;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let number = rest[..digits].parse::<u32>().ok()?;
        let mut unit = rest[digits..].chars();
        let scale = match unit.next().map(|c| c.to_ascii_lowercase()) {
            None | Some('s') => 1,
            Some('m') => 60,
            Some('h') => 60 * 60,
            Some('d') => 24 * 60 * 60,
            Some('w') => 7 * 24 * 60 * 60,
            Some(_) => return None,
        };
        total = total.checked_add(number.checked_mul(scale)?)?;
        rest = unit.as_str();
    }
    (!value.is_empty()).then_some(total)
}

fn block_matches(block: &HostBlock, alias: &str) -> bool {
    block.hosts.iter().all(|line| line_matches(line, alias))
}

fn line_matches(patterns: &[String], alias: &str) -> bool {
    let mut positive = false;
    for pat in patterns {
        if let Some(neg) = pat.strip_prefix('!') {
            if glob_match(neg, alias) {
                return false;
            }
        } else if glob_match(pat, alias) {
            positive = true;
        }
    }
    positive
}

fn first_word(value: &str) -> Option<String> {
    split_words(value).into_iter().next()
}

fn yes_no(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "yes" | "true")
}

/// Empty, the default list, for a value that only adds to it or takes from it.
fn parse_algorithm_list(value: &str) -> Vec<String> {
    let token = first_word(value).unwrap_or_default();
    if token.starts_with(['+', '-', '^']) {
        return Vec::new();
    }
    token
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_forward_rule(kind: ForwardKind, value: &str) -> Option<ForwardRule> {
    let words = split_words(value);
    let (bind_host, bind_port) = parse_forward_endpoint(words.first()?)?;
    let bind = HostPort::new(forward_bind_host(bind_host), bind_port);
    let target = match kind {
        ForwardKind::Dynamic => HostPort::default(),
        ForwardKind::Local | ForwardKind::Remote => {
            let (target_host, target_port) = parse_forward_endpoint(words.get(1)?)?;
            if target_host.is_empty() {
                return None;
            }
            HostPort::new(target_host, target_port)
        }
    };
    Some(ForwardRule {
        kind,
        bind,
        target,
        description: String::new(),
        enabled: true,
    })
}

fn parse_forward_endpoint(token: &str) -> Option<(String, u16)> {
    if let Some(rest) = token.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = rest[..close].to_string();
        let port = rest[close + 1..].strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, port));
    }
    match token.rfind(':') {
        Some(ix) => {
            let host = token[..ix].to_string();
            let port = token[ix + 1..].parse::<u16>().ok()?;
            Some((host, port))
        }
        None => Some((String::new(), token.parse::<u16>().ok()?)),
    }
}

fn forward_bind_host(host: String) -> String {
    if host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        host
    }
}

#[cfg(test)]
mod openssh_tests;

#[cfg(test)]
mod reimport_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_concrete_host_aliases_and_skips_patterns() {
        let root = temp_root("hosts");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host dev *.corp !blocked prod\n  User me\nHost \"quoted host\"\n",
        )
        .unwrap();

        let aliases: Vec<_> = import_profiles_from(ssh.join("config"), &root)
            .into_iter()
            .map(|p| p.profile.name)
            .collect();
        assert_eq!(aliases, vec!["dev", "prod", "quoted host"]);
    }

    #[test]
    fn follows_includes_relative_to_config_file() {
        let root = temp_root("includes");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
        std::fs::write(ssh.join("config"), "Include conf.d/*\nHost root\n").unwrap();
        std::fs::write(ssh.join("conf.d/dev"), "Host dev\n").unwrap();
        std::fs::write(ssh.join("conf.d/prod"), "Host prod\n").unwrap();

        let aliases: Vec<_> = import_profiles_from(ssh.join("config"), &root)
            .into_iter()
            .map(|p| p.profile.name)
            .collect();
        assert_eq!(aliases, vec!["dev", "prod", "root"]);
    }

    #[test]
    fn glob_match_supports_star_and_question() {
        assert!(glob_match("*.conf", "dev.conf"));
        assert!(glob_match("host?", "host1"));
        assert!(!glob_match("host?", "host12"));
    }

    #[test]
    fn import_resolves_common_fields_with_first_match_wins() {
        let root = temp_root("import-fields");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host prod\n",
                "  HostName 10.0.0.5\n",
                "  User deploy\n",
                "  Port 2222\n",
                "  IdentityFile ~/.ssh/id_prod\n",
                "  ProxyJump bastion\n",
                "  ForwardAgent yes\n",
                "Host bastion\n",
                "  HostName jump.example.com\n",
                "  ProxyCommand corkscrew proxy 8080 %h %p\n",
                "Host *\n",
                "  User fallback-user\n",
                "  IdentityFile ~/.ssh/id_common\n",
            ),
        )
        .unwrap();

        let imported = import_profiles_from(ssh.join("config"), &root);
        let names: Vec<_> = imported.iter().map(|i| i.profile.name.as_str()).collect();
        assert_eq!(names, vec!["bastion", "prod"]);

        let prod = &imported[1];
        assert_eq!(prod.profile.host, "10.0.0.5");
        assert_eq!(prod.profile.user, "deploy");
        assert_eq!(prod.profile.port, 2222);
        assert_eq!(
            prod.profile.identity_files,
            vec!["~/.ssh/id_prod".to_string(), "~/.ssh/id_common".to_string()]
        );
        assert!(prod.profile.agent_forward);
        assert_eq!(prod.proxy_jump.as_deref(), Some("bastion"));
        assert_eq!(prod.profile.group.as_deref(), Some(IMPORTED_GROUP));

        let bastion = &imported[0];
        assert_eq!(bastion.profile.host, "jump.example.com");
        assert_eq!(bastion.profile.user, "fallback-user");
        assert_eq!(
            bastion.profile.proxy_command.as_deref(),
            Some("corkscrew proxy 8080 %h %p")
        );
    }

    #[test]
    fn import_skips_match_blocks_and_negations() {
        let root = temp_root("import-match");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host secure\n",
                "  HostName real.example.com\n",
                "Match host secure\n",
                "  User should-be-ignored\n",
                "Host web !web-staging\n",
                "  HostName web.example.com\n",
            ),
        )
        .unwrap();

        let imported = import_profiles_from(ssh.join("config"), &root);
        let names: Vec<_> = imported.iter().map(|i| i.profile.name.as_str()).collect();
        assert_eq!(names, vec!["secure", "web"]);
        let secure = imported
            .iter()
            .find(|i| i.profile.name == "secure")
            .unwrap();
        assert_eq!(secure.profile.user, "");
    }

    #[test]
    fn merge_upserts_by_name_preserving_user_fields_and_is_idempotent() {
        use crate::core::keychain::CredentialRef;
        use crate::core::ssh_profile::AuthMode;

        let root = temp_root("import-merge");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host prod\n  HostName 10.0.0.5\n  User deploy\nHost bastion\n  HostName jump\n",
        )
        .unwrap();

        let mut existing = vec![{
            let mut p = ManagedProfile::new("prod");
            p.host = "old-host".to_string();
            p.auth = AuthMode::Password;
            p.credential_ref = Some(CredentialRef::password("deploy", "10.0.0.5", 22));
            p.group = Some("My Servers".to_string());
            p
        }];
        let prod_id = existing[0].id;

        let imported = import_profiles_from(ssh.join("config"), &root);
        let stats = merge_imported(&mut existing, imported).stats;
        assert_eq!(
            stats,
            MergeStats {
                added: 1,
                updated: 1,
                unchanged: 0
            }
        );

        assert_eq!(existing.len(), 2);
        let prod = existing.iter().find(|p| p.name == "prod").unwrap();
        assert_eq!(prod.host, "10.0.0.5");
        assert_eq!(prod.id, prod_id);
        assert_eq!(prod.group.as_deref(), Some("My Servers"));
        assert_eq!(prod.auth, AuthMode::Password);
        assert!(prod.credential_ref.is_some());

        let bastion = existing.iter().find(|p| p.name == "bastion").unwrap();
        assert_eq!(bastion.group.as_deref(), Some(IMPORTED_GROUP));

        let snapshot = existing.clone();
        let imported_again = import_profiles_from(ssh.join("config"), &root);
        let stats = merge_imported(&mut existing, imported_again).stats;
        assert_eq!(existing, snapshot);
        // The same invariant the line above pins, said in the words the button
        // reports: a second import of an unedited file updates nothing.
        assert_eq!(
            stats,
            MergeStats {
                added: 0,
                updated: 0,
                unchanged: 2
            }
        );
    }

    /// #997: turning `Compression` off in ssh config and importing again has
    /// to reach the saved profile, not leave zlib stuck on it.
    #[test]
    fn reimport_replaces_algorithms_on_an_existing_host() {
        let root = temp_root("import-algorithms");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let config = ssh.join("config");
        std::fs::write(
            &config,
            "Host prod\n  HostName 10.0.0.5\n  Compression yes\n  Ciphers aes256-ctr\n",
        )
        .unwrap();

        let mut existing = Vec::new();
        merge_imported(&mut existing, import_profiles_from(config.clone(), &root));
        assert!(!existing[0].algorithms.compression.is_empty());
        assert_eq!(existing[0].algorithms.cipher, vec!["aes256-ctr"]);

        std::fs::write(&config, "Host prod\n  HostName 10.0.0.5\n").unwrap();
        let stats =
            merge_imported(&mut existing, import_profiles_from(config.clone(), &root)).stats;
        assert_eq!(
            stats,
            MergeStats {
                added: 0,
                updated: 1,
                unchanged: 0
            }
        );
        assert!(existing[0].algorithms.compression.is_empty());
        assert!(existing[0].algorithms.cipher.is_empty());
    }

    /// A blank compression list means "compressed" to the connection, so an
    /// explicit `Compression no` has to survive the import as `none` rather
    /// than collapse into the blank that would turn it back on.
    #[test]
    fn compression_no_imports_as_none_and_an_absent_line_as_blank() {
        let root = temp_root("import-compression-no");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let config = ssh.join("config");
        std::fs::write(
            &config,
            "Host lan\n  HostName 10.0.0.6\n  Compression no\nHost wan\n  HostName 10.0.0.7\n",
        )
        .unwrap();

        let mut existing = Vec::new();
        merge_imported(&mut existing, import_profiles_from(config, &root));
        let by_name = |name: &str| {
            existing
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .algorithms
                .compression
                .clone()
        };
        assert_eq!(by_name("lan"), vec!["none".to_string()]);
        assert!(by_name("wan").is_empty());
    }

    /// Hosts saved from `config`, on top of what `existing` holds.
    fn import_into(existing: &mut Vec<ManagedProfile>, root: &Path, config: &str) -> MergeStats {
        let file = root.join("config");
        std::fs::write(&file, config).unwrap();
        merge_imported(existing, import_profiles_from(file, root)).stats
    }

    fn named<'a>(profiles: &'a [ManagedProfile], name: &str) -> &'a ManagedProfile {
        profiles.iter().find(|p| p.name == name).unwrap()
    }

    fn unchanged(hosts: usize) -> MergeStats {
        MergeStats {
            unchanged: hosts,
            ..MergeStats::default()
        }
    }

    #[test]
    fn merge_resolves_proxy_jump_to_profile_id() {
        let root = temp_root("import-jump");
        let config = "Host prod\n  ProxyJump bastion\n\
                      Host staging\n  ProxyJump me@bastion:2222\n\
                      Host bastion\n  HostName jump\n  User me\n  Port 2222\n";
        let mut existing = Vec::new();
        import_into(&mut existing, &root, config);

        let bastion_id = named(&existing, "bastion").id;
        assert_eq!(named(&existing, "prod").jump_host, Some(bastion_id));
        assert_eq!(
            named(&existing, "staging").jump_host,
            Some(bastion_id),
            "the user and port are the saved host's own"
        );
    }

    /// One link to a saved host has room for one hop, and none for another
    /// user or port. What does not fit is kept as it was written.
    #[test]
    fn a_proxy_jump_that_is_more_than_a_saved_host_is_kept_as_written() {
        let root = temp_root("import-jump-text");
        for jump in [
            "admin@bastion.example.com",
            "bastion.example.com",
            "me@bastion:2222",
            "bastion:2222",
            "bastion,inner",
            "bastion:99999",
            "bastion,",
            ",bastion",
        ] {
            let config = format!("Host prod\n  ProxyJump {jump}\nHost bastion inner\n  Port 22\n");
            let mut existing = Vec::new();
            import_into(&mut existing, &root, &config);
            let prod = named(&existing, "prod");
            assert_eq!(
                (prod.jump_host, prod.proxy_jump.as_deref()),
                (None, Some(jump)),
                "{jump}"
            );

            let snapshot = existing.clone();
            assert_eq!(import_into(&mut existing, &root, &config), unchanged(3));
            assert_eq!(existing, snapshot, "{jump}");
        }
    }

    /// An import that cut the jump short, or lost it, is mended by the next
    /// one, which counts as a change.
    #[test]
    fn importing_again_mends_a_jump_an_older_import_lost() {
        let root = temp_root("import-jump-mend");
        let mut existing = vec![ManagedProfile::new("bastion"), ManagedProfile::new("prod")];
        for profile in &mut existing {
            profile.host = profile.name.clone();
        }
        let bastion_id = existing[0].id;
        for (older, jump) in [
            (None, "admin@bastion.example.com"),
            (Some(bastion_id), "me@bastion:2222"),
            (Some(bastion_id), "bastion,inner"),
        ] {
            existing[1].jump_host = older;
            existing[1].proxy_jump = None;
            let config = format!("Host prod\n  ProxyJump {jump}\nHost bastion\n");
            let stats = import_into(&mut existing, &root, &config);
            assert_eq!((stats.updated, stats.unchanged), (1, 1), "{jump}");
            assert_eq!(existing[1].jump_host, None);
            assert_eq!(existing[1].proxy_jump.as_deref(), Some(jump));
        }
    }

    #[test]
    fn a_jump_host_somebody_chose_survives_an_import() {
        let root = temp_root("import-jump-chosen");
        let import = |existing: &mut Vec<ManagedProfile>, jump: &str| {
            import_into(
                existing,
                &root,
                &format!("Host prod\n  ProxyJump {jump}\nHost bastion\n"),
            )
        };
        let mut existing = vec![ManagedProfile::new("gateway")];
        import(&mut existing, "bastion");
        let gateway_id = named(&existing, "gateway").id;
        let bastion_id = named(&existing, "bastion").id;
        let choose = |existing: &mut Vec<ManagedProfile>, jump: Option<Uuid>, marked: bool| {
            let prod = existing.iter_mut().find(|p| p.name == "prod").unwrap();
            prod.jump_host = jump;
            prod.proxy_jump = None;
            prod.jump_chosen = marked;
        };

        // Another host than the file's, saved by this version or by one that
        // did not mark it.
        for marked in [true, false] {
            choose(&mut existing, Some(gateway_id), marked);
            for jump in ["bastion", "me@bastion:2222", "nobody.example.com"] {
                assert_eq!(import(&mut existing, jump), unchanged(2), "{jump}");
                let prod = named(&existing, "prod");
                assert_eq!(
                    (prod.jump_host, &prod.proxy_jump),
                    (Some(gateway_id), &None)
                );
            }
        }
        // The saved host, where the file has its own user and port for it.
        choose(&mut existing, Some(bastion_id), true);
        import(&mut existing, "me@bastion:2222");
        assert_eq!(named(&existing, "prod").jump_host, Some(bastion_id));
        // No jump at all.
        choose(&mut existing, None, true);
        import(&mut existing, "bastion");
        let prod = named(&existing, "prod");
        assert_eq!((prod.jump_host, &prod.proxy_jump), (None, &None));

        // A choice that is not saved any more has nothing left to keep.
        choose(&mut existing, Some(Uuid::new_v4()), true);
        assert_eq!(import(&mut existing, "bastion").updated, 1);
        assert_eq!(named(&existing, "prod").jump_host, Some(bastion_id));
    }

    /// What came from the file follows the file.
    #[test]
    fn an_imported_jump_changes_with_the_file() {
        let root = temp_root("import-jump-follow");
        let mut existing = Vec::new();
        for jump in ["bastion", "other", "a,b", "bastion"] {
            let config = format!("Host prod\n  ProxyJump {jump}\nHost bastion other\n  User me\n");
            import_into(&mut existing, &root, &config);
            let link = existing.iter().find(|p| p.name == jump).map(|p| p.id);
            let prod = named(&existing, "prod");
            assert_eq!(prod.jump_host, link, "{jump}");
            assert_eq!(prod.proxy_jump.as_deref(), Some(jump));
        }
    }

    /// `Host *` sends everything through the bastion, the bastion included. A
    /// host cannot be the way to itself, so it is saved with no jump.
    #[test]
    fn a_bastion_named_for_every_host_is_not_its_own_jump() {
        let root = temp_root("import-jump-self");
        let mut existing = Vec::new();
        import_into(
            &mut existing,
            &root,
            "Host prod bastion\n  User me\nHost *\n  ProxyJump bastion\n",
        );
        let bastion = named(&existing, "bastion");
        assert_eq!((bastion.jump_host, &bastion.proxy_jump), (None, &None));
        assert_eq!(named(&existing, "prod").jump_host, Some(bastion.id));
    }

    #[test]
    fn hostname_percent_h_expands_to_the_alias() {
        let root = temp_root("resolve-percent-h");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host web1\n  HostName %h.internal.example\n  User me\n",
        )
        .unwrap();
        let resolved = resolve_alias_to_profile_from(ssh.join("config"), &root, "web1").unwrap();
        assert_eq!(resolved.profile.host, "web1.internal.example");

        assert_eq!(expand_hostname_tokens("%h.x", "a"), "a.x");
        assert_eq!(expand_hostname_tokens("100%%", "a"), "100%");
        assert_eq!(expand_hostname_tokens("%q", "a"), "%q");
    }

    #[test]
    fn hash_only_comments_whole_lines_not_values() {
        let root = temp_root("resolve-hash");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "# a comment\n",
                "Host dev\n",
                "  ProxyCommand connect -H proxy#1 %h %p\n",
                "  # indented comment\n",
                "  User me\n",
            ),
        )
        .unwrap();
        let resolved = resolve_alias_to_profile_from(ssh.join("config"), &root, "dev").unwrap();
        assert_eq!(
            resolved.profile.proxy_command.as_deref(),
            Some("connect -H proxy#1 %h %p")
        );
        assert_eq!(resolved.profile.user, "me");
    }

    #[test]
    fn resolve_alias_maps_native_fields() {
        let root = temp_root("resolve-native");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host prod\n",
                "  HostName 10.0.0.5\n",
                "  User deploy\n",
                "  Port 2222\n",
                "  IdentityFile ~/.ssh/id_prod\n",
                "  ProxyJump me@bastion:2200\n",
                "  ConnectTimeout 15\n",
                "  ServerAliveInterval 30\n",
                "  ServerAliveCountMax 4\n",
                "  Ciphers aes256-ctr,aes128-ctr\n",
                "  MACs hmac-sha2-256\n",
                "  KexAlgorithms curve25519-sha256\n",
                "  HostKeyAlgorithms ssh-ed25519\n",
                "  Compression yes\n",
                "  StrictHostKeyChecking no\n",
                "  LocalForward 8080 localhost:80\n",
                "  RemoteForward 9000 127.0.0.1:3000\n",
                "  DynamicForward 1080\n",
            ),
        )
        .unwrap();

        let resolved = resolve_alias_to_profile_from(ssh.join("config"), &root, "prod").unwrap();
        let p = &resolved.profile;
        assert_eq!(p.host, "10.0.0.5");
        assert_eq!(p.user, "deploy");
        assert_eq!(p.port, 2222);
        assert_eq!(p.identity_files, vec!["~/.ssh/id_prod".to_string()]);
        assert_eq!(resolved.proxy_jump.as_deref(), Some("me@bastion:2200"));
        assert_eq!(p.connect_timeout_s, Some(15));
        assert_eq!(p.keepalive_interval_s, Some(30));
        assert_eq!(p.keepalive_count_max, Some(4));
        assert_eq!(p.algorithms.cipher, vec!["aes256-ctr", "aes128-ctr"]);
        assert_eq!(p.algorithms.mac, vec!["hmac-sha2-256"]);
        assert_eq!(p.algorithms.kex, vec!["curve25519-sha256"]);
        assert_eq!(p.algorithms.hostkey, vec!["ssh-ed25519"]);
        assert!(!p.algorithms.compression.is_empty());
        assert_eq!(p.verify_host_keys, Some(false));
        assert!(p.group.is_none());
        assert!(p.credential_ref.is_none());

        let forwards = &p.forwards;
        assert_eq!(forwards.len(), 3);
        assert_eq!(forwards[0].kind, ForwardKind::Local);
        assert_eq!(forwards[0].bind, HostPort::new("127.0.0.1", 8080));
        assert_eq!(forwards[0].target, HostPort::new("localhost", 80));
        assert_eq!(forwards[1].kind, ForwardKind::Remote);
        assert_eq!(forwards[1].bind, HostPort::new("127.0.0.1", 9000));
        assert_eq!(forwards[1].target, HostPort::new("127.0.0.1", 3000));
        assert_eq!(forwards[2].kind, ForwardKind::Dynamic);
        assert_eq!(forwards[2].bind, HostPort::new("127.0.0.1", 1080));
    }

    #[test]
    fn resolve_alias_drops_algorithm_modifier_syntax() {
        let root = temp_root("resolve-modifiers");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host m\n  HostName h\n  Ciphers +aes256-gcm@openssh.com\n",
        )
        .unwrap();
        let resolved = resolve_alias_to_profile_from(ssh.join("config"), &root, "m").unwrap();
        assert!(resolved.profile.algorithms.cipher.is_empty());
    }

    #[test]
    fn resolve_alias_wildcard_only_and_unknown() {
        let root = temp_root("resolve-wildcard");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("config"), "Host *\n  User fallback\n").unwrap();

        let resolved =
            resolve_alias_to_profile_from(ssh.join("config"), &root, "example.com").unwrap();
        assert_eq!(resolved.profile.host, "example.com");
        assert_eq!(resolved.profile.user, "fallback");

        assert!(resolve_alias_to_profile_from(root.join("missing"), &root, "whatever").is_none());
    }

    #[test]
    fn resolve_alias_proxy_jump_can_resolve_recursively() {
        let root = temp_root("resolve-jump");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            "Host prod\n  HostName 10.0.0.5\n  ProxyJump bastion\nHost bastion\n  HostName jump.example.com\n  User jumper\n",
        )
        .unwrap();

        let prod = resolve_alias_to_profile_from(ssh.join("config"), &root, "prod").unwrap();
        assert_eq!(prod.proxy_jump.as_deref(), Some("bastion"));
        let bastion = resolve_alias_to_profile_from(ssh.join("config"), &root, "bastion").unwrap();
        assert_eq!(bastion.profile.host, "jump.example.com");
        assert_eq!(bastion.profile.user, "jumper");
    }

    #[test]
    fn report_groups_ignored_options_by_keyword_as_the_file_spells_them() {
        let root = temp_root("report-ignored");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host prod web\n",
                "  HostName 10.0.0.5\n",
                "  IdentityAgent /run/agent.sock\n",
                "  CertificateFile ~/.ssh/id-cert.pub\n",
                "Host db\n",
                "  identityagent /run/other.sock\n",
                "  AddKeysToAgent yes\n",
                "Host *\n",
                "  SendEnv LANG\n",
                "Match host prod\n",
                "  PKCS11Provider /usr/lib/x.so\n",
            ),
        )
        .unwrap();

        let report = import_report_from(ssh.join("config"), &root);
        assert!(report.source_read);
        assert_eq!(report.files_read, 1);
        let ignored: Vec<(&str, Vec<&str>)> = report
            .ignored
            .iter()
            .map(|opt| {
                (
                    opt.option.as_str(),
                    opt.hosts.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            ignored,
            vec![
                ("AddKeysToAgent", vec!["db"]),
                ("CertificateFile", vec!["prod", "web"]),
                // One entry despite the two spellings, under the first of them,
                // and one entry per host rather than one per `Host` line.
                ("IdentityAgent", vec!["db", "prod", "web"]),
            ]
        );
    }

    #[test]
    fn every_supported_keyword_is_kept() {
        let root = temp_root("report-supported");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host everything\n",
                "  HostName 10.0.0.5\n",
                "  User deploy\n",
                "  Port 2222\n",
                "  IdentityFile ~/.ssh/id_prod\n",
                "  ProxyJump bastion\n",
                "  ProxyCommand nc %h %p\n",
                "  ForwardAgent yes\n",
                "  ConnectTimeout 15\n",
                "  ServerAliveInterval 30\n",
                "  ServerAliveCountMax 4\n",
                "  Ciphers aes256-ctr\n",
                "  MACs hmac-sha2-256\n",
                "  KexAlgorithms curve25519-sha256\n",
                "  HostKeyAlgorithms ssh-ed25519\n",
                "  Compression yes\n",
                "  StrictHostKeyChecking no\n",
                "  LocalForward 8080 localhost:80\n",
                "  RemoteForward 9000 127.0.0.1:3000\n",
                "  DynamicForward 1080\n",
            ),
        )
        .unwrap();

        let report = import_report_from(ssh.join("config"), &root);
        assert_eq!(report.ignored, Vec::new());
    }

    /// A host saved by a tty7 that had the option keeps it, unused as it is.
    #[test]
    fn x11_forwarding_is_reported_as_unsupported_and_not_imported() {
        let root = temp_root("report-x11");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host plain\n",
                "  ForwardX11 no\n",
                "Host graphical\n",
                "  ForwardX11 yes\n",
            ),
        )
        .unwrap();

        let report = import_report_from(ssh.join("config"), &root);
        assert_eq!(
            report.ignored,
            [IgnoredOption {
                option: "ForwardX11 yes".into(),
                hosts: vec!["graphical".into()],
            }]
        );
        assert!(report.profiles.iter().all(|host| !host.profile.x11));

        let mut saved = ManagedProfile::new("graphical".to_string());
        saved.x11 = true;
        let mut saved = vec![saved];
        merge_imported(&mut saved, report.profiles);
        assert!(saved.iter().any(|p| p.name == "graphical" && p.x11));
    }

    /// `ForwardAgent` can name the socket of another agent than the one tty7
    /// signs in with. That one must not be forwarded in its place.
    #[test]
    fn forwarding_another_agent_is_reported_as_unsupported() {
        let root = temp_root("report-other-agent");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            concat!(
                "Host off\n",
                "  ForwardAgent no\n",
                "Host on\n",
                "  ForwardAgent Yes\n",
                "Host other\n",
                "  ForwardAgent /run/other-agent.sock\n",
                "Host spaces\n",
                "  ForwardAgent = \"/run/other agent.sock\"\n",
                "Host same\n",
                "  ForwardAgent=/run/other-agent.sock\n",
                "  ForwardX11 = yes\n",
            ),
        )
        .unwrap();

        let report = import_report_from(ssh.join("config"), &root);
        let ignored = report.ignored.iter();
        let ignored: Vec<_> = ignored
            .map(|opt| (opt.option.as_str(), opt.hosts.join(" ")))
            .collect();
        assert_eq!(
            ignored,
            [
                ("ForwardAgent /run/other agent.sock", "spaces".to_string()),
                (
                    "ForwardAgent /run/other-agent.sock",
                    "other same".to_string()
                ),
                ("ForwardX11 yes", "same".to_string()),
            ]
        );
        let forwards = report.profiles.iter().filter(|h| h.profile.agent_forward);
        let forwards: Vec<_> = forwards.map(|h| h.profile.name.as_str()).collect();
        assert_eq!(forwards, ["on"]);
    }

    #[test]
    fn report_says_when_the_root_config_could_not_be_read() {
        let root = temp_root("report-missing");
        let missing = root.join(".ssh/config");

        let report = import_report_from(missing.clone(), &root);
        assert_eq!(report.source, missing);
        assert!(!report.source_read);
        assert_eq!(report.files_read, 0);
        assert!(report.profiles.is_empty());
    }

    #[test]
    fn a_wildcard_only_config_was_still_read() {
        let root = temp_root("report-wildcard");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("config"), "Host *\n  User fallback\n").unwrap();

        let report = import_report_from(ssh.join("config"), &root);
        assert!(report.source_read);
        assert_eq!(report.files_read, 1);
        assert!(report.profiles.is_empty());
        assert!(report.ignored.is_empty());
    }

    #[test]
    fn a_parse_reports_every_file_it_read_not_just_how_many() {
        // What the alias cache has to watch (#525): an edit to an included
        // file changes nothing about the file that included it, so a cache
        // holding one mtime cannot see it. It can only stat what the parse
        // says it read.
        let root = temp_root("include-stamps");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
        std::fs::write(ssh.join("config"), "Include conf.d/*\nHost root\n").unwrap();
        std::fs::write(ssh.join("conf.d/work"), "Host work\n").unwrap();

        let parsed = parse_config(&ssh.join("config"), &root);
        let mut files = parsed.files.clone();
        files.sort();
        assert_eq!(
            files,
            vec![ssh.join("conf.d/work"), ssh.join("config")],
            "the included file is as much a source as the root"
        );
    }

    #[test]
    fn an_alias_added_to_an_included_file_is_seen_without_touching_the_root() {
        // The recovery direction of #525, which is the one that strands a
        // user: the alias is gone, its workspaces park, the user puts it back
        // in the file where it lived — and nothing about `~/.ssh/config`
        // changed, so a root-only cache keeps answering "still gone".
        let root = temp_root("include-recovery");
        let ssh = root.join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
        std::fs::write(ssh.join("config"), "Include conf.d/*\nHost root\n").unwrap();
        std::fs::write(ssh.join("conf.d/work"), "Host elsewhere\n").unwrap();

        let cfg = ssh.join("config");
        let mut cache = AliasCache::default();
        assert!(
            !cache.resolves(&cfg, &root, "work"),
            "the alias is not in the config yet"
        );

        std::fs::write(ssh.join("conf.d/work"), "Host work\n").unwrap();
        edited_just_now(&ssh.join("conf.d/work"));
        assert!(
            cache.resolves(&cfg, &root, "work"),
            "an alias put back in an included file is found again, \
             though the root config never changed"
        );
    }

    /// Make a write that has just happened look like one, on a filesystem
    /// whose clock is coarser than this test is fast.
    ///
    /// Windows stamps files from a clock that ticks about every 15ms, so two
    /// writes as close together as the ones above can share an mtime — and a
    /// cache keyed on mtime is then right to say nothing changed. A real edit
    /// arrives at human speed, and the poll behind this cache runs at 4Hz, so
    /// the collision is an artefact of the test rather than something a user
    /// can reach. Stated by hand instead of slept out.
    fn edited_just_now(path: &Path) {
        let f = std::fs::File::options().write(true).open(path).unwrap();
        let ahead = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        f.set_modified(ahead).unwrap();
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tty7-ssh-config-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
