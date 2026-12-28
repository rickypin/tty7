use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::protocol::{MAX_FRAME, read_frame, write_frame};

/// The control dialect this build speaks. A peer that answers the hello with a
/// different number is refused outright, and the number is half of the remote
/// server's filename (`tty7-server-c{control}p{protocol}`), so moving it also
/// makes a client install the server that matches instead of trusting the one
/// already sitting at that path.
///
/// Move it whenever a variant is added to or removed from [`ControlRequest`],
/// [`ReplyOk`] or [`ControlEvent`]. The [`feature`] strings cover only what a
/// peer can safely ignore — a field added to a message it already decodes. A
/// request it has never heard of is not ignorable: the frame fails to decode
/// and the read loop that failed on it takes the whole link down, which is how
/// a remote workspace opens with no tabs and a git detail pane never fills.
///
/// v6 pays off the drift since v5, which was most of the dialect: the machine
/// tree replaced `WorkspaceList`/`Get`/`Put`/`Delete` with `WorkspaceTree`,
/// `MachineGet` and the tab/pane verbs, `GitStream` arrived with its chunk and
/// end events, and `ReplyOk::Attached` and `FileMeta` went away. All of it
/// shipped against a number that never moved, so every one of those servers
/// still answers the hello and then drops the link on the first call.
///
/// v7 changes no message at all. It is here so that the handling of a dialect
/// refusal — the parked strip, its Update Server button, and the installer
/// refusing to kill a server it has nothing to replace with — can be exercised
/// against the v6 servers already deployed. A number is the only way to reach
/// that path, and a mismatch nobody can reproduce is a mismatch nobody can fix.
///
/// v8 added the project verbs; v9 takes them back out. The dialect this build
/// speaks is v7's again, message for message, but the number does not go back
/// to 7 with it: v8 is deployed, and a number that moves backwards stops being
/// an identity and becomes a coincidence. A 7 on the wire would then mean
/// either "before projects" or "after them" depending on which build put it
/// there, and the handshake — which has nothing but the number — cannot tell
/// the two apart. A v8 peer meeting this one must be turned away, and only a
/// number it has never seen does that.
///
/// v10, like v7, changes no message. It moves because the number is also the
/// only thing that makes a client replace the server on a remote host: a
/// same-dialect install trusts whatever binary already sits at
/// `tty7-server-c9p6`, and "Update Server" only restarts that same file. So
/// daemon-side fixes shipped under v9 — modes restored on re-attach (#828),
/// the replay ring and clipboard sniffer that never cut an escape sequence in
/// half (#857) — would have stayed on this machine and never reached a remote
/// one. A new filename is what gets them uploaded, at the price of one Update
/// Server per host, which ends the sessions on it.
///
/// v11 replaces the sidebar's hand-made groups. A tab now names a pinned group
/// by id (`TabSetGroup` carries a `GroupId`, not a string), the groups
/// themselves live on the workspace and move as `WorkspaceSetGroups` and
/// `LayoutDelta::GroupsChanged`, and a v10 peer can decode none of that.
///
/// v12 adds `AgentSessions`: the search's Sessions tab in a remote workspace
/// lists the coding-agent sessions of the machine the workspace is on.
pub const CONTROL_VERSION: u32 = 12;

const DIALECT_MARKER: &str = "speaks control v";

fn dialect_refusal(peer_build: &str, peer: u32, ours: u32) -> String {
    format!("control peer (build {peer_build}) {DIALECT_MARKER}{peer}, this build speaks v{ours}")
}

/// Whether this is a refusal over the control dialect — the whole shape of one,
/// not just the marker.
///
/// Every reader of a `true` here goes on to restate the refusal with
/// [`parse_dialect_refusal`], and one of them parks a link in a state only a
/// person can leave. Two predicates for one question is how those two come
/// apart: a message carrying the marker in some other shape would be parked on
/// and then shown as the raw protocol wording it was supposed to replace.
pub fn is_dialect_refusal(message: &str) -> bool {
    parse_dialect_refusal(message).is_some()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialectRefusal {
    pub peer_build: String,
    pub peer: u32,
    pub ours: u32,
}

pub fn parse_dialect_refusal(message: &str) -> Option<DialectRefusal> {
    const OPEN: &str = "control peer (build ";
    const TAIL: &str = ", this build speaks v";

    let rest = &message[message.find(OPEN)? + OPEN.len()..];
    let (peer_build, rest) = rest.split_once(") ")?;
    let rest = rest.strip_prefix(DIALECT_MARKER)?;
    let (peer, rest) = rest.split_once(TAIL)?;
    let ours: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some(DialectRefusal {
        peer_build: peer_build.to_string(),
        peer: peer.parse().ok()?,
        ours: ours.parse().ok()?,
    })
}

pub fn server_instance() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

pub fn server_started() -> Instant {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    *STARTED.get_or_init(Instant::now)
}

pub const WATCH_BURST_CAP: usize = 1024;

pub const WATCH_COALESCE_WINDOW: Duration = Duration::from_millis(100);

pub mod kind {

    pub const HELLO: u8 = 60;
    pub const REQUEST: u8 = 61;
    pub const REQUEST_BLOB: u8 = 62;
    pub const CANCEL: u8 = 63;

    pub const HELLO_OK: u8 = 60;
    pub const RESPONSE: u8 = 61;
    pub const RESPONSE_BLOB: u8 = 62;
    pub const EVENT: u8 = 63;
}

pub const GIT_STREAM_CHUNK: usize = 64 * 1024;

pub const GIT_STREAM_CHUNK_MAX: usize = crate::daemon::protocol::MAX_FRAME / 2;

pub const GIT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

pub const MAX_CONCURRENT_GIT_STREAMS: usize = 8;

pub mod feature {
    pub const CONTROL: &str = "control";
    pub const HOST_RPC: &str = "host-rpc";
    pub const MACHINE_TREE: &str = "machine-tree";
    pub const STDIO_BRIDGE: &str = "stdio-bridge";
    /// The peer can say what is running inside one of its panes, and what that
    /// is listening on. Without it a remote pane's processes and ports are
    /// simply unknown here: the pane lives in the peer's registry, and the
    /// local daemon this client would otherwise ask has never heard of it.
    pub const PANE_PROCS: &str = "pane-procs";
    /// The peer can put a tab to sleep: mark it in the tree and stop its panes
    /// while keeping their screens (#762). Needs both a tree and panes, so a
    /// peer serving either alone does not say it.
    pub const TAB_HIBERNATE: &str = "tab-hibernate";
    /// The peer answers [`ControlRequest::SearchContent`] — find in files for
    /// the right panel's Search tab. A peer without it has never heard of the
    /// request, and sending it would take the link down, so a client asks for
    /// the name first and tells the user the server needs updating instead.
    pub const CONTENT_SEARCH: &str = "content-search";
    /// The peer keeps each workspace's recently closed tabs in its tree and
    /// answers [`ControlRequest::TabCloseRemembered`] and
    /// [`ControlRequest::TabReopen`] (#1021). Like [`TAB_HIBERNATE`] it needs
    /// a tree and panes both — the entry and the screens it restores from.
    /// Without it a client closes and reopens tabs the way it always did, from
    /// a list of its own that ends with the window.
    pub const CLOSED_TABS: &str = "closed-tabs";
    /// The peer supports virtual agent sessions: summaries in the machine
    /// tree and the `AgentSessionChanged`/`AgentSessionRemoved` layout deltas.
    pub const AGENT_SESSIONS: &str = "agent-sessions";
    /// Additive allow/deny decision replies for virtual sessions. Declared only
    /// by connections that understand the request/reply variants; mobile
    /// gateways and other default host-RPC peers do not declare it.
    pub const AGENT_SESSION_DECISIONS: &str = "agent-session-decisions";
    /// The peer can queue user text to a virtual session whose host reported
    /// the `input_channel` capability. Advertised only by a daemon with a
    /// local registry; requests are never forwarded over a peer link.
    pub const AGENT_SESSION_INPUT: &str = "agent-session-input";
}

pub use crate::host::{
    ContentLimits, ContentQuery, ContentResults, Entry, MTime, Meta, Output, SearchHit,
};

pub use crate::core::shells::{DetectedShell, ShellInventory};

pub use crate::core::agent_input::{
    AgentSessionInputAck, AgentSessionInputCapabilityAck, AgentSessionInputLimits,
    AgentSessionInputState, AgentSessionInputStatusReply,
};
pub use crate::core::agent_session::{
    AgentSessionDecision, AgentSessionEventKind, AgentSessionId, AgentSessionIdentity,
    AgentSessionLogEntry, AgentSessionSummary, ParentRef, ReportedBy, SessionCapabilities,
    SessionGroup, SessionOutcome, WaitingKind, WaitingSummary,
};
pub use crate::core::machine::{
    Axis, LayoutDelta, Machine, PaneSeed, ReopenedTab, Side, Tab, TabId,
};
pub use crate::core::session::WorkspaceId;
use crate::core::tool_operation::ToolOperation;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRequest {
    Ping,

    ReadDir {
        dir: String,
        root: Option<String>,
    },
    Stat {
        path: String,
    },
    Exists {
        path: String,
    },
    Canonicalize {
        path: String,
    },
    ReadFile {
        path: String,
        max_bytes: u64,
    },
    Search {
        roots: Vec<String>,
        query: String,
        limit: u64,
        max_dirs: u64,
        show_hidden: bool,
    },
    /// Find in files. Gated on [`feature::CONTENT_SEARCH`].
    SearchContent {
        roots: Vec<String>,
        query: ContentQuery,
        limits: ContentLimits,
    },

    WriteFile {
        path: String,
    },
    CreateFileNew {
        path: String,
    },
    CreateDir {
        path: String,
        recursive: bool,
    },
    Rename {
        from: String,
        to: String,
    },
    Remove {
        path: String,
        recursive: bool,
    },

    RepoRoot {
        path: String,
    },
    Git {
        cwd: String,
        args: Vec<String>,
    },
    GitStream {
        id: u64,
        cwd: String,
        args: Vec<String>,
    },

    Shells,

    /// Past coding-agent sessions on this machine. `known_dirs` are the
    /// client's open directories there, which place Cursor's chats.
    AgentSessions {
        known_dirs: Vec<String>,
    },

    /// Lifecycle report for a virtual agent session. Gated on
    /// [`feature::AGENT_SESSIONS`].
    AgentSessionReport {
        report: AgentSessionReport,
    },
    /// Read one session's in-memory event ring from its owning daemon. Gated on
    /// [`feature::AGENT_SESSIONS`]; a remote client may forward it one hop
    /// across an authenticated host/peer boundary when both ends advertise it.
    AgentSessionLog {
        id: AgentSessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Dismiss an ended or lost virtual session. Gated on
    /// [`feature::AGENT_SESSIONS`].
    AgentSessionDismiss {
        id: AgentSessionId,
    },
    /// Answer one pending permission/question with allow or deny. Gated on
    /// [`feature::AGENT_SESSION_DECISIONS`] in addition to
    /// [`feature::AGENT_SESSIONS`].
    AgentSessionDecision {
        id: AgentSessionId,
        request_id: String,
        decision: AgentSessionDecision,
    },
    /// A host reports that its input channel is ready for this session. Gated
    /// on [`feature::AGENT_SESSIONS`] and
    /// [`feature::AGENT_SESSION_INPUT`]. The text-bearing request below is
    /// only ever sent by a client that saw [`feature::AGENT_SESSION_INPUT`]
    /// in [`ControlHelloOk::features`].
    AgentSessionInputCapability {
        id: AgentSessionId,
        version: u32,
    },
    /// Queue raw user text for a host that advertised `input_channel`. Gated
    /// on [`feature::AGENT_SESSIONS`] and
    /// [`feature::AGENT_SESSION_INPUT`]; never forwarded to a remote peer.
    AgentSessionInput {
        id: AgentSessionId,
        text: String,
    },
    /// Read the queued/accepted/expired state of one submitted message. Gated
    /// like [`ControlRequest::AgentSessionInput`].
    AgentSessionInputStatus {
        id: AgentSessionId,
        message_id: String,
    },

    WatchOpen {
        dirs: Vec<String>,
    },
    WatchSet {
        id: u64,
        dirs: Vec<String>,
    },
    WatchClose {
        id: u64,
    },

    WorkspaceAttach {
        id: String,
    },
    WorkspaceDetach {
        id: String,
    },

    GuiOpen {
        path: Option<String>,
        /// A workspace that already exists on this machine, for the GUI to
        /// open a window onto. Without it the GUI picks its own — which is
        /// what `tty7 [PATH]` wants, and what a workspace the CLI just made
        /// does not: that one has an id, and any other window would be the
        /// wrong one.
        #[serde(default)]
        workspace: Option<WorkspaceId>,
    },

    MachineGet,
    WorkspaceTree {
        workspace: WorkspaceId,
    },
    WorkspaceCreate {
        name: Option<String>,
        #[serde(default)]
        workspace: Option<WorkspaceId>,
    },
    WorkspaceRename {
        workspace: WorkspaceId,
        name: Option<String>,
    },
    WorkspaceRemove {
        workspace: WorkspaceId,
    },
    WorkspaceTouch {
        workspace: WorkspaceId,
    },
    WorkspaceSetActiveTab {
        workspace: WorkspaceId,
        tab: TabId,
    },
    TabCreate {
        workspace: WorkspaceId,
        at: Option<u64>,
        pane: PaneSeed,
        #[serde(default)]
        tab: Option<TabId>,
    },
    TabClose {
        workspace: WorkspaceId,
        tab: TabId,
    },
    /// Close a tab into the workspace's recently-closed list rather than for
    /// good: the peer stops its panes keeping their screens, so a later
    /// [`Self::TabReopen`] — from any client, after any restart — can put it
    /// back. `panes` is every pane the client held in the tab; any the tree
    /// never recorded there are ended outright. Answers the panes stopped.
    /// Gated on [`feature::CLOSED_TABS`].
    TabCloseRemembered {
        workspace: WorkspaceId,
        tab: TabId,
        #[serde(default)]
        panes: Vec<u64>,
    },
    /// Take the named closed tab, or the most recently closed one, off the
    /// workspace's list and answer it with its panes' records, for the client
    /// to rebuild. Answers [`ReplyOk::ReopenedTab`]. Gated on
    /// [`feature::CLOSED_TABS`].
    TabReopen {
        workspace: WorkspaceId,
        #[serde(default)]
        tab: Option<TabId>,
    },
    TabRename {
        workspace: WorkspaceId,
        tab: TabId,
        name: Option<String>,
    },
    TabMove {
        workspace: WorkspaceId,
        tab: TabId,
        to: u64,
    },
    TabSetGroup {
        workspace: WorkspaceId,
        tab: TabId,
        group: Option<crate::core::group_key::GroupId>,
        /// The auto group the tab last resolved to — see `Tab::last_auto`.
        #[serde(default)]
        last_auto: Option<crate::core::group_key::AutoKey>,
    },
    /// The workspace's pinned sidebar groups and folds, replaced whole.
    WorkspaceSetGroups {
        workspace: WorkspaceId,
        groups: crate::core::group_key::WorkspaceGroups,
    },
    /// Put a tab to sleep or mark it awake. Going to sleep, the peer also
    /// stops every pane the tab holds, keeping each one's screen on disk for
    /// the wake to restore; waking only clears the mark, because the panes a
    /// wake brings up are spawned by the client like any restored pane.
    /// Answers the tab's panes. Gated on [`feature::TAB_HIBERNATE`].
    TabSetHibernated {
        workspace: WorkspaceId,
        tab: TabId,
        hibernated: bool,
    },
    PaneSplit {
        workspace: WorkspaceId,
        pane: u64,
        axis: Axis,
        ratio: f32,
        new: PaneSeed,
        first: bool,
    },
    PaneClose {
        workspace: WorkspaceId,
        pane: u64,
    },
    PaneSetRatio {
        workspace: WorkspaceId,
        tab: TabId,
        path: Vec<Side>,
        ratio: f32,
    },
    PaneMove {
        workspace: WorkspaceId,
        pane: u64,
        to: u64,
        axis: Axis,
        first: bool,
    },
    PaneReplace {
        workspace: WorkspaceId,
        old: u64,
        new: PaneSeed,
    },

    AgentStates,
    /// What is running inside one of the peer's panes, and what it is
    /// listening on. `pane_id` is the peer's own id for it — the same one the
    /// client spawned the pane with.
    PaneProcs {
        pane_id: u64,
    },
    Routes,
    Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentState {
    pub pane_id: u64,
    #[serde(default, deserialize_with = "crate::core::newer::or_none")]
    pub agent: Option<crate::core::cli_agent::CLIAgent>,
    pub state: crate::core::cli_agent::AgentSessionState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteInfo {
    pub key: String,
    pub kind: String,
    pub connected: bool,
}

impl RouteInfo {
    /// The host a link reaches: `build-box` in `me@build-box:22`. `None` for a
    /// key of another shape.
    pub fn host(&self) -> Option<&str> {
        let first = self.key.split('|').next()?;
        let after_user = first.split('@').nth(1)?;
        after_user.split(':').next()
    }

    /// Rebuilds the target to route to this link over the local server, from
    /// its key.
    ///
    /// Routing over a link the server already holds only needs the key's
    /// `user@host:port` — the link is found by it and its credentials are
    /// never used again — so an `auto` auth mode stands in for the profile's.
    /// Nor does the key say how the link was made, so it will do either way. If
    /// it is gone by then, the new one has its host key checked.
    /// A jump/proxy chain would need the whole chain rebuilt, which the key
    /// alone cannot do yet.
    pub fn target(&self) -> Result<crate::daemon::router::RouteTarget, String> {
        let unrecognized = || format!("unrecognized machine key '{}'", self.key);
        if self.kind != "ssh" {
            return Err(format!(
                "machine '{}' is a {} link — tty7 can only route over ssh links yet",
                self.key, self.kind
            ));
        }
        if self.key.contains('|') {
            return Err(format!(
                "machine '{}' is reached through a jump/proxy chain, which cannot be rebuilt \
                 from the link key yet — use the GUI for this machine",
                self.key
            ));
        }
        let (user, rest) = self.key.split_once('@').ok_or_else(unrecognized)?;
        let (host, port) = rest.rsplit_once(':').ok_or_else(unrecognized)?;
        let port: u16 = port.parse().map_err(|_| unrecognized())?;
        let spec = serde_json::from_value(serde_json::json!({
            "user": user,
            "host": host,
            "port": port,
            "auth_mode": "auto",
            "accept_unchecked_link": true,
        }))
        .map_err(|e| e.to_string())?;
        Ok(crate::daemon::router::RouteTarget::Ssh(Box::new(spec)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatus {
    pub pid: u32,
    pub uptime_secs: u64,
    pub panes: u64,
    pub control_version: u32,
    pub protocol_version: u32,
    #[serde(default)]
    pub build: String,
    #[serde(default)]
    pub socket: String,
}

impl ServerStatus {
    /// The config directory that the server goes by, on its own machine and
    /// spelled its way, as [`Self::socket`] tells it. `None` where that has
    /// another name than in the config directory, which is so where the path in
    /// there would be too long for a socket.
    ///
    /// One that was told by `TTY7_CONTROL_SOCK` to listen in another directory,
    /// under the usual name, cannot be told from one that has its config there.
    /// So this is good for looking for something that is there or is not, and
    /// not for making anything.
    pub fn config_dir(&self) -> Option<&str> {
        ["control.sock", "control.port"].iter().find_map(|file| {
            let dir = self.socket.strip_suffix(file)?;
            let dir = dir.strip_suffix(['/', '\\'])?;
            (!dir.is_empty()).then_some(dir)
        })
    }
}

impl std::fmt::Debug for ControlRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Raw input text must never appear in debug output or logs. Every
        // other field keeps its serialized shape; the one sensitive field is
        // replaced by its byte count.
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(input) = value
            .as_object_mut()
            .and_then(|root| root.get_mut("agent_session_input"))
            .and_then(|v| v.as_object_mut())
            && let Some(text) = input.get("text").and_then(|v| v.as_str())
        {
            let len = text.len();
            input.insert(
                "text".to_string(),
                serde_json::Value::String(format!("<redacted: {len} bytes>")),
            );
        }
        write!(f, "ControlRequest({value})")
    }
}

impl ControlRequest {
    pub fn deadline(&self) -> Duration {
        use ControlRequest::*;
        match self {
            Ping => Duration::from_secs(5),
            ReadDir { .. }
            | Stat { .. }
            | Exists { .. }
            | Canonicalize { .. }
            | RepoRoot { .. }
            | WatchOpen { .. }
            | WatchSet { .. }
            | WatchClose { .. }
            // A poll, on a two-second timer: waiting longer than the gap
            // between asks would only stack up requests behind a peer that has
            // stopped answering.
            | PaneProcs { .. } => Duration::from_secs(5),
            ReadFile { .. } => Duration::from_secs(30),
            // As with a git write, the peer goes on until it is done, waited
            // for or not: a big directory can take it a while to remove, and
            // the last of a file is still on its way to it at first.
            WriteFile { .. }
            | CreateFileNew { .. }
            | CreateDir { .. }
            | Rename { .. }
            | Remove { .. } => crate::core::git::ops::GIT_WRITE_DEADLINE,
            Git { .. } | GitStream { .. } | Search { .. } => Duration::from_secs(20),
            // Past the host's own time budget (`ContentLimits::max_millis`),
            // so a search that ran long still gets to say what it found.
            SearchContent { .. } => Duration::from_secs(30),
            Shells | AgentSessions { .. } => Duration::from_secs(20),
            AgentSessionReport { .. }
            | AgentSessionLog { .. }
            | AgentSessionDismiss { .. }
            | AgentSessionDecision { .. }
            | AgentSessionInputCapability { .. }
            | AgentSessionInput { .. }
            | AgentSessionInputStatus { .. } => Duration::from_secs(5),
            WorkspaceAttach { .. } | WorkspaceDetach { .. } => Duration::from_secs(10),
            GuiOpen { .. } => Duration::from_secs(5),
            MachineGet
            | WorkspaceTree { .. }
            | WorkspaceCreate { .. }
            | WorkspaceRename { .. }
            | WorkspaceRemove { .. }
            | WorkspaceTouch { .. }
            | WorkspaceSetActiveTab { .. }
            | TabCreate { .. }
            | TabClose { .. }
            | TabCloseRemembered { .. }
            | TabReopen { .. }
            | TabRename { .. }
            | TabMove { .. }
            | TabSetGroup { .. }
            | WorkspaceSetGroups { .. }
            | TabSetHibernated { .. }
            | PaneSplit { .. }
            | PaneClose { .. }
            | PaneSetRatio { .. }
            | PaneMove { .. }
            | PaneReplace { .. } => Duration::from_secs(10),
            AgentStates | Routes | Status => Duration::from_secs(5),
        }
    }

    pub fn takes_blob(&self) -> bool {
        matches!(self, ControlRequest::WriteFile { .. })
    }

    pub fn returns_blob(&self) -> bool {
        matches!(self, ControlRequest::ReadFile { .. })
    }

    /// Whether carrying it out changes a file or directory, so that it matters
    /// whether it was when no answer comes.
    fn changes_files(&self) -> bool {
        use ControlRequest::*;
        matches!(
            self,
            WriteFile { .. }
                | CreateFileNew { .. }
                | CreateDir { .. }
                | Rename { .. }
                | Remove { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlReply {
    #[serde(rename = "ok")]
    Ok(ReplyOk),
    #[serde(rename = "err")]
    Err(WireError),
}

impl ControlReply {
    pub fn into_result(self) -> io::Result<ReplyOk> {
        match self {
            ControlReply::Ok(v) => Ok(v),
            ControlReply::Err(e) => Err(e.into_io()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyOk {
    Unit,
    Pong,
    Entries(Vec<Entry>),
    Meta(Meta),
    Bool(bool),
    Path(String),
    OptPath(Option<String>),
    FileMeta {
        meta: Meta,
    },
    Hits(Vec<SearchHit>),
    ContentHits(ContentResults),
    Output(Output),
    WatchId(u64),
    Shells(ShellInventory),
    AgentSessions(
        #[serde(deserialize_with = "crate::core::newer::items")]
        Vec<crate::core::agent_history::PastSession>,
    ),
    AgentSessionReport(AgentSessionReportAck),
    AgentSessionLog(AgentSessionLogReply),
    AgentSessionDecision(AgentSessionDecisionAck),
    AgentSessionInputCapability(AgentSessionInputCapabilityAck),
    AgentSessionInput(AgentSessionInputAck),
    AgentSessionInputStatus(AgentSessionInputStatusReply),
    Attached {
        took_over_from: Option<String>,
    },
    MachineTree(Box<Machine>),
    WorkspaceTree(Box<crate::core::machine::Workspace>),
    TabTree(Box<Tab>),
    /// The answer to [`ControlRequest::TabReopen`]; `None` when the workspace
    /// has nothing left to reopen.
    ReopenedTab(Option<Box<ReopenedTab>>),
    Panes(Vec<u64>),
    AgentStates(Vec<PaneAgentState>),
    PaneProcs(crate::daemon::protocol::PaneProcs),
    Routes(Vec<RouteInfo>),
    Status(ServerStatus),
}

/// The three lifecycle reports accepted by
/// [`ControlRequest::AgentSessionReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentSessionReport {
    Start {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<AgentSessionId>,
        identity: AgentSessionIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_root: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<SessionGroup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceId>,
        #[serde(default)]
        resumable: bool,
        #[serde(default)]
        capabilities: SessionCapabilities,
        #[serde(default)]
        reported_by: ReportedBy,
    },
    Event {
        id: AgentSessionId,
        event: AgentSessionEventKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_by: Option<ReportedBy>,
    },
    End {
        id: AgentSessionId,
        outcome: SessionOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reported_by: Option<ReportedBy>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionReportAck {
    pub id: AgentSessionId,
    pub revision: u64,
    pub created: bool,
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionLogReply {
    pub id: AgentSessionId,
    pub revision: u64,
    pub entries: Vec<AgentSessionLogEntry>,
    pub truncated: bool,
    /// The task the session was given, when that is known. It is not a log
    /// entry, so it is here however much of the log is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// What the session waits for a decision on, while the daemon holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<RequestedOperation>,
}

/// All that Allow would approve, and the request it belongs to. It is here and
/// not in the log or the summary because those are kept, and sent to every
/// client; this is for the one that is asked to decide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedOperation {
    pub request_id: String,
    #[serde(flatten)]
    pub operation: ToolOperation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionDecisionAck {
    pub id: AgentSessionId,
    pub request_id: String,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub kind: WireErrorKind,
    pub msg: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireErrorKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    InvalidInput,
    NotADirectory,
    IsADirectory,
    DirectoryNotEmpty,
    FileTooLarge,
    GitUnavailable,
    TimedOut,
    ConnectionReset,
    LimitExceeded,
    Other,
}

impl WireError {
    pub fn new(kind: WireErrorKind, msg: impl Into<String>) -> Self {
        WireError {
            kind,
            msg: msg.into(),
        }
    }

    pub fn from_io(e: &io::Error) -> Self {
        // Keep a wire error's exact kind when an error crossed an io::Error
        // boundary, e.g. one peer forwarded through another. Some kinds, such
        // as LimitExceeded, have no distinct io::ErrorKind and would otherwise
        // collapse to Other on the way back out.
        if let Some(wire) = e.get_ref().and_then(|inner| inner.downcast_ref::<Self>()) {
            return wire.clone();
        }
        use io::ErrorKind as K;
        let kind = match e.kind() {
            K::NotFound => WireErrorKind::NotFound,
            K::PermissionDenied => WireErrorKind::PermissionDenied,
            K::AlreadyExists => WireErrorKind::AlreadyExists,
            K::InvalidInput | K::InvalidFilename => WireErrorKind::InvalidInput,
            K::NotADirectory => WireErrorKind::NotADirectory,
            K::IsADirectory => WireErrorKind::IsADirectory,
            K::DirectoryNotEmpty => WireErrorKind::DirectoryNotEmpty,
            K::FileTooLarge => WireErrorKind::FileTooLarge,
            K::TimedOut => WireErrorKind::TimedOut,
            K::ConnectionReset | K::BrokenPipe | K::UnexpectedEof => WireErrorKind::ConnectionReset,
            _ => WireErrorKind::Other,
        };
        WireError {
            kind,
            msg: e.to_string(),
        }
    }

    pub fn into_io(self) -> io::Error {
        io::Error::new(self.kind.to_io_kind(), self)
    }

    /// Whether `e`, from a request, is the peer's own answer that it did not
    /// do it. A request that was sent and never answered may have been done
    /// all the same; a link going down answers those that wait with a wire
    /// error of its own.
    pub fn refused(e: &io::Error) -> bool {
        e.get_ref()
            .and_then(|inner| inner.downcast_ref::<Self>())
            .is_some_and(|wire| {
                !matches!(
                    wire.kind,
                    WireErrorKind::ConnectionReset | WireErrorKind::TimedOut
                )
            })
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for WireError {}

/// What is inside the error of a change to a file or directory that the peer
/// was sent and did not answer. It may have been made, may still be going on,
/// or may never have got there, so nothing can be said to have failed.
#[derive(Debug)]
pub struct Unanswered(String);

impl Unanswered {
    /// `why`, for a change that may have been made all the same.
    pub fn error(why: io::Error) -> io::Error {
        io::Error::new(why.kind(), Unanswered(why.to_string()))
    }

    pub fn is(e: &io::Error) -> bool {
        e.get_ref().is_some_and(|inner| inner.is::<Self>())
    }
}

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; it may have been done all the same", self.0)
    }
}

impl std::error::Error for Unanswered {}

impl WireErrorKind {
    pub fn to_io_kind(self) -> io::ErrorKind {
        use io::ErrorKind as K;
        match self {
            WireErrorKind::NotFound | WireErrorKind::GitUnavailable => K::NotFound,
            WireErrorKind::PermissionDenied => K::PermissionDenied,
            WireErrorKind::AlreadyExists => K::AlreadyExists,
            WireErrorKind::InvalidInput => K::InvalidInput,
            WireErrorKind::NotADirectory => K::NotADirectory,
            WireErrorKind::IsADirectory => K::IsADirectory,
            WireErrorKind::DirectoryNotEmpty => K::DirectoryNotEmpty,
            WireErrorKind::FileTooLarge => K::FileTooLarge,
            WireErrorKind::TimedOut => K::TimedOut,
            WireErrorKind::ConnectionReset => K::ConnectionReset,
            WireErrorKind::LimitExceeded => K::Other,
            WireErrorKind::Other => K::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlEvent {
    Watch {
        id: u64,
        paths: Vec<String>,
    },
    WatchOverflow {
        id: u64,
    },

    GitChunk {
        id: u64,
        #[serde(with = "crate::host::b64")]
        bytes: Vec<u8>,
    },
    GitEnd {
        id: u64,
        code: Option<i32>,
        failed: bool,
    },

    PaneExited {
        pane_id: u64,
        code: Option<i32>,
    },
    AgentStatus {
        pane_id: u64,
        json: serde_json::Value,
    },
    /// A virtual agent session's summary revision advanced. Carries ids only:
    /// log bodies are never pushed. Gated per connection on
    /// [`feature::AGENT_SESSIONS`].
    AgentSessionActivity {
        id: AgentSessionId,
        revision: u64,
    },
    Preempted {
        workspace: String,
        by: String,
    },
    GuiOpen {
        path: Option<String>,
        #[serde(default)]
        workspace: Option<WorkspaceId>,
    },
    Layout {
        workspace: String,
        delta: LayoutDelta,
    },
    LayoutResync,
}

pub type EventObserver = Arc<dyn Fn(crate::host::HostId, ControlEvent) + Send + Sync>;

static EVENT_OBSERVER: Mutex<Option<EventObserver>> = Mutex::new(None);

pub fn set_event_observer(f: EventObserver) {
    if let Ok(mut slot) = EVENT_OBSERVER.lock() {
        *slot = Some(f);
    }
}

pub fn observe_event(host: crate::host::HostId, event: ControlEvent) {
    let observer = match EVENT_OBSERVER.lock() {
        Ok(slot) => slot.clone(),
        Err(_) => None,
    };
    match observer {
        Some(f) => f(host, event),
        None => log::trace!("control event with nobody to hear it: {event:?}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHello {
    pub control_version: u32,
    pub workspace: Option<String>,
    pub client_token: String,
    pub client_hostname: String,
    #[serde(default)]
    pub gui: bool,
    /// Additive capability names this client understands. Old daemons ignore
    /// the field; new daemons gate feature-specific variants on what the client
    /// declared here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

impl ControlHello {
    pub fn host_rpc(client_token: impl Into<String>, client_hostname: impl Into<String>) -> Self {
        ControlHello {
            control_version: CONTROL_VERSION,
            workspace: None,
            client_token: client_token.into(),
            client_hostname: client_hostname.into(),
            gui: false,
            features: vec![
                feature::AGENT_SESSIONS.to_string(),
                feature::AGENT_SESSION_INPUT.to_string(),
            ],
        }
    }

    pub fn with_agent_session_decisions(mut self) -> Self {
        if !self
            .features
            .iter()
            .any(|f| f == feature::AGENT_SESSION_DECISIONS)
        {
            self.features
                .push(feature::AGENT_SESSION_DECISIONS.to_string());
        }
        self
    }

    pub fn gui(client_token: impl Into<String>, client_hostname: impl Into<String>) -> Self {
        ControlHello {
            gui: true,
            ..Self::host_rpc(client_token, client_hostname).with_agent_session_decisions()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHelloOk {
    pub control_version: u32,
    pub protocol_version: u32,
    pub build: String,
    pub separator: char,
    pub home: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub instance: String,
}

impl ControlHelloOk {
    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }
}

const CONTROL_HEADER: usize = 12;

fn to_json<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn from_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn encode_body(req_id: u64, json: &[u8], blob: &[u8]) -> io::Result<Vec<u8>> {
    let json_n = u32::try_from(json.len())
        .map_err(|_| invalid("control JSON exceeds the u32 length prefix"))?;
    let mut out = Vec::with_capacity(CONTROL_HEADER + json.len() + blob.len());
    out.extend_from_slice(&req_id.to_le_bytes());
    out.extend_from_slice(&json_n.to_le_bytes());
    out.extend_from_slice(json);
    out.extend_from_slice(blob);
    Ok(out)
}

fn decode_body(payload: &[u8]) -> io::Result<(u64, &[u8], &[u8])> {
    if payload.len() < CONTROL_HEADER {
        return Err(invalid(format!(
            "control payload is {} bytes, shorter than the {CONTROL_HEADER}-byte header",
            payload.len()
        )));
    }
    let req_id = u64::from_le_bytes(payload[..8].try_into().unwrap());
    let json_n = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
    let json_end = CONTROL_HEADER
        .checked_add(json_n)
        .ok_or_else(|| invalid("control json_len overflows the payload offset"))?;
    if json_end > payload.len() {
        return Err(invalid(format!(
            "control json_len {json_n} runs past the {}-byte payload",
            payload.len()
        )));
    }
    Ok((
        req_id,
        &payload[CONTROL_HEADER..json_end],
        &payload[json_end..],
    ))
}

fn decode_body_exact<'a>(payload: &'a [u8], what: &str) -> io::Result<(u64, &'a [u8])> {
    let (req_id, json, blob) = decode_body(payload)?;
    if !blob.is_empty() {
        return Err(invalid(format!(
            "{what} carries {} trailing bytes; only the *_BLOB kinds may",
            blob.len()
        )));
    }
    Ok((req_id, json))
}

fn require_nonzero(req_id: u64, what: &str) -> io::Result<()> {
    if req_id == 0 {
        return Err(invalid(format!(
            "{what} used req_id 0, which is reserved for server pushes"
        )));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub enum ControlClientMsg {
    Hello(ControlHello),
    Request {
        req_id: u64,
        req: ControlRequest,
    },
    RequestBlob {
        req_id: u64,
        req: ControlRequest,
        blob: Vec<u8>,
    },
    Cancel {
        req_id: u64,
    },
}

impl ControlClientMsg {
    pub fn encode<W: Write>(&self, w: &mut W) -> io::Result<()> {
        let (k, payload) = self.to_frame()?;
        write_frame(w, k, &payload)
    }

    pub fn to_frame(&self) -> io::Result<(u8, Vec<u8>)> {
        let (k, payload) = match self {
            ControlClientMsg::Hello(hello) => (kind::HELLO, to_json(hello)?),
            ControlClientMsg::Request { req_id, req } => {
                require_nonzero(*req_id, "CONTROL_REQUEST")?;
                (kind::REQUEST, encode_body(*req_id, &to_json(req)?, &[])?)
            }
            ControlClientMsg::RequestBlob { req_id, req, blob } => {
                require_nonzero(*req_id, "CONTROL_REQUEST_BLOB")?;
                (
                    kind::REQUEST_BLOB,
                    encode_body(*req_id, &to_json(req)?, blob)?,
                )
            }
            ControlClientMsg::Cancel { req_id } => {
                require_nonzero(*req_id, "CONTROL_CANCEL")?;
                (kind::CANCEL, encode_body(*req_id, &[], &[])?)
            }
        };
        if payload.len() > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "control frame of {} bytes exceeds the {MAX_FRAME}-byte limit",
                    payload.len()
                ),
            ));
        }
        Ok((k, payload))
    }

    pub fn from_frame(k: u8, payload: Vec<u8>) -> io::Result<Self> {
        match k {
            kind::HELLO => Ok(ControlClientMsg::Hello(from_json(&payload)?)),
            kind::REQUEST => {
                let (req_id, json) = decode_body_exact(&payload, "CONTROL_REQUEST")?;
                require_nonzero(req_id, "CONTROL_REQUEST")?;
                Ok(ControlClientMsg::Request {
                    req_id,
                    req: from_json(json)?,
                })
            }
            kind::REQUEST_BLOB => {
                let (req_id, json, blob) = decode_body(&payload)?;
                require_nonzero(req_id, "CONTROL_REQUEST_BLOB")?;
                Ok(ControlClientMsg::RequestBlob {
                    req_id,
                    req: from_json(json)?,
                    blob: blob.to_vec(),
                })
            }
            kind::CANCEL => {
                let (req_id, json) = decode_body_exact(&payload, "CONTROL_CANCEL")?;
                require_nonzero(req_id, "CONTROL_CANCEL")?;
                if !json.is_empty() {
                    return Err(invalid("CONTROL_CANCEL must carry an empty JSON head"));
                }
                Ok(ControlClientMsg::Cancel { req_id })
            }
            other => Err(invalid(format!("unknown ControlClientMsg kind {other}"))),
        }
    }

    pub fn read<R: Read>(r: &mut R) -> io::Result<Self> {
        let (k, payload) = read_frame(r)?;
        Self::from_frame(k, payload)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ControlServerMsg {
    HelloOk(ControlHelloOk),
    Response {
        req_id: u64,
        reply: ControlReply,
    },
    ResponseBlob {
        req_id: u64,
        reply: ControlReply,
        blob: Vec<u8>,
    },
    Event(ControlEvent),
}

impl ControlServerMsg {
    pub fn encode<W: Write>(&self, w: &mut W) -> io::Result<()> {
        let (k, payload) = self.to_frame()?;
        write_frame(w, k, &payload)
    }

    pub fn to_frame(&self) -> io::Result<(u8, Vec<u8>)> {
        let (k, payload) = match self {
            ControlServerMsg::HelloOk(ok) => (kind::HELLO_OK, to_json(ok)?),
            ControlServerMsg::Response { req_id, reply } => {
                require_nonzero(*req_id, "CONTROL_RESPONSE")?;
                (kind::RESPONSE, encode_body(*req_id, &to_json(reply)?, &[])?)
            }
            ControlServerMsg::ResponseBlob {
                req_id,
                reply,
                blob,
            } => {
                require_nonzero(*req_id, "CONTROL_RESPONSE_BLOB")?;
                (
                    kind::RESPONSE_BLOB,
                    encode_body(*req_id, &to_json(reply)?, blob)?,
                )
            }
            ControlServerMsg::Event(event) => (kind::EVENT, encode_body(0, &to_json(event)?, &[])?),
        };
        if payload.len() > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "control frame of {} bytes exceeds the {MAX_FRAME}-byte limit",
                    payload.len()
                ),
            ));
        }
        Ok((k, payload))
    }

    pub fn from_frame(k: u8, payload: Vec<u8>) -> io::Result<Self> {
        match k {
            kind::HELLO_OK => Ok(ControlServerMsg::HelloOk(from_json(&payload)?)),
            kind::RESPONSE => {
                let (req_id, json) = decode_body_exact(&payload, "CONTROL_RESPONSE")?;
                require_nonzero(req_id, "CONTROL_RESPONSE")?;
                Ok(ControlServerMsg::Response {
                    req_id,
                    reply: from_json(json)?,
                })
            }
            kind::RESPONSE_BLOB => {
                let (req_id, json, blob) = decode_body(&payload)?;
                require_nonzero(req_id, "CONTROL_RESPONSE_BLOB")?;
                Ok(ControlServerMsg::ResponseBlob {
                    req_id,
                    reply: from_json(json)?,
                    blob: blob.to_vec(),
                })
            }
            kind::EVENT => {
                let (req_id, json) = decode_body_exact(&payload, "CONTROL_EVENT")?;
                if req_id != 0 {
                    return Err(invalid(format!(
                        "CONTROL_EVENT carried req_id {req_id}; pushes must use 0"
                    )));
                }
                Ok(ControlServerMsg::Event(from_json(json)?))
            }
            other => Err(invalid(format!("unknown ControlServerMsg kind {other}"))),
        }
    }

    pub fn read<R: Read>(r: &mut R) -> io::Result<Self> {
        let (k, payload) = read_frame(r)?;
        Self::from_frame(k, payload)
    }
}

pub const KEEPALIVE_PING_INTERVAL: Duration = Duration::from_secs(15);
pub const KEEPALIVE_IDLE_BEFORE_PING: Duration = Duration::from_secs(30);
pub const KEEPALIVE_DEAD_AFTER: Duration = Duration::from_secs(45);

pub const CLOSE_GRACE: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub struct ControlResponse {
    pub reply: ReplyOk,
    pub blob: Vec<u8>,
}

pub type EventSink = Box<dyn Fn(ControlEvent) + Send + Sync + 'static>;

pub trait LinkShutdown: Send + Sync + 'static {
    fn shutdown_link(&self) -> io::Result<()>;
}

impl LinkShutdown for std::net::TcpStream {
    fn shutdown_link(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

#[cfg(unix)]
impl LinkShutdown for std::os::unix::net::UnixStream {
    fn shutdown_link(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

pub struct ControlClient {
    inner: Arc<ClientInner>,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// What a message is sent in pieces of, so that a file on its way over a slow
/// link is seen to move. Above any message that has no file in it.
const SEND_PIECE: usize = 64 * 1024;

/// The least a request is given while a file sent before it may still be on its
/// way: the last of it sits in the buffers between here and the peer after the
/// write has returned.
const DEADLINE_BEHIND_UPLOAD: Duration = Duration::from_secs(30);

/// How often a wait that goes on only for a message still coming in is looked
/// at again.
const LOOK_AGAIN: Duration = Duration::from_millis(250);

/// What has moved over the link, and when.
struct Traffic {
    last_in: Instant,
    /// Only what shows that the peer takes what is sent: see [`Paced`].
    last_out: Instant,
    /// How many messages have come in and been handed on.
    messages: u64,
    /// The next one is partly in, or not yet handed on. Whatever else the peer
    /// has to say comes after it.
    mid_frame: bool,
}

impl Traffic {
    fn new() -> Self {
        let now = Instant::now();
        Traffic {
            last_in: now,
            last_out: now,
            messages: 0,
            mid_frame: false,
        }
    }

    fn arrived(&mut self) {
        self.last_in = Instant::now();
        self.mid_frame = true;
    }

    fn handed_on(&mut self) {
        self.messages += 1;
        self.mid_frame = false;
    }

    /// The number of the message that is partly in.
    fn partly_in(&self) -> Option<u64> {
        self.mid_frame.then_some(self.messages)
    }

    /// How long that message has not moved, as long as it is partly in.
    fn gap(&self, message: u64) -> Option<Duration> {
        (self.partly_in() == Some(message)).then(|| self.last_in.elapsed())
    }
}

/// Reads from the link, and notes each time that something came.
struct Arrivals<'a, R> {
    link: R,
    inner: &'a ClientInner,
}

impl<R: Read> Read for Arrivals<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.link.read(buf)?;
        if n > 0 {
            self.inner.traffic().arrived();
        }
        Ok(n)
    }
}

/// Writes one message to the link in pieces of [`SEND_PIECE`], and notes each
/// one after the first that the link takes. The first shows nothing: a link
/// that is dead takes a ping into its buffers too.
struct Paced<'a> {
    link: &'a mut dyn Write,
    inner: &'a ClientInner,
    sent: usize,
}

impl Write for Paced<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_vectored(&[io::IoSlice::new(buf)])
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let mut room = SEND_PIECE;
        let piece: Vec<_> = bufs
            .iter()
            .map(|buf| {
                let part = &buf[..buf.len().min(room)];
                room -= part.len();
                io::IoSlice::new(part)
            })
            .collect();
        let n = self.link.write_vectored(&piece)?;
        if self.sent >= SEND_PIECE {
            self.inner.traffic().last_out = Instant::now();
        }
        self.sent += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.link.flush()
    }
}

/// Counts a request with a file in it for as long as it waits.
struct Upload<'a>(&'a AtomicUsize);

impl<'a> Upload<'a> {
    fn begin(uploads: &'a AtomicUsize) -> Self {
        uploads.fetch_add(1, Ordering::AcqRel);
        Upload(uploads)
    }
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What a request gets: what the peer answered, or, from this side, why there
/// is no answer to come. The peer can give the same reasons for a refusal.
type Answer = Result<ControlReply, WireError>;

struct ClientInner {
    writer: Mutex<Box<dyn Write + Send>>,
    next_req_id: AtomicU64,
    pending: Mutex<HashMap<u64, SyncSender<Answer>>>,
    blobs: Mutex<HashMap<u64, Vec<u8>>>,
    connected: AtomicBool,
    traffic: Mutex<Traffic>,
    /// How many requests with a file in them wait for their answer.
    uploads: AtomicUsize,
    /// How long the last `Ping` took to come back, in microseconds; zero until
    /// one has. Only `Ping` is timed: every other request does work on the far
    /// side, so its round trip measures that work and not the link, and a
    /// `ReadFile` of a large file would report the network as seconds slow.
    last_rtt_us: AtomicU64,
    hello: ControlHelloOk,
    /// Features our own HELLO declared. Additive requests need both sides to
    /// declare them, so a default host-RPC/mobile connection (or a peer that did
    /// not opt in) never sends one just because the server advertised support.
    declared_features: Vec<String>,
    shutdown: Option<Arc<dyn LinkShutdown>>,
    reader_done: Mutex<bool>,
    reader_exit: Condvar,
    link_down: Mutex<Vec<Box<dyn Fn() + Send + Sync>>>,
}

impl ControlClient {
    pub fn connect<R, W>(
        r: R,
        w: W,
        hello: &ControlHello,
        events: EventSink,
    ) -> io::Result<ControlClient>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::connect_with(r, w, None, hello, events)
    }

    pub fn over_tcp(
        sock: std::net::TcpStream,
        hello: &ControlHello,
        events: EventSink,
    ) -> io::Result<ControlClient> {
        let r = sock.try_clone()?;
        let closer: Arc<dyn LinkShutdown> = Arc::new(sock.try_clone()?);
        Self::connect_with(r, sock, Some(closer), hello, events)
    }

    #[cfg(unix)]
    pub fn over_unix(
        sock: std::os::unix::net::UnixStream,
        hello: &ControlHello,
        events: EventSink,
    ) -> io::Result<ControlClient> {
        let r = sock.try_clone()?;
        let closer: Arc<dyn LinkShutdown> = Arc::new(sock.try_clone()?);
        Self::connect_with(r, sock, Some(closer), hello, events)
    }

    pub fn connect_with<R, W>(
        mut r: R,
        mut w: W,
        shutdown: Option<Arc<dyn LinkShutdown>>,
        hello: &ControlHello,
        events: EventSink,
    ) -> io::Result<ControlClient>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        ControlClientMsg::Hello(hello.clone()).encode(&mut w)?;
        w.flush()?;

        let ok = match ControlServerMsg::read(&mut r)? {
            ControlServerMsg::HelloOk(ok) => ok,
            other => {
                return Err(invalid(format!(
                    "control peer answered the handshake with {other:?} instead of HELLO_OK"
                )));
            }
        };
        if ok.control_version != hello.control_version {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                dialect_refusal(&ok.build, ok.control_version, hello.control_version),
            ));
        }

        let inner = Arc::new(ClientInner {
            writer: Mutex::new(Box::new(w)),
            next_req_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            blobs: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(true),
            traffic: Mutex::new(Traffic::new()),
            uploads: AtomicUsize::new(0),
            last_rtt_us: AtomicU64::new(0),
            hello: ok,
            declared_features: hello.features.clone(),
            shutdown,
            reader_done: Mutex::new(false),
            reader_exit: Condvar::new(),
            link_down: Mutex::new(Vec::new()),
        });

        let reader_inner = Arc::clone(&inner);
        let reader = std::thread::Builder::new()
            .name("tty7-control-reader".into())
            .spawn(move || reader_loop(reader_inner, r, events))?;

        Ok(ControlClient {
            inner,
            reader: Mutex::new(Some(reader)),
        })
    }

    pub fn hello(&self) -> &ControlHelloOk {
        &self.inner.hello
    }

    /// Whether our own HELLO declared `name`. Additive requests require both
    /// sides to opt in, not just the peer advertising support.
    pub fn declared_feature(&self, name: &str) -> bool {
        self.inner.declared_features.iter().any(|f| f == name)
    }

    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    pub fn on_link_down<F: Fn() + Send + Sync + 'static>(&self, hook: F) {
        if let Ok(mut hooks) = self.inner.link_down.lock() {
            hooks.push(Box::new(hook));
        }
        if !self.is_connected() {
            self.inner.run_link_down();
        }
    }

    /// How long nothing has moved: no byte came in, and none of a file that is
    /// being sent went out.
    pub fn idle_for(&self) -> Duration {
        let traffic = self.inner.traffic();
        traffic.last_in.max(traffic.last_out).elapsed()
    }

    /// Waits up to `limit` for something the peer has yet to say.
    ///
    /// A message that is partly in by then may be it, or be ahead of it: over a
    /// slow link either can take any time. So that message is waited for as
    /// long as more of it comes within `limit`, and then the time starts over.
    ///
    /// That is done once for each request that is waiting by then, since the
    /// answers to those can be ahead, and once more for a part of a stream. It
    /// must not be done without end: a request that is never answered would
    /// never be over on a link that is busy with other things.
    pub(crate) fn recv_within<T>(
        &self,
        rx: &Receiver<T>,
        limit: Duration,
    ) -> Result<T, RecvTimeoutError> {
        let mut turns = None;
        loop {
            match rx.recv_timeout(limit) {
                Err(RecvTimeoutError::Timeout) => {}
                got => return got,
            }
            let turns = turns.get_or_insert_with(|| self.inner.waiting() + 1);
            let message = self.inner.traffic().partly_in();
            let Some(message) = message.filter(|_| *turns > 0) else {
                // It can have come in since.
                return rx.recv_timeout(Duration::ZERO);
            };
            *turns -= 1;
            loop {
                let Some(gap) = self.inner.traffic().gap(message) else {
                    break;
                };
                let left = limit.saturating_sub(gap);
                match rx.recv_timeout(left.min(LOOK_AGAIN)) {
                    Err(RecvTimeoutError::Timeout) if !left.is_zero() => {}
                    got => return got,
                }
            }
        }
    }

    /// The last measured round trip to the peer, or `None` on a link nothing
    /// has pinged yet.
    ///
    /// Fed by every [`ControlRequest::Ping`] that comes back — the keepalive's
    /// as well as any a caller sends itself — so a link that is being kept
    /// alive already carries a number without anyone asking for one.
    pub fn last_rtt(&self) -> Option<Duration> {
        match self.inner.last_rtt_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(Duration::from_micros(us)),
        }
    }

    pub fn call(&self, req: ControlRequest) -> io::Result<ReplyOk> {
        self.call_full(req, &[]).map(|r| r.reply)
    }

    pub fn call_with_blob(&self, req: ControlRequest, blob: &[u8]) -> io::Result<ReplyOk> {
        self.call_full(req, blob).map(|r| r.reply)
    }

    /// Has `req` sent, and waits neither for that nor for its answer. The
    /// reply, when it comes, finds nobody waiting for its `req_id` and the
    /// reader drops it.
    ///
    /// For requests whose answer nobody acts on, made from places that cannot
    /// afford a wait: a `Drop` that may run on the UI thread. There a `call`
    /// parks every window for as long as the peer takes to answer, up to the
    /// request's whole deadline on a link that has gone quiet, and so does a
    /// mere write while the link is taken by a file on its way out.
    ///
    /// So it may be sent after a request that is made later. `Err` only says
    /// that it will not be sent at all, `Ok` not that it was.
    pub fn post(&self, req: ControlRequest) -> io::Result<()> {
        if !self.is_connected() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "control connection is down",
            ));
        }
        let req_id = self.inner.next_req_id.fetch_add(1, Ordering::Relaxed);
        log::debug!(target: "tty7::control", "#{req_id} {req:?} (not awaited)");
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("tty7-control-post".into())
            .spawn(move || {
                if let Err(e) = inner.send(&ControlClientMsg::Request { req_id, req }) {
                    log::debug!(target: "tty7::control", "#{req_id} was not sent: {e}");
                }
            })
            .map(drop)
    }

    pub fn call_full(&self, req: ControlRequest, blob: &[u8]) -> io::Result<ControlResponse> {
        let deadline = req.deadline();
        self.call_with_deadline(req, blob, deadline)
    }

    pub fn call_with_deadline(
        &self,
        req: ControlRequest,
        blob: &[u8],
        deadline: Duration,
    ) -> io::Result<ControlResponse> {
        if !self.is_connected() {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "control connection is down",
            ));
        }

        let req_id = self.inner.next_req_id.fetch_add(1, Ordering::Relaxed);
        // Read off before `req` is moved into the message below.
        let timed = matches!(req, ControlRequest::Ping);
        let changes_files = req.changes_files();
        let upload = (req.takes_blob() && blob.len() > SEND_PIECE)
            .then(|| Upload::begin(&self.inner.uploads));
        let sent_at = Instant::now();
        log::debug!(target: "tty7::control", "#{req_id} {req:?}");
        let (tx, rx) = sync_channel(1);
        self.inner.pending()?.insert(req_id, tx);

        let msg = if blob.is_empty() && !req.takes_blob() {
            ControlClientMsg::Request { req_id, req }
        } else {
            ControlClientMsg::RequestBlob {
                req_id,
                req,
                blob: blob.to_vec(),
            }
        };

        if let Err(e) = self.inner.send(&msg) {
            self.inner.forget(req_id);
            return Err(e);
        }

        let behind_upload = upload.is_none() && self.inner.uploads.load(Ordering::Acquire) > 0;
        let limit = match behind_upload {
            true => deadline.max(DEADLINE_BEHIND_UPLOAD),
            false => deadline,
        };
        let no_answer = |why: io::Error| match changes_files {
            true => Unanswered::error(why),
            false => why,
        };
        match self.recv_within(&rx, limit) {
            Ok(Ok(reply)) => {
                let blob = self.inner.take_blob(req_id);
                let out = reply
                    .into_result()
                    .map(|reply| ControlResponse { reply, blob });
                // Only a ping that actually came back. A timeout leaves the
                // last good number in place rather than recording the deadline
                // as the link's latency, and a refusal measures the peer's
                // opinion of the request rather than the distance to it. One
                // that took longer waited behind a file.
                if timed && out.is_ok() && sent_at.elapsed() <= deadline {
                    let us = sent_at.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                    // Zero means "never measured", so a sub-microsecond round
                    // trip on a loopback link rounds up rather than reading as
                    // no measurement at all.
                    self.inner.last_rtt_us.store(us.max(1), Ordering::Relaxed);
                }
                out
            }
            Ok(Err(down)) => Err(no_answer(down.into_io())),
            Err(RecvTimeoutError::Timeout) => {
                self.inner.forget(req_id);
                let _ = self.inner.send(&ControlClientMsg::Cancel { req_id });
                Err(no_answer(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("control request {req_id} timed out after {limit:?}"),
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.inner.forget(req_id);
                Err(no_answer(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "control connection closed while the request was in flight",
                )))
            }
        }
    }

    pub fn ping(&self) -> io::Result<()> {
        self.call(ControlRequest::Ping).map(|_| ())
    }

    pub fn close(&self) {
        self.inner
            .fail_all("control connection closed by this client");
        if let Some(closer) = &self.inner.shutdown
            && let Err(e) = closer.shutdown_link()
        {
            log::trace!("control link shutdown reported {e}");
        }

        let Ok(mut slot) = self.reader.lock() else {
            return;
        };
        let Some(handle) = slot.take() else { return };

        let reaped = match self.inner.reader_done.lock() {
            Ok(done) => self
                .inner
                .reader_exit
                .wait_timeout_while(done, CLOSE_GRACE, |done| !*done)
                .map(|(done, _)| *done)
                .unwrap_or(false),
            Err(_) => false,
        };
        if reaped {
            let _ = handle.join();
        } else {
            log::debug!(
                "control reader did not exit within {CLOSE_GRACE:?}; detaching it \
                 rather than blocking the caller"
            );
            drop(handle);
        }
    }
}

impl Drop for ControlClient {
    fn drop(&mut self) {
        self.close();
    }
}

impl std::fmt::Debug for ControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let in_flight = self.inner.pending.lock().map(|p| p.len()).unwrap_or(0);
        f.debug_struct("ControlClient")
            .field("build", &self.inner.hello.build)
            .field("control_version", &self.inner.hello.control_version)
            .field("connected", &self.is_connected())
            .field("in_flight", &in_flight)
            .finish()
    }
}

impl ClientInner {
    fn traffic(&self) -> std::sync::MutexGuard<'_, Traffic> {
        self.traffic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn pending(&self) -> io::Result<std::sync::MutexGuard<'_, HashMap<u64, SyncSender<Answer>>>> {
        self.pending
            .lock()
            .map_err(|_| io::Error::other("control request table was poisoned"))
    }

    fn send(&self, msg: &ControlClientMsg) -> io::Result<()> {
        let (k, payload) = msg.to_frame()?;

        let mut w = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("control writer was poisoned"))?;
        let mut paced = Paced {
            link: &mut **w,
            inner: self,
            sent: 0,
        };
        let r = write_frame(&mut paced, k, &payload).and_then(|()| paced.flush());
        if r.is_err() {
            self.connected.store(false, Ordering::Release);
        }
        r
    }

    /// How many requests are waiting for their answer.
    fn waiting(&self) -> usize {
        self.pending.lock().map_or(0, |pending| pending.len())
    }

    fn forget(&self, req_id: u64) {
        if let Ok(mut p) = self.pending.lock() {
            p.remove(&req_id);
        }
        if let Ok(mut b) = self.blobs.lock() {
            b.remove(&req_id);
        }
    }

    fn take_blob(&self, req_id: u64) -> Vec<u8> {
        self.blobs
            .lock()
            .ok()
            .and_then(|mut b| b.remove(&req_id))
            .unwrap_or_default()
    }

    fn deliver(&self, req_id: u64, reply: ControlReply, blob: Vec<u8>) {
        let Ok(mut pending) = self.pending.lock() else {
            return;
        };
        let Some(tx) = pending.remove(&req_id) else {
            log::trace!("control reply for unknown req_id {req_id}; dropping");
            return;
        };
        if !blob.is_empty()
            && let Ok(mut blobs) = self.blobs.lock()
        {
            blobs.insert(req_id, blob);
        }
        drop(pending);
        let _ = tx.try_send(Ok(reply));
    }

    fn fail_all(&self, why: &str) {
        self.connected.store(false, Ordering::Release);
        let drained: Vec<_> = match self.pending.lock() {
            Ok(mut p) => p.drain().collect(),
            Err(_) => Vec::new(),
        };
        for (req_id, tx) in drained {
            let _ = tx.try_send(Err(WireError::new(
                WireErrorKind::ConnectionReset,
                format!("{why} (request {req_id})"),
            )));
        }
        self.run_link_down();
    }

    fn run_link_down(&self) {
        if let Ok(hooks) = self.link_down.lock() {
            for hook in hooks.iter() {
                hook();
            }
        }
    }
}

fn reader_loop<R: Read>(inner: Arc<ClientInner>, r: R, events: EventSink) {
    read_until_closed(&inner, r, events);
    if let Ok(mut done) = inner.reader_done.lock() {
        *done = true;
    }
    inner.reader_exit.notify_all();
}

fn read_until_closed<R: Read>(inner: &Arc<ClientInner>, r: R, events: EventSink) {
    let mut r = Arrivals { link: r, inner };
    loop {
        let frame = match read_frame(&mut r) {
            Ok(f) => f,
            Err(e) => {
                log::debug!("control reader stopping: {e}");
                inner.fail_all("control connection lost");
                return;
            }
        };
        match ControlServerMsg::from_frame(frame.0, frame.1) {
            Ok(ControlServerMsg::Response { req_id, reply }) => {
                inner.deliver(req_id, reply, Vec::new());
            }
            Ok(ControlServerMsg::ResponseBlob {
                req_id,
                reply,
                blob,
            }) => {
                inner.deliver(req_id, reply, blob);
            }
            Ok(ControlServerMsg::Event(event)) => events(event),
            Ok(ControlServerMsg::HelloOk(_)) => {
                log::warn!("control peer sent a second HELLO_OK; dropping the connection");
                inner.fail_all("control peer re-sent its handshake");
                return;
            }
            Err(e) => {
                log::warn!("control decode error: {e}");
                inner.fail_all("control stream desynchronized");
                return;
            }
        }
        // Only now that whoever waited for it has it.
        inner.traffic().handed_on();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol::MAX_FRAME;
    use std::io::Cursor;
    use std::path::PathBuf;

    #[test]
    fn a_server_tells_its_config_directory_by_where_it_listens() {
        let of = |socket: &str| {
            let status = ServerStatus {
                pid: 1,
                uptime_secs: 0,
                panes: 0,
                control_version: CONTROL_VERSION,
                protocol_version: 1,
                build: String::new(),
                socket: socket.into(),
            };
            status.config_dir().map(str::to_string)
        };
        assert_eq!(
            of("/home/me/.config/tty7/control.sock").as_deref(),
            Some("/home/me/.config/tty7")
        );
        // A Windows server answers an app that is on Unix, too.
        assert_eq!(
            of(r"C:\Users\me\AppData\Roaming\tty7\control.port").as_deref(),
            Some(r"C:\Users\me\AppData\Roaming\tty7")
        );
        for elsewhere in [
            // What stands in for a path that is too long for a socket.
            "/run/user/1000/tty7-00ab00ab00ab00ab-control.sock",
            "/tmp/mine.sock",
            "/control.sock",
            "control.sock",
            "",
        ] {
            assert_eq!(of(elsewhere), None, "{elsewhere}");
        }
    }

    /// A link that is up will do as it is, and one that has to be made is
    /// checked. A spec from a profile does not have the word for that, so it
    /// reads like one from before there was one.
    #[test]
    fn the_target_of_a_link_takes_it_as_it_is_and_checks_a_new_one() {
        let link = RouteInfo {
            key: "me@build-box:22".into(),
            kind: "ssh".into(),
            connected: true,
        };
        let Ok(crate::daemon::router::RouteTarget::Ssh(mut spec)) = link.target() else {
            panic!("an ssh link");
        };
        assert!(spec.accept_unchecked_link && spec.verify_host_keys);
        spec.accept_unchecked_link = false;
        let text = serde_json::to_string(&spec).unwrap();
        assert!(!text.contains("accept_unchecked_link"));
        assert_eq!(
            serde_json::from_str::<crate::daemon::protocol::NativeSshSpec>(&text).unwrap(),
            *spec
        );
    }

    fn meta() -> Meta {
        Meta {
            is_dir: false,
            is_symlink: false,
            len: 4096,
            mtime: Some(MTime {
                secs: 1_769_000_000,
                nanos: 123_456_789,
            }),
            readonly: false,
        }
    }

    fn detached_inner() -> Arc<ClientInner> {
        Arc::new(ClientInner {
            writer: Mutex::new(Box::new(Cursor::new(Vec::new()))),
            next_req_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            blobs: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(true),
            traffic: Mutex::new(Traffic::new()),
            uploads: AtomicUsize::new(0),
            last_rtt_us: AtomicU64::new(0),
            hello: ControlHelloOk {
                control_version: CONTROL_VERSION,
                protocol_version: 0,
                build: "test".into(),
                separator: '/',
                home: "/home/me".into(),
                features: Vec::new(),
                instance: "test-instance".into(),
            },
            declared_features: Vec::new(),
            shutdown: None,
            reader_done: Mutex::new(false),
            reader_exit: Condvar::new(),
            link_down: Mutex::new(Vec::new()),
        })
    }

    fn unrepresentable_path() -> PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9.rs"))
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            PathBuf::from(std::ffi::OsString::from_wide(&[
                0x0043, 0x003a, 0x005c, 0xd800, 0x002e, 0x0072, 0x0073,
            ]))
        }
    }

    #[test]
    fn to_frame_refuses_what_cannot_be_sent_without_writing_it() {
        let unrepresentable = ControlServerMsg::Response {
            req_id: 1,
            reply: ControlReply::Ok(ReplyOk::Hits(vec![SearchHit {
                name: "caf\u{fffd}.rs".into(),
                path: unrepresentable_path(),
                is_dir: false,
                ignored: false,
            }])),
        };
        assert!(
            unrepresentable.to_frame().is_err(),
            "a path that is not valid Unicode must not encode"
        );

        let huge = ControlServerMsg::ResponseBlob {
            req_id: 1,
            reply: ControlReply::Ok(ReplyOk::Meta(meta())),
            blob: vec![0u8; MAX_FRAME + 1],
        };
        let err = huge
            .to_frame()
            .expect_err("an oversize reply must not encode");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_frame_too_large_to_send_does_not_condemn_the_link() {
        let inner = detached_inner();
        let oversize = ControlClientMsg::RequestBlob {
            req_id: 1,
            req: ControlRequest::WriteFile {
                path: "/home/me/huge.bin".into(),
            },
            blob: vec![0u8; MAX_FRAME + 1],
        };

        let err = inner
            .send(&oversize)
            .expect_err("an oversize frame must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            inner.connected.load(Ordering::Acquire),
            "a local encode failure marked the connection dead"
        );

        inner.send(&ControlClientMsg::Cancel { req_id: 1 }).unwrap();
    }

    #[test]
    fn a_blob_racing_its_callers_timeout_is_not_retained() {
        for req_id in 1..2_000u64 {
            let inner = detached_inner();
            let (tx, _rx) = std::sync::mpsc::sync_channel(1);
            inner.pending.lock().unwrap().insert(req_id, tx);

            let giving_up = Arc::clone(&inner);
            let t = std::thread::spawn(move || giving_up.forget(req_id));
            inner.deliver(req_id, ControlReply::Ok(ReplyOk::Unit), vec![7u8; 64]);
            t.join().unwrap();

            assert!(
                inner.blobs.lock().unwrap().is_empty(),
                "a blob outlived the request it belonged to (req_id {req_id})"
            );
        }
    }

    fn every_request() -> Vec<ControlRequest> {
        vec![
            ControlRequest::Ping,
            ControlRequest::ReadDir {
                dir: "/home/me/proj/src".into(),
                root: Some("/home/me/proj".into()),
            },
            ControlRequest::ReadDir {
                dir: "/tmp".into(),
                root: None,
            },
            ControlRequest::Stat {
                path: "/home/me/.zshrc".into(),
            },
            ControlRequest::Exists {
                path: "/nope".into(),
            },
            ControlRequest::Canonicalize {
                path: "/a/../b".into(),
            },
            ControlRequest::ReadFile {
                path: "/home/me/proj/Cargo.toml".into(),
                max_bytes: 10 * 1024 * 1024,
            },
            ControlRequest::Search {
                roots: vec!["/home/me/proj".into(), "/srv".into()],
                query: "widget".into(),
                limit: 200,
                max_dirs: 2000,
                show_hidden: false,
            },
            ControlRequest::SearchContent {
                roots: vec!["/home/me/proj".into()],
                query: ContentQuery {
                    pattern: r"fn \w+".into(),
                    case_sensitive: true,
                    whole_word: false,
                    regex: true,
                    show_hidden: false,
                },
                limits: ContentLimits::default(),
            },
            ControlRequest::WriteFile {
                path: "/home/me/proj/src/main.rs".into(),
            },
            ControlRequest::CreateFileNew {
                path: "/home/me/new.txt".into(),
            },
            ControlRequest::CreateDir {
                path: "/home/me/a/b/c".into(),
                recursive: true,
            },
            ControlRequest::Rename {
                from: "/a".into(),
                to: "/b".into(),
            },
            ControlRequest::Remove {
                path: "/home/me/tmp".into(),
                recursive: true,
            },
            ControlRequest::RepoRoot {
                path: "/home/me/proj/src/deep".into(),
            },
            ControlRequest::Git {
                cwd: "/home/me/proj".into(),
                args: vec!["status".into(), "--porcelain".into()],
            },
            ControlRequest::WatchOpen {
                dirs: vec!["/home/me/proj".into()],
            },
            ControlRequest::WatchSet {
                id: 7,
                dirs: vec!["/home/me/proj".into(), "/home/me/proj/src".into()],
            },
            ControlRequest::WatchClose { id: 7 },
            ControlRequest::GuiOpen {
                path: Some("/home/me/proj".into()),
                workspace: None,
            },
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Start {
                    id: None,
                    identity: AgentSessionIdentity {
                        parent: Some(ParentRef::Pane { pane: 42 }),
                        agent: "pi".into(),
                        external_id: Some("ext-1".into()),
                        external_sub_id: None,
                        instance: Some("inst-1".into()),
                    },
                    title: Some("parser fix".into()),
                    cwd: Some("/work/api".into()),
                    project_root: Some("/work/api".into()),
                    group: Some(SessionGroup::Repo {
                        root: "/work/api".into(),
                    }),
                    workspace: Some(WorkspaceId::default()),
                    resumable: true,
                    capabilities: SessionCapabilities {
                        decision_via_hook: true,
                        input_channel: false,
                    },
                    reported_by: ReportedBy::Trace,
                },
            },
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::Event {
                    id: sample_agent_session_id(),
                    event: AgentSessionEventKind::Waiting {
                        kind: WaitingKind::Permission,
                        summary: Some("Bash: echo hi".into()),
                        request_id: Some("toolu_1".into()),
                    },
                    reported_by: Some(ReportedBy::Hook),
                },
            },
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    id: sample_agent_session_id(),
                    outcome: SessionOutcome::Succeeded,
                    message: Some("done".into()),
                    reported_by: None,
                },
            },
            ControlRequest::AgentSessionLog {
                id: sample_agent_session_id(),
                limit: Some(200),
            },
            ControlRequest::AgentSessionDismiss {
                id: sample_agent_session_id(),
            },
            ControlRequest::AgentSessionDecision {
                id: sample_agent_session_id(),
                request_id: "req-1".into(),
                decision: AgentSessionDecision::Allow,
            },
            ControlRequest::AgentSessionInputCapability {
                id: sample_agent_session_id(),
                version: crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
            },
            ControlRequest::AgentSessionInput {
                id: sample_agent_session_id(),
                text: "/raw\n/multibyte é".into(),
            },
            ControlRequest::AgentSessionInputStatus {
                id: sample_agent_session_id(),
                message_id: "11111111-1111-4111-8111-111111111111".into(),
            },
            ControlRequest::AgentStates,
            ControlRequest::PaneProcs { pane_id: 7 },
            ControlRequest::Routes,
            ControlRequest::Status,
        ]
    }

    fn every_reply() -> Vec<ControlReply> {
        vec![
            ControlReply::Ok(ReplyOk::Unit),
            ControlReply::Ok(ReplyOk::Pong),
            ControlReply::Ok(ReplyOk::Entries(vec![
                Entry {
                    name: "src".into(),
                    is_dir: true,
                    is_symlink: false,
                    ignored: false,
                },
                Entry {
                    name: "target".into(),
                    is_dir: true,
                    is_symlink: false,
                    ignored: true,
                },
                Entry {
                    name: "link".into(),
                    is_dir: false,
                    is_symlink: true,
                    ignored: false,
                },
            ])),
            ControlReply::Ok(ReplyOk::Meta(meta())),
            ControlReply::Ok(ReplyOk::Bool(true)),
            ControlReply::Ok(ReplyOk::Bool(false)),
            ControlReply::Ok(ReplyOk::Path("/home/me/proj".into())),
            ControlReply::Ok(ReplyOk::OptPath(Some("/home/me/proj".into()))),
            ControlReply::Ok(ReplyOk::OptPath(None)),
            ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
            ControlReply::Ok(ReplyOk::Hits(vec![SearchHit {
                name: "widget.rs".into(),
                path: PathBuf::from("/home/me/proj/src/widget.rs"),
                is_dir: false,
                ignored: false,
            }])),
            ControlReply::Ok(ReplyOk::ContentHits(ContentResults {
                hits: vec![crate::host::ContentHit {
                    path: PathBuf::from("/home/me/proj/src/widget.rs"),
                    line: 12,
                    column: 5,
                    text: "fn widget() {".into(),
                    ranges: vec![crate::host::ContentRange { start: 3, end: 9 }],
                }],
                truncated: true,
                files_searched: 40,
            })),
            ControlReply::Ok(ReplyOk::Output(Output {
                status: Some(1),
                stdout: b"?? src/new.rs\n".to_vec(),
                stderr: vec![0x00, 0xff, 0xfe, b'\n'],
            })),
            ControlReply::Ok(ReplyOk::WatchId(42)),
            ControlReply::Ok(ReplyOk::AgentStates(vec![PaneAgentState {
                pane_id: 9,
                agent: Some(crate::core::cli_agent::CLIAgent::Claude),
                state: crate::core::cli_agent::AgentSessionState {
                    status: crate::core::cli_agent::AgentStatus::Waiting,
                    message: Some("needs permission".into()),
                    session_id: Some("sess-1".into()),
                    launch_argv: Some(vec!["claude".into()]),
                    rich: true,
                    cwd: Some("/work/api".into()),
                    activity: 3,
                    turns: 1,
                    inferred: false,
                    readout: Default::default(),
                    since_ms: None,
                    prompt: None,
                },
            }])),
            ControlReply::Ok(ReplyOk::AgentStates(Vec::new())),
            ControlReply::Ok(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id: sample_agent_session_id(),
                revision: 2,
                created: false,
                applied: true,
            })),
            ControlReply::Ok(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                task: None,
                operation: None,
                id: sample_agent_session_id(),
                revision: 2,
                entries: vec![AgentSessionLogEntry {
                    seq: 1,
                    at_ms: 100,
                    event: AgentSessionEventKind::Start,
                }],
                truncated: false,
            })),
            ControlReply::Ok(ReplyOk::AgentSessionDecision(AgentSessionDecisionAck {
                id: sample_agent_session_id(),
                request_id: "req-1".into(),
                revision: 3,
            })),
            ControlReply::Ok(ReplyOk::AgentSessionInputCapability(
                AgentSessionInputCapabilityAck {
                    id: sample_agent_session_id(),
                    revision: 3,
                    enabled: true,
                    protocol_version:
                        crate::core::agent_input::AGENT_SESSION_INPUT_PROTOCOL_VERSION,
                    queue_dir: "/home/me/.config/tty7/agent-session-input".into(),
                    limits: AgentSessionInputLimits::default(),
                },
            )),
            ControlReply::Ok(ReplyOk::AgentSessionInput(AgentSessionInputAck {
                id: sample_agent_session_id(),
                message_id: "11111111-1111-4111-8111-111111111111".into(),
                created_at_ms: 100,
                expires_at_ms: 300_100,
                queue_len: 1,
            })),
            ControlReply::Ok(ReplyOk::AgentSessionInputStatus(
                AgentSessionInputStatusReply {
                    id: sample_agent_session_id(),
                    message_id: "11111111-1111-4111-8111-111111111111".into(),
                    state: AgentSessionInputState::Accepted,
                    acked_at_ms: Some(200),
                    expires_at_ms: Some(300_100),
                },
            )),
            ControlReply::Ok(ReplyOk::Routes(vec![RouteInfo {
                key: "me@build-box:22".into(),
                kind: "ssh".into(),
                connected: true,
            }])),
            ControlReply::Ok(ReplyOk::Status(ServerStatus {
                pid: 4242,
                uptime_secs: 61,
                panes: 3,
                control_version: CONTROL_VERSION,
                protocol_version: crate::daemon::protocol::PROTOCOL_VERSION,
                build: "26.7.5".into(),
                socket: "/run/user/1000/tty7/daemon.sock".into(),
            })),
            ControlReply::Err(WireError::new(WireErrorKind::NotFound, "no such file")),
            ControlReply::Err(WireError::new(
                WireErrorKind::PermissionDenied,
                "permission denied",
            )),
            ControlReply::Err(WireError::new(
                WireErrorKind::AlreadyExists,
                "already exists",
            )),
            ControlReply::Err(WireError::new(WireErrorKind::InvalidInput, "bad path")),
            ControlReply::Err(WireError::new(WireErrorKind::NotADirectory, "not a dir")),
            ControlReply::Err(WireError::new(WireErrorKind::IsADirectory, "is a dir")),
            ControlReply::Err(WireError::new(
                WireErrorKind::DirectoryNotEmpty,
                "not empty",
            )),
            ControlReply::Err(WireError::new(WireErrorKind::FileTooLarge, "too large")),
            ControlReply::Err(WireError::new(WireErrorKind::GitUnavailable, "no git")),
            ControlReply::Err(WireError::new(WireErrorKind::TimedOut, "timed out")),
            ControlReply::Err(WireError::new(WireErrorKind::ConnectionReset, "reset")),
            ControlReply::Err(WireError::new(
                WireErrorKind::LimitExceeded,
                "workspace full",
            )),
            ControlReply::Err(WireError::new(WireErrorKind::Other, "something else")),
        ]
    }

    fn every_event() -> Vec<ControlEvent> {
        vec![
            ControlEvent::Watch {
                id: 3,
                paths: vec!["/home/me/proj/src/main.rs".into()],
            },
            ControlEvent::WatchOverflow { id: 3 },
            ControlEvent::PaneExited {
                pane_id: 9,
                code: Some(0),
            },
            ControlEvent::PaneExited {
                pane_id: 9,
                code: None,
            },
            ControlEvent::AgentStatus {
                pane_id: 9,
                json: serde_json::json!({ "state": "thinking" }),
            },
            ControlEvent::AgentSessionActivity {
                id: sample_agent_session_id(),
                revision: 3,
            },
            ControlEvent::Preempted {
                workspace: "w1".into(),
                by: "other-laptop".into(),
            },
            ControlEvent::GuiOpen {
                path: Some("/home/me/proj".into()),
                workspace: Some(WorkspaceId::new()),
            },
        ]
    }

    fn hello() -> ControlHello {
        ControlHello {
            control_version: CONTROL_VERSION,
            workspace: Some("w1".into()),
            client_token: "tok".into(),
            client_hostname: "laptop".into(),
            gui: false,
            features: vec![feature::AGENT_SESSIONS.into()],
        }
    }

    fn sample_agent_session_id() -> AgentSessionId {
        "0f8fad5b-d9cb-469f-a165-70867728950e".parse().unwrap()
    }

    #[test]
    fn the_server_instance_is_one_value_per_process() {
        let first = server_instance();
        assert!(!first.is_empty(), "an empty instance means \"unknown\"");
        assert_eq!(first, server_instance());
    }

    #[test]
    fn the_server_start_instant_is_fixed_per_process() {
        let first = server_started();
        assert_eq!(first, server_started(), "uptime needs one fixed origin");
        assert!(first.elapsed() >= Duration::ZERO);
    }

    #[test]
    fn a_hello_without_an_instance_still_decodes() {
        let json = r#"{"control_version":2,"protocol_version":3,"build":"26.7.6",
                       "separator":"/","home":"/home/me"}"#;
        let ok: ControlHelloOk = serde_json::from_str(json).expect("decodes without instance");
        assert_eq!(ok.instance, "");
        assert!(ok.features.is_empty());
    }

    #[test]
    fn an_old_client_hello_defaults_to_a_non_gui_connection() {
        let json = r#"{"control_version":5,"workspace":null,"client_token":"tok",
                       "client_hostname":"laptop"}"#;
        let hello: ControlHello = serde_json::from_str(json).expect("decodes without gui role");
        assert!(!hello.gui);
        assert!(hello.features.is_empty());
    }

    #[test]
    fn an_old_client_decodes_a_machine_snapshot_carrying_agent_sessions() {
        #[derive(Deserialize)]
        struct LegacyWorkspace {
            id: WorkspaceId,
            #[serde(default)]
            #[allow(dead_code)]
            name: Option<String>,
            #[serde(default)]
            tabs: Vec<crate::core::machine::Tab>,
            #[serde(default)]
            #[allow(dead_code)]
            active_tab: Option<crate::core::machine::TabId>,
        }
        #[derive(Deserialize)]
        struct LegacyMachine {
            #[serde(default)]
            workspaces: Vec<LegacyWorkspace>,
            #[serde(default)]
            #[allow(dead_code)]
            panes: Vec<crate::core::machine::PaneRecord>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum LegacyReplyOk {
            MachineTree(Box<LegacyMachine>),
        }
        #[derive(Deserialize)]
        enum LegacyControlReply {
            #[serde(rename = "ok")]
            Ok(LegacyReplyOk),
        }

        let workspace_id = WorkspaceId::default();
        let workspace: crate::core::machine::Workspace =
            serde_json::from_value(serde_json::json!({
                "id": workspace_id,
                "agent_sessions": [{
                    "id": sample_agent_session_id(),
                    "workspace": workspace_id,
                    "agent": "pi",
                    "title": "legacy decode",
                    "phase": "running",
                    "status": "working",
                    "created_at": 1,
                    "last_activity_at": 1,
                    "revision": 2
                }]
            }))
            .expect("a workspace with a virtual session");
        let machine = crate::core::machine::Machine {
            workspaces: vec![workspace],
            panes: Vec::new(),
        };
        let json =
            serde_json::to_string(&ControlReply::Ok(ReplyOk::MachineTree(Box::new(machine))))
                .unwrap();
        assert!(json.contains("\"agent_sessions\""), "{json}");

        let legacy: LegacyControlReply = serde_json::from_str(&json)
            .expect("an old client ignores the additive Workspace.agent_sessions field");
        let LegacyControlReply::Ok(LegacyReplyOk::MachineTree(legacy)) = legacy;
        assert_eq!(legacy.workspaces.len(), 1);
        assert_eq!(legacy.workspaces[0].id, workspace_id);
        assert!(legacy.workspaces[0].tabs.is_empty());
    }

    #[test]
    fn hello_features_are_additive_and_old_daemons_ignore_them() {
        let hello = ControlHello::host_rpc("tok", "laptop");
        assert!(hello.features.iter().any(|f| f == feature::AGENT_SESSIONS));
        assert!(
            hello
                .features
                .iter()
                .any(|f| f == feature::AGENT_SESSION_INPUT)
        );
        let json = serde_json::to_string(&hello).unwrap();
        assert!(
            json.contains("\"features\":[\"agent-sessions\",\"agent-session-input\"]"),
            "{json}"
        );
        let back: ControlHello = serde_json::from_str(&json).unwrap();
        assert_eq!(back, hello);

        let old = ControlHello {
            features: Vec::new(),
            ..hello
        };
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("\"features\""), "{json}");
    }

    #[test]
    fn input_request_debug_output_redacts_the_raw_text() {
        let id = sample_agent_session_id();
        let secret = "/model secret-token-123\nmultibyte é";
        let req = ControlRequest::AgentSessionInput {
            id,
            text: secret.into(),
        };
        let shown = format!("{req:?}");
        assert!(!shown.contains("secret-token-123"));
        assert!(!shown.contains("multibyte"));
        assert!(shown.contains("redacted"), "{shown}");
        assert!(shown.contains(&id.to_string()), "{shown}");
        // Other fields still describe the request shape.
        let cap = format!(
            "{:?}",
            ControlRequest::AgentSessionInputCapability { id, version: 1 }
        );
        assert!(cap.contains("agent_session_input_capability"), "{cap}");
    }

    #[test]
    fn agent_session_wire_shapes_match_the_frozen_protocol() {
        let ws = WorkspaceId::default();
        let start = ControlRequest::AgentSessionReport {
            report: AgentSessionReport::Start {
                id: None,
                identity: AgentSessionIdentity {
                    parent: Some(ParentRef::Pane { pane: 42 }),
                    agent: "pi".into(),
                    external_id: None,
                    external_sub_id: None,
                    instance: None,
                },
                title: Some("parser fix".into()),
                cwd: None,
                project_root: None,
                group: None,
                workspace: Some(ws),
                resumable: false,
                capabilities: SessionCapabilities::default(),
                reported_by: ReportedBy::Explicit,
            },
        };
        let value = serde_json::to_value(&start).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "agent_session_report": {
                    "report": {
                        "kind": "start",
                        "identity": {
                            "parent": {"kind": "pane", "pane": 42},
                            "agent": "pi",
                            "external_id": null,
                            "external_sub_id": null,
                            "instance": null
                        },
                        "title": "parser fix",
                        "workspace": ws.to_string(),
                        "resumable": false,
                        "capabilities": {"decision_via_hook": false, "input_channel": false},
                        "reported_by": "explicit"
                    }
                }
            })
        );

        let id = sample_agent_session_id();
        let event = ControlRequest::AgentSessionReport {
            report: AgentSessionReport::Event {
                id,
                event: AgentSessionEventKind::Prompt {
                    text: "add tests".into(),
                },
                reported_by: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "agent_session_report": {
                    "report": {
                        "kind": "event",
                        "id": id.to_string(),
                        "event": {"kind": "prompt", "text": "add tests"}
                    }
                }
            })
        );

        let end = ControlRequest::AgentSessionReport {
            report: AgentSessionReport::End {
                id,
                outcome: SessionOutcome::Succeeded,
                message: None,
                reported_by: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&end).unwrap(),
            serde_json::json!({
                "agent_session_report": {
                    "report": {
                        "kind": "end",
                        "id": id.to_string(),
                        "outcome": "succeeded"
                    }
                }
            })
        );

        let log = ControlRequest::AgentSessionLog {
            id,
            limit: Some(200),
        };
        assert_eq!(
            serde_json::to_value(&log).unwrap(),
            serde_json::json!({"agent_session_log": {"id": id.to_string(), "limit": 200}})
        );
        let dismiss = ControlRequest::AgentSessionDismiss { id };
        assert_eq!(
            serde_json::to_value(&dismiss).unwrap(),
            serde_json::json!({"agent_session_dismiss": {"id": id.to_string()}})
        );
        assert_eq!(
            serde_json::to_value(WireErrorKind::LimitExceeded).unwrap(),
            serde_json::json!("limit_exceeded")
        );
        assert_eq!(
            serde_json::to_value(ControlEvent::AgentSessionActivity { id, revision: 4 }).unwrap(),
            serde_json::json!({
                "agent_session_activity": {"id": id.to_string(), "revision": 4}
            })
        );
        assert_eq!(
            serde_json::to_value(ReplyOk::AgentSessionReport(AgentSessionReportAck {
                id,
                revision: 1,
                created: true,
                applied: true,
            }))
            .unwrap(),
            serde_json::json!({
                "agent_session_report": {
                    "id": id.to_string(),
                    "revision": 1,
                    "created": true,
                    "applied": true
                }
            })
        );
        assert_eq!(
            serde_json::to_value(ReplyOk::AgentSessionLog(AgentSessionLogReply {
                task: None,
                operation: None,
                id,
                revision: 1,
                entries: Vec::new(),
                truncated: false,
            }))
            .unwrap(),
            serde_json::json!({
                "agent_session_log": {
                    "id": id.to_string(),
                    "revision": 1,
                    "entries": [],
                    "truncated": false
                }
            })
        );

        assert_eq!(
            ControlRequest::AgentSessionReport {
                report: AgentSessionReport::End {
                    id,
                    outcome: SessionOutcome::Failed,
                    message: None,
                    reported_by: None,
                }
            }
            .deadline(),
            Duration::from_secs(5)
        );
        assert_eq!(
            ControlRequest::AgentSessionLog { id, limit: None }.deadline(),
            Duration::from_secs(5)
        );
        assert_eq!(
            ControlRequest::AgentSessionDismiss { id }.deadline(),
            Duration::from_secs(5)
        );
        let decision = ControlRequest::AgentSessionDecision {
            id,
            request_id: "req-1".into(),
            decision: AgentSessionDecision::Deny,
        };
        assert_eq!(
            serde_json::to_value(&decision).unwrap(),
            serde_json::json!({
                "agent_session_decision": {
                    "id": id.to_string(),
                    "request_id": "req-1",
                    "decision": "deny"
                }
            })
        );
        assert_eq!(decision.deadline(), Duration::from_secs(5));
        assert_eq!(
            serde_json::to_value(ReplyOk::AgentSessionDecision(AgentSessionDecisionAck {
                id,
                request_id: "req-1".into(),
                revision: 4,
            }))
            .unwrap(),
            serde_json::json!({
                "agent_session_decision": {
                    "id": id.to_string(),
                    "request_id": "req-1",
                    "revision": 4
                }
            })
        );
        assert_eq!(
            serde_json::to_value(ControlRequest::AgentSessionInput {
                id,
                text: "/raw\n/multibyte é".into(),
            })
            .unwrap(),
            serde_json::json!({
                "agent_session_input": {
                    "id": id.to_string(),
                    "text": "/raw\n/multibyte é"
                }
            })
        );
        assert_eq!(
            serde_json::to_value(ControlRequest::AgentSessionInputCapability { id, version: 1 })
                .unwrap(),
            serde_json::json!({
                "agent_session_input_capability": {
                    "id": id.to_string(),
                    "version": 1
                }
            })
        );
        assert_eq!(
            serde_json::to_value(ControlRequest::AgentSessionInputStatus {
                id,
                message_id: "11111111-1111-4111-8111-111111111111".into(),
            })
            .unwrap(),
            serde_json::json!({
                "agent_session_input_status": {
                    "id": id.to_string(),
                    "message_id": "11111111-1111-4111-8111-111111111111"
                }
            })
        );
        assert_eq!(
            ControlRequest::AgentSessionInput {
                id,
                text: "x".into()
            }
            .deadline(),
            Duration::from_secs(5)
        );
        assert_eq!(
            ControlRequest::AgentSessionInputCapability { id, version: 1 }.deadline(),
            Duration::from_secs(5)
        );
        assert_eq!(
            ControlRequest::AgentSessionInputStatus {
                id,
                message_id: "11111111-1111-4111-8111-111111111111".into()
            }
            .deadline(),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn decision_feature_is_opt_in_for_control_hellos() {
        assert_eq!(feature::AGENT_SESSION_DECISIONS, "agent-session-decisions");
        let rpc = ControlHello::host_rpc("tok", "laptop");
        assert!(rpc.features.iter().any(|f| f == feature::AGENT_SESSIONS));
        assert!(
            !rpc.features
                .iter()
                .any(|f| f == feature::AGENT_SESSION_DECISIONS),
            "default host_rpc/mobile peers do not declare decision forwarding"
        );
        let enabled = ControlHello::host_rpc("tok", "laptop").with_agent_session_decisions();
        assert_eq!(
            enabled
                .features
                .iter()
                .filter(|f| *f == feature::AGENT_SESSION_DECISIONS)
                .count(),
            1
        );
        assert_eq!(
            enabled.clone().with_agent_session_decisions(),
            enabled,
            "builder is idempotent"
        );
        let gui = ControlHello::gui("tok", "desktop");
        assert!(gui.gui);
        assert!(
            gui.features
                .iter()
                .any(|f| f == feature::AGENT_SESSION_DECISIONS)
        );
    }

    fn hello_ok() -> ControlHelloOk {
        ControlHelloOk {
            control_version: CONTROL_VERSION,
            protocol_version: crate::daemon::protocol::PROTOCOL_VERSION,
            build: "26.7.5".into(),
            separator: '/',
            home: "/home/me".into(),
            features: vec![feature::CONTROL.into(), feature::HOST_RPC.into()],
            instance: "test-instance".into(),
        }
    }

    #[test]
    fn client_messages_round_trip() {
        let mut msgs = vec![
            ControlClientMsg::Hello(hello()),
            ControlClientMsg::Hello(ControlHello::host_rpc("tok", "laptop")),
            ControlClientMsg::Cancel { req_id: 1 },
            ControlClientMsg::Cancel { req_id: u64::MAX },
            ControlClientMsg::RequestBlob {
                req_id: 5,
                req: ControlRequest::WriteFile {
                    path: "/tmp/x".into(),
                },
                blob: vec![0x00, 0xff, b'h', b'i'],
            },
            ControlClientMsg::RequestBlob {
                req_id: 6,
                req: ControlRequest::WriteFile {
                    path: "/tmp/empty".into(),
                },
                blob: Vec::new(),
            },
        ];
        for (i, req) in every_request().into_iter().enumerate() {
            msgs.push(ControlClientMsg::Request {
                req_id: i as u64 + 1,
                req,
            });
        }

        for msg in &msgs {
            let mut buf = Vec::new();
            msg.encode(&mut buf).unwrap();
            let got = ControlClientMsg::read(&mut Cursor::new(&buf)).unwrap();
            assert_eq!(&got, msg, "client message did not survive the round trip");
        }
    }

    /// One agent an older client has never heard of must not cost it the
    /// reply, and with that the whole control link.
    #[test]
    fn a_reply_that_names_an_agent_this_build_does_not_know_is_still_read() {
        let past = |agent| {
            serde_json::json!({
                "agent": agent, "id": "s", "cwd": null, "title": "t", "branch": null, "updated": 1,
            })
        };
        let sessions =
            serde_json::json!({ "agent_sessions": [past("NotYetInvented"), past("Pi")] });
        match serde_json::from_value(sessions).expect("the reply is read") {
            ReplyOk::AgentSessions(sessions) => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].agent, crate::core::cli_agent::CLIAgent::Pi);
            }
            other => panic!("expected the sessions, got {other:?}"),
        }
        let state = serde_json::json!({ "pane_id": 4, "agent": "NotYetInvented", "state": {} });
        let state: PaneAgentState = serde_json::from_value(state).expect("the state is read");
        assert_eq!((state.pane_id, state.agent), (4, None));
    }

    #[test]
    fn server_messages_round_trip() {
        let mut msgs = vec![
            ControlServerMsg::HelloOk(hello_ok()),
            ControlServerMsg::ResponseBlob {
                req_id: 9,
                reply: ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
                blob: b"file contents\0\xff".to_vec(),
            },
            ControlServerMsg::ResponseBlob {
                req_id: 10,
                reply: ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
                blob: Vec::new(),
            },
        ];
        for (i, reply) in every_reply().into_iter().enumerate() {
            msgs.push(ControlServerMsg::Response {
                req_id: i as u64 + 1,
                reply,
            });
        }
        for event in every_event() {
            msgs.push(ControlServerMsg::Event(event));
        }

        for msg in &msgs {
            let mut buf = Vec::new();
            msg.encode(&mut buf).unwrap();
            let got = ControlServerMsg::read(&mut Cursor::new(&buf)).unwrap();
            assert_eq!(&got, msg, "server message did not survive the round trip");
        }
    }

    #[test]
    fn frame_layout_matches_the_contract() {
        let mut buf = Vec::new();
        ControlClientMsg::RequestBlob {
            req_id: 0x0102_0304_0506_0708,
            req: ControlRequest::WriteFile { path: "/x".into() },
            blob: vec![0xaa, 0xbb],
        }
        .encode(&mut buf)
        .unwrap();

        let payload_len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(buf[4], 62, "REQUEST_BLOB is kind 62");
        assert_eq!(
            buf.len(),
            5 + payload_len,
            "frame length covers the payload"
        );

        let payload = &buf[5..];
        assert_eq!(
            &payload[..8],
            &0x0102_0304_0506_0708u64.to_le_bytes(),
            "req_id is 8 bytes, little-endian, first"
        );
        let json_n = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
        let json = &payload[12..12 + json_n];
        assert_eq!(
            serde_json::from_slice::<ControlRequest>(json).unwrap(),
            ControlRequest::WriteFile { path: "/x".into() }
        );
        assert_eq!(&payload[12 + json_n..], &[0xaa, 0xbb], "blob is the tail");
        assert_eq!(
            payload_len,
            12 + json_n + 2,
            "payload_len == 12 + json_n + blob_len"
        );
    }

    #[test]
    fn non_blob_frames_have_no_tail() {
        let mut buf = Vec::new();
        ControlClientMsg::Request {
            req_id: 1,
            req: ControlRequest::Ping,
        }
        .encode(&mut buf)
        .unwrap();
        let payload_len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        let json_n = u32::from_le_bytes(buf[13..17].try_into().unwrap()) as usize;
        assert_eq!(payload_len, 12 + json_n);
    }

    #[test]
    fn cancel_is_twelve_bytes_with_an_empty_json_head() {
        let mut buf = Vec::new();
        ControlClientMsg::Cancel { req_id: 77 }
            .encode(&mut buf)
            .unwrap();
        assert_eq!(u32::from_le_bytes(buf[..4].try_into().unwrap()), 12);
        assert_eq!(buf[4], 63);
        assert_eq!(&buf[5..13], &77u64.to_le_bytes());
        assert_eq!(&buf[13..17], &0u32.to_le_bytes());
        assert_eq!(buf.len(), 17);
    }

    #[test]
    fn a_git_chunk_crosses_the_wire_as_base64() {
        let bytes: Vec<u8> = (0..8192u32).map(|i| b'a' + (i % 26) as u8).collect();
        let event = ControlEvent::GitChunk {
            id: 7,
            bytes: bytes.clone(),
        };
        let json = to_json(&event).unwrap();
        assert!(
            json.len() < bytes.len() * 2,
            "a {}-byte chunk encoded to {} bytes of JSON — the array-of-numbers \
             encoding is back",
            bytes.len(),
            json.len()
        );

        let (k, payload) = ControlServerMsg::Event(event).to_frame().unwrap();
        match ControlServerMsg::from_frame(k, payload).unwrap() {
            ControlServerMsg::Event(ControlEvent::GitChunk { id, bytes: got }) => {
                assert_eq!(id, 7);
                assert_eq!(got, bytes, "the bytes survive the encoding exactly");
            }
            other => panic!("expected a GitChunk, got {other:?}"),
        }
    }

    #[test]
    fn the_git_chunk_ceiling_leaves_room_for_base64_and_the_envelope() {
        let encoded = GIT_STREAM_CHUNK_MAX / 3 * 4 + 4;
        assert!(
            encoded + 4096 < MAX_FRAME,
            "a full chunk encodes to {encoded} bytes against a {MAX_FRAME}-byte frame limit"
        );
        const {
            assert!(
                GIT_STREAM_CHUNK_MAX > GIT_STREAM_CHUNK,
                "the ceiling is a backstop for an oversized line, not the batch target"
            )
        };
    }

    #[test]
    fn events_carry_a_zero_req_id() {
        let mut buf = Vec::new();
        ControlServerMsg::Event(ControlEvent::WatchOverflow { id: 1 })
            .encode(&mut buf)
            .unwrap();
        assert_eq!(buf[4], 63);
        assert_eq!(&buf[5..13], &0u64.to_le_bytes());
    }

    #[test]
    fn short_payload_is_invalid_data() {
        for len in 0..CONTROL_HEADER {
            let payload = vec![0u8; len];
            for k in [kind::REQUEST, kind::REQUEST_BLOB, kind::CANCEL] {
                let e = ControlClientMsg::from_frame(k, payload.clone()).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "kind {k}, len {len}");
            }
            for k in [kind::RESPONSE, kind::RESPONSE_BLOB, kind::EVENT] {
                let e = ControlServerMsg::from_frame(k, payload.clone()).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "kind {k}, len {len}");
            }
        }
    }

    #[test]
    fn oversized_json_len_is_invalid_data_not_a_panic() {
        for json_n in [13u32, 1_000_000, u32::MAX] {
            let mut payload = Vec::new();
            payload.extend_from_slice(&1u64.to_le_bytes());
            payload.extend_from_slice(&json_n.to_le_bytes());
            payload.extend_from_slice(b"{}");
            let e = ControlClientMsg::from_frame(kind::REQUEST, payload.clone()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "json_n {json_n}");
            let e = ControlServerMsg::from_frame(kind::RESPONSE_BLOB, payload).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "json_n {json_n}");
        }
    }

    #[test]
    fn trailing_bytes_on_a_non_blob_kind_are_invalid_data() {
        let json = serde_json::to_vec(&ControlRequest::Ping).unwrap();
        let mut payload = encode_body(1, &json, b"extra").unwrap();
        let e = ControlClientMsg::from_frame(kind::REQUEST, payload.clone()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        payload = encode_body(1, &[], b"extra").unwrap();
        let e = ControlClientMsg::from_frame(kind::CANCEL, payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let json = serde_json::to_vec(&ControlEvent::WatchOverflow { id: 1 }).unwrap();
        let payload = encode_body(0, &json, b"extra").unwrap();
        let e = ControlServerMsg::from_frame(kind::EVENT, payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn event_with_a_nonzero_req_id_is_invalid_data() {
        let json = serde_json::to_vec(&ControlEvent::WatchOverflow { id: 1 }).unwrap();
        let payload = encode_body(9, &json, &[]).unwrap();
        let e = ControlServerMsg::from_frame(kind::EVENT, payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn zero_req_id_is_rejected_on_requests_and_responses() {
        let json = serde_json::to_vec(&ControlRequest::Ping).unwrap();
        let payload = encode_body(0, &json, &[]).unwrap();
        for k in [kind::REQUEST, kind::CANCEL] {
            let e = ControlClientMsg::from_frame(k, payload.clone()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "kind {k}");
        }
        let e = ControlClientMsg::from_frame(kind::REQUEST_BLOB, payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let json = serde_json::to_vec(&ControlReply::Ok(ReplyOk::Unit)).unwrap();
        let payload = encode_body(0, &json, &[]).unwrap();
        for k in [kind::RESPONSE, kind::RESPONSE_BLOB] {
            let e = ControlServerMsg::from_frame(k, payload.clone()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "kind {k}");
        }

        let mut buf = Vec::new();
        assert!(
            ControlClientMsg::Request {
                req_id: 0,
                req: ControlRequest::Ping
            }
            .encode(&mut buf)
            .is_err()
        );
    }

    #[test]
    fn unknown_kinds_are_invalid_data() {
        for k in [0u8, 1, 13, 40, 50, 59, 64, 69, 200, 255] {
            let e = ControlClientMsg::from_frame(k, vec![0; 32]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "client kind {k}");
            let e = ControlServerMsg::from_frame(k, vec![0; 32]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "server kind {k}");
        }
    }

    #[test]
    fn control_kinds_sit_in_their_own_range() {
        let ours = [
            kind::HELLO,
            kind::REQUEST,
            kind::REQUEST_BLOB,
            kind::CANCEL,
            kind::HELLO_OK,
            kind::RESPONSE,
            kind::RESPONSE_BLOB,
            kind::EVENT,
        ];
        for k in ours {
            assert!((60..=63).contains(&k), "control kind {k} left its range");
            assert_ne!(k, 13, "13 is retired and must never be reused");
        }
        let taken: Vec<u8> = (1..=24).chain(30..=36).chain([40, 50]).collect();
        for k in ours {
            assert!(
                !taken.contains(&k),
                "control kind {k} collides with protocol"
            );
        }
    }

    #[test]
    fn malformed_json_is_invalid_data() {
        let payload = encode_body(1, b"{not json", &[]).unwrap();
        let e = ControlClientMsg::from_frame(kind::REQUEST, payload).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);

        let e = ControlClientMsg::from_frame(kind::HELLO, b"nope".to_vec()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversize_blob_is_refused_at_encode() {
        let blob = vec![0u8; MAX_FRAME];
        let mut sink = Vec::new();
        let e = ControlClientMsg::RequestBlob {
            req_id: 1,
            req: ControlRequest::WriteFile {
                path: "/tmp/huge".into(),
            },
            blob,
        }
        .encode(&mut sink)
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversize_declared_length_is_refused_at_decode() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&((MAX_FRAME + 1) as u32).to_le_bytes());
        buf.push(kind::REQUEST);
        let e = ControlClientMsg::read(&mut Cursor::new(&buf)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_frame_exactly_at_max_frame_survives() {
        let json = serde_json::to_vec(&ControlRequest::WriteFile {
            path: "/tmp/big".into(),
        })
        .unwrap();
        let blob = vec![0x5a; MAX_FRAME - CONTROL_HEADER - json.len()];
        let msg = ControlClientMsg::RequestBlob {
            req_id: 1,
            req: ControlRequest::WriteFile {
                path: "/tmp/big".into(),
            },
            blob,
        };
        let mut buf = Vec::new();
        msg.encode(&mut buf).unwrap();
        assert_eq!(
            u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize,
            MAX_FRAME
        );
        assert_eq!(ControlClientMsg::read(&mut Cursor::new(&buf)).unwrap(), msg);
    }

    #[test]
    fn error_kinds_round_trip_through_io() {
        use io::ErrorKind as K;
        let pairs = [
            (K::NotFound, WireErrorKind::NotFound),
            (K::PermissionDenied, WireErrorKind::PermissionDenied),
            (K::AlreadyExists, WireErrorKind::AlreadyExists),
            (K::InvalidInput, WireErrorKind::InvalidInput),
            (K::NotADirectory, WireErrorKind::NotADirectory),
            (K::IsADirectory, WireErrorKind::IsADirectory),
            (K::DirectoryNotEmpty, WireErrorKind::DirectoryNotEmpty),
            (K::FileTooLarge, WireErrorKind::FileTooLarge),
            (K::TimedOut, WireErrorKind::TimedOut),
            (K::ConnectionReset, WireErrorKind::ConnectionReset),
        ];
        for (io_kind, wire_kind) in pairs {
            let wire = WireError::from_io(&io::Error::new(io_kind, "boom"));
            assert_eq!(wire.kind, wire_kind, "io {io_kind:?} -> wire");
            assert_eq!(wire.into_io().kind(), io_kind, "wire {wire_kind:?} -> io");
        }
    }

    #[test]
    fn error_kinds_that_collapse_do_so_predictably() {
        use io::ErrorKind as K;
        for k in [K::BrokenPipe, K::UnexpectedEof, K::ConnectionReset] {
            assert_eq!(
                WireError::from_io(&io::Error::new(k, "x")).kind,
                WireErrorKind::ConnectionReset
            );
        }
        assert_eq!(
            WireError::from_io(&io::Error::new(K::InvalidFilename, "x")).kind,
            WireErrorKind::InvalidInput
        );
        assert_eq!(
            WireError::from_io(&io::Error::new(K::WouldBlock, "x")).kind,
            WireErrorKind::Other
        );
        assert_eq!(WireErrorKind::GitUnavailable.to_io_kind(), K::NotFound);
    }

    #[test]
    fn wire_error_message_survives_into_io() {
        let e = WireError::new(WireErrorKind::NotFound, "/home/me/gone: no such file").into_io();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("/home/me/gone"));
    }

    #[test]
    fn forwarded_wire_errors_keep_their_original_kind_through_io() {
        use WireErrorKind as W;
        for kind in [
            W::NotFound,
            W::PermissionDenied,
            W::AlreadyExists,
            W::InvalidInput,
            W::NotADirectory,
            W::IsADirectory,
            W::DirectoryNotEmpty,
            W::FileTooLarge,
            W::GitUnavailable,
            W::TimedOut,
            W::ConnectionReset,
            W::LimitExceeded,
            W::Other,
        ] {
            let original = WireError::new(kind, "relayed from the owning daemon");
            let io = original.clone().into_io();
            assert_eq!(
                WireError::from_io(&io),
                original,
                "wire kind {kind:?} collapsed through io::Error"
            );
        }
    }

    #[test]
    fn only_an_answer_of_the_peer_counts_as_its_refusal() {
        let answered = |kind| WireError::refused(&WireError::new(kind, "no").into_io());
        for kind in [
            WireErrorKind::NotFound,
            WireErrorKind::InvalidInput,
            WireErrorKind::LimitExceeded,
            WireErrorKind::Other,
        ] {
            assert!(answered(kind), "{kind:?}");
        }
        // What a request still waiting is told when the link goes down.
        assert!(!answered(WireErrorKind::ConnectionReset));
        assert!(!answered(WireErrorKind::TimedOut));
        assert!(!WireError::refused(&io::Error::new(
            io::ErrorKind::NotFound,
            "said on this side, not by the peer",
        )));
    }

    #[test]
    fn a_nonzero_git_exit_is_ok_not_err() {
        let reply = ControlReply::Ok(ReplyOk::Output(Output {
            status: Some(128),
            stdout: Vec::new(),
            stderr: b"not a git repository".to_vec(),
        }));
        let mut buf = Vec::new();
        ControlServerMsg::Response { req_id: 1, reply }
            .encode(&mut buf)
            .unwrap();
        match ControlServerMsg::read(&mut Cursor::new(&buf)).unwrap() {
            ControlServerMsg::Response { reply, .. } => {
                let ok = reply
                    .into_result()
                    .expect("a non-zero exit is not an error");
                match ok {
                    ReplyOk::Output(o) => {
                        assert_eq!(o.status, Some(128));
                        assert!(!o.success());
                        assert_eq!(o.stderr_trimmed(), "not a git repository");
                    }
                    other => panic!("expected Output, got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }
    }

    #[test]
    fn output_bytes_ride_as_base64_not_a_number_array() {
        let out = Output {
            status: Some(0),
            stdout: vec![0u8; 3000],
            stderr: Vec::new(),
        };
        let json = serde_json::to_string(&out).unwrap();
        assert!(
            json.contains("\"stdout\":\"AAAA"),
            "stdout should be a base64 string, got: {}",
            &json[..60.min(json.len())]
        );
        assert!(!json.contains("[0,0,0"), "must not be a number array");
        assert!(json.len() < 4200, "base64 payload is {} bytes", json.len());
        assert_eq!(serde_json::from_str::<Output>(&json).unwrap(), out);
    }

    #[test]
    fn deadlines_match_the_contract_table() {
        use ControlRequest as R;
        let s = Duration::from_secs;
        let cases: Vec<(R, Duration)> = vec![
            (R::Ping, s(5)),
            (
                R::ReadDir {
                    dir: "/".into(),
                    root: None,
                },
                s(5),
            ),
            (
                R::ReadDir {
                    dir: "/".into(),
                    root: Some("/".into()),
                },
                s(5),
            ),
            (R::Stat { path: "/".into() }, s(5)),
            (R::Exists { path: "/".into() }, s(5)),
            (R::Canonicalize { path: "/".into() }, s(5)),
            (R::RepoRoot { path: "/".into() }, s(5)),
            (R::WatchOpen { dirs: vec![] }, s(5)),
            (
                R::WatchSet {
                    id: 1,
                    dirs: vec![],
                },
                s(5),
            ),
            (R::WatchClose { id: 1 }, s(5)),
            (
                R::ReadFile {
                    path: "/".into(),
                    max_bytes: 1,
                },
                s(30),
            ),
            (R::WriteFile { path: "/".into() }, s(120)),
            (R::CreateFileNew { path: "/".into() }, s(120)),
            (
                R::CreateDir {
                    path: "/".into(),
                    recursive: false,
                },
                s(120),
            ),
            (
                R::Rename {
                    from: "/".into(),
                    to: "/".into(),
                },
                s(120),
            ),
            (
                R::Remove {
                    path: "/".into(),
                    recursive: false,
                },
                s(120),
            ),
            (
                R::Git {
                    cwd: "/".into(),
                    args: vec![],
                },
                s(20),
            ),
            (
                R::Search {
                    roots: vec![],
                    query: String::new(),
                    limit: 1,
                    max_dirs: 1,
                    show_hidden: true,
                },
                s(20),
            ),
            (
                R::SearchContent {
                    roots: vec![],
                    query: ContentQuery::default(),
                    limits: ContentLimits::default(),
                },
                s(30),
            ),
            (
                R::GuiOpen {
                    path: None,
                    workspace: None,
                },
                s(5),
            ),
            (
                R::AgentSessionReport {
                    report: AgentSessionReport::Start {
                        id: None,
                        identity: AgentSessionIdentity {
                            parent: Some(ParentRef::Pane { pane: 42 }),
                            agent: "pi".into(),
                            external_id: Some("ext-1".into()),
                            external_sub_id: None,
                            instance: None,
                        },
                        title: None,
                        cwd: None,
                        project_root: None,
                        group: None,
                        workspace: Some(WorkspaceId::default()),
                        resumable: false,
                        capabilities: SessionCapabilities::default(),
                        reported_by: ReportedBy::Explicit,
                    },
                },
                s(5),
            ),
            (
                R::AgentSessionReport {
                    report: AgentSessionReport::Event {
                        id: sample_agent_session_id(),
                        event: AgentSessionEventKind::Start,
                        reported_by: None,
                    },
                },
                s(5),
            ),
            (
                R::AgentSessionReport {
                    report: AgentSessionReport::End {
                        id: sample_agent_session_id(),
                        outcome: SessionOutcome::Unknown,
                        message: None,
                        reported_by: None,
                    },
                },
                s(5),
            ),
            (
                R::AgentSessionLog {
                    id: sample_agent_session_id(),
                    limit: None,
                },
                s(5),
            ),
            (
                R::AgentSessionDismiss {
                    id: sample_agent_session_id(),
                },
                s(5),
            ),
            (
                R::AgentSessionDecision {
                    id: sample_agent_session_id(),
                    request_id: "req-1".into(),
                    decision: AgentSessionDecision::Allow,
                },
                s(5),
            ),
            (
                R::AgentSessionInputCapability {
                    id: sample_agent_session_id(),
                    version: 1,
                },
                s(5),
            ),
            (
                R::AgentSessionInput {
                    id: sample_agent_session_id(),
                    text: "hello".into(),
                },
                s(5),
            ),
            (
                R::AgentSessionInputStatus {
                    id: sample_agent_session_id(),
                    message_id: "11111111-1111-4111-8111-111111111111".into(),
                },
                s(5),
            ),
            (R::AgentStates, s(5)),
            (R::PaneProcs { pane_id: 7 }, s(5)),
            (R::Routes, s(5)),
            (R::Status, s(5)),
        ];
        assert_eq!(
            cases.len(),
            every_request().len(),
            "every request variant needs a deadline case"
        );
        for (req, want) in cases {
            assert_eq!(req.deadline(), want, "deadline for {req:?}");
        }
    }

    #[test]
    fn blob_shape_is_known_per_request() {
        for req in every_request() {
            let takes = matches!(req, ControlRequest::WriteFile { .. });
            let returns = matches!(req, ControlRequest::ReadFile { .. });
            assert_eq!(req.takes_blob(), takes, "takes_blob for {req:?}");
            assert_eq!(req.returns_blob(), returns, "returns_blob for {req:?}");
        }
    }

    #[test]
    fn hello_ok_round_trips_with_features() {
        let mut buf = Vec::new();
        ControlServerMsg::HelloOk(hello_ok())
            .encode(&mut buf)
            .unwrap();
        match ControlServerMsg::read(&mut Cursor::new(&buf)).unwrap() {
            ControlServerMsg::HelloOk(ok) => {
                assert_eq!(ok.separator, '/');
                assert_eq!(ok.home, "/home/me");
                assert!(ok.has_feature(feature::CONTROL));
                assert!(ok.has_feature(feature::HOST_RPC));
                assert!(!ok.has_feature("workspace-store"));
            }
            other => panic!("expected HelloOk, got {other:?}"),
        }
    }

    #[test]
    fn hello_ok_without_features_still_decodes() {
        let json = br#"{"control_version":1,"protocol_version":3,"build":"old",
                        "separator":"/","home":"/root"}"#;
        let ok: ControlHelloOk = serde_json::from_slice(json).unwrap();
        assert!(ok.features.is_empty());
        assert!(!ok.has_feature(feature::CONTROL));
    }

    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    fn client_with_peer<F>(events: EventSink, serve: F) -> ControlClient
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        client_over(|sock| sock, events, serve)
    }

    /// The same, with `link` around what the client writes to.
    fn client_over<W, F>(
        link: impl FnOnce(TcpStream) -> W,
        events: EventSink,
        serve: F,
    ) -> ControlClient
    where
        W: Write + Send + 'static,
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Hello(h) => assert_eq!(h.control_version, CONTROL_VERSION),
                other => panic!("expected Hello, got {other:?}"),
            }
            ControlServerMsg::HelloOk(hello_ok())
                .encode(&mut sock)
                .unwrap();
            sock.flush().unwrap();
            serve(sock);
        });
        let sock = TcpStream::connect(addr).unwrap();
        let r = sock.try_clone().unwrap();
        let closer: Arc<dyn LinkShutdown> = Arc::new(sock.try_clone().unwrap());
        ControlClient::connect_with(r, link(sock), Some(closer), &hello(), events).unwrap()
    }

    fn no_events() -> EventSink {
        Box::new(|_| {})
    }

    fn reply_to<W: Write>(w: &mut W, req_id: u64, reply: ReplyOk) {
        ControlServerMsg::Response {
            req_id,
            reply: ControlReply::Ok(reply),
        }
        .encode(w)
        .unwrap();
        w.flush().unwrap();
    }

    #[test]
    fn a_request_and_its_reply_cross_a_real_duplex_stream() {
        let client = client_with_peer(no_events(), |mut sock| {
            for _ in 0..3 {
                match ControlClientMsg::read(&mut sock) {
                    Ok(ControlClientMsg::Request { req_id, req }) => {
                        let reply = match req {
                            ControlRequest::Ping => ReplyOk::Pong,
                            ControlRequest::Stat { .. } => ReplyOk::Meta(meta()),
                            ControlRequest::Exists { .. } => ReplyOk::Bool(true),
                            other => panic!("unexpected request {other:?}"),
                        };
                        reply_to(&mut sock, req_id, reply);
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
        });

        assert_eq!(client.hello().separator, '/');
        assert_eq!(client.hello().home, "/home/me");
        assert!(client.is_connected());

        assert_eq!(client.call(ControlRequest::Ping).unwrap(), ReplyOk::Pong);
        assert_eq!(
            client
                .call(ControlRequest::Stat {
                    path: "/etc/hosts".into()
                })
                .unwrap(),
            ReplyOk::Meta(meta())
        );
        assert_eq!(
            client
                .call(ControlRequest::Exists {
                    path: "/etc".into()
                })
                .unwrap(),
            ReplyOk::Bool(true)
        );
    }

    #[test]
    fn a_slow_request_does_not_block_a_fast_one_behind_it() {
        let client = Arc::new(client_with_peer(no_events(), |mut sock| {
            let mut parked_git = None;
            loop {
                match ControlClientMsg::read(&mut sock).unwrap() {
                    ControlClientMsg::Request { req_id, req } => match req {
                        ControlRequest::Git { .. } => parked_git = Some(req_id),
                        ControlRequest::ReadDir { .. } => {
                            reply_to(&mut sock, req_id, ReplyOk::Entries(vec![]));
                            thread::sleep(Duration::from_millis(250));
                            reply_to(
                                &mut sock,
                                parked_git.expect("git arrived first"),
                                ReplyOk::Output(Output {
                                    status: Some(0),
                                    stdout: b"clean".to_vec(),
                                    stderr: Vec::new(),
                                }),
                            );
                            return;
                        }
                        other => panic!("unexpected request {other:?}"),
                    },
                    other => panic!("unexpected message {other:?}"),
                }
            }
        }));

        let (done_tx, done_rx) = mpsc::channel::<&'static str>();

        let slow_client = Arc::clone(&client);
        let slow_done = done_tx.clone();
        let slow = thread::spawn(move || {
            let out = slow_client
                .call(ControlRequest::Git {
                    cwd: "/repo".into(),
                    args: vec!["status".into()],
                })
                .unwrap();
            slow_done.send("git").unwrap();
            out
        });

        thread::sleep(Duration::from_millis(100));
        let entries = client
            .call(ControlRequest::ReadDir {
                dir: "/repo".into(),
                root: None,
            })
            .unwrap();
        done_tx.send("read_dir").unwrap();

        assert_eq!(entries, ReplyOk::Entries(vec![]));
        assert_eq!(
            done_rx.recv().unwrap(),
            "read_dir",
            "the fast request must finish first even though it was issued second"
        );
        assert_eq!(done_rx.recv().unwrap(), "git");
        assert!(matches!(
            slow.join().unwrap(),
            ReplyOk::Output(o) if o.stdout_trimmed() == "clean"
        ));
    }

    /// `post` returns while the peer is still sitting on its answer, and that
    /// answer, when it does arrive, is not handed to the next caller.
    #[test]
    fn a_post_does_not_wait_for_its_answer() {
        let (seen_tx, seen_rx) = mpsc::channel::<u64>();
        let (answer_tx, answer_rx) = mpsc::channel::<()>();
        let client = client_with_peer(no_events(), move |mut sock| {
            let closed = match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request {
                    req_id,
                    req: ControlRequest::WatchClose { id: 7 },
                } => req_id,
                other => panic!("unexpected message {other:?}"),
            };
            seen_tx.send(closed).unwrap();
            answer_rx.recv().unwrap();
            reply_to(&mut sock, closed, ReplyOk::Unit);
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { req_id, .. } => {
                    reply_to(&mut sock, req_id, ReplyOk::Path("/next".into()))
                }
                other => panic!("unexpected message {other:?}"),
            }
        });

        client.post(ControlRequest::WatchClose { id: 7 }).unwrap();
        seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the post reached the peer");
        answer_tx.send(()).unwrap();

        let next = client
            .call(ControlRequest::Canonicalize {
                path: "/next".into(),
            })
            .unwrap();
        assert_eq!(next, ReplyOk::Path("/next".into()));
    }

    /// Nor for the link, which a file can have for as long as it takes to send.
    #[test]
    fn a_post_does_not_wait_for_a_file_that_is_being_sent() {
        const FILE: usize = 4096;

        /// Stops at the file, the only write of that length, until it may go on.
        struct SlowLink {
            sock: TcpStream,
            stop: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
        }
        impl Write for SlowLink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if buf.len() >= FILE
                    && let Some((at_the_file, may_go_on)) = self.stop.take()
                {
                    at_the_file.send(()).unwrap();
                    may_go_on.recv().unwrap();
                }
                self.sock.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.sock.flush()
            }
        }

        let (at_the_file, is_at_the_file) = mpsc::channel();
        let (go_on, may_go_on) = mpsc::channel();
        let slow = |sock| SlowLink {
            sock,
            stop: Some((at_the_file, may_go_on)),
        };
        let client = Arc::new(client_over(slow, no_events(), |mut sock| {
            let file = match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::RequestBlob { req_id, .. } => req_id,
                other => panic!("unexpected message {other:?}"),
            };
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request {
                    req: ControlRequest::WatchClose { id: 7 },
                    ..
                } => {}
                other => panic!("unexpected message {other:?}"),
            }
            reply_to(&mut sock, file, ReplyOk::Path("/sent".into()));
        }));

        let sending = Arc::clone(&client);
        let file = thread::spawn(move || {
            let req = ControlRequest::WriteFile { path: "/f".into() };
            sending.call_with_blob(req, &[7; FILE])
        });
        let limit = Duration::from_secs(10);
        is_at_the_file.recv_timeout(limit).expect("it is sent");

        let (posted, has_posted) = mpsc::channel();
        let posting = Arc::clone(&client);
        thread::spawn(move || {
            let sent = posting.post(ControlRequest::WatchClose { id: 7 });
            let _ = posted.send(sent.is_ok());
        });
        let posted = has_posted.recv_timeout(limit);
        go_on.send(()).unwrap();
        assert_eq!(posted, Ok(true), "it waited for the file");
        // And it was sent after the file: the peer answers that only then.
        assert_eq!(file.join().unwrap().unwrap(), ReplyOk::Path("/sent".into()));
    }

    #[test]
    fn concurrent_callers_each_get_their_own_reply() {
        const N: u64 = 16;
        let client = Arc::new(client_with_peer(no_events(), |mut sock| {
            let mut seen = Vec::new();
            while (seen.len() as u64) < N {
                match ControlClientMsg::read(&mut sock).unwrap() {
                    ControlClientMsg::Request { req_id, req } => seen.push((req_id, req)),
                    other => panic!("unexpected message {other:?}"),
                }
            }
            for (req_id, req) in seen.into_iter().rev() {
                let path = match req {
                    ControlRequest::Canonicalize { path } => path,
                    other => panic!("unexpected request {other:?}"),
                };
                reply_to(&mut sock, req_id, ReplyOk::Path(path));
            }
        }));

        let handles: Vec<_> = (0..N)
            .map(|i| {
                let c = Arc::clone(&client);
                thread::spawn(move || {
                    let want = format!("/p/{i}");
                    let got = c
                        .call(ControlRequest::Canonicalize { path: want.clone() })
                        .unwrap();
                    assert_eq!(
                        got,
                        ReplyOk::Path(want),
                        "caller {i} received another caller's reply"
                    );
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn a_timeout_cancels_that_request_and_leaves_the_connection_usable() {
        let (saw_cancel_tx, saw_cancel_rx) = mpsc::channel();
        let client = client_with_peer(no_events(), move |mut sock| {
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { .. } => {}
                other => panic!("unexpected message {other:?}"),
            }
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Cancel { req_id } => saw_cancel_tx.send(req_id).unwrap(),
                other => panic!("expected Cancel, got {other:?}"),
            }
            reply_to(&mut sock, 1, ReplyOk::Path("/late".into()));
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { req_id, .. } => {
                    reply_to(&mut sock, req_id, ReplyOk::Pong)
                }
                other => panic!("unexpected message {other:?}"),
            }
        });

        let e = client
            .call_with_deadline(
                ControlRequest::Canonicalize {
                    path: "/slow".into(),
                },
                &[],
                Duration::from_millis(150),
            )
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert_eq!(saw_cancel_rx.recv().unwrap(), 1, "cancel names the request");

        assert!(client.is_connected(), "a timeout must not kill the link");
        assert_eq!(
            client.call(ControlRequest::Ping).unwrap(),
            ReplyOk::Pong,
            "the late reply to the abandoned request must not have been \
             mistaken for this one's"
        );
    }

    #[test]
    fn losing_the_link_fails_in_flight_requests_at_once() {
        let client = Arc::new(client_with_peer(no_events(), |mut sock| {
            let _ = ControlClientMsg::read(&mut sock);
            drop(sock);
        }));

        let started = Instant::now();
        let e = client
            .call(ControlRequest::ReadFile {
                path: "/big".into(),
                max_bytes: u64::MAX,
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "should fail on the hangup, not wait out the 30s ReadFile deadline"
        );
        assert!(!client.is_connected());

        let e = client.call(ControlRequest::Ping).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
    }

    #[test]
    fn blobs_ride_in_both_directions() {
        let content: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        let echoed = content.clone();
        let client = client_with_peer(no_events(), move |mut sock| {
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::RequestBlob { req_id, req, blob } => {
                    assert_eq!(
                        req,
                        ControlRequest::WriteFile {
                            path: "/tmp/f".into()
                        }
                    );
                    assert_eq!(blob, echoed);
                    reply_to(&mut sock, req_id, ReplyOk::Meta(meta()));
                }
                other => panic!("expected RequestBlob, got {other:?}"),
            }
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { req_id, .. } => {
                    ControlServerMsg::ResponseBlob {
                        req_id,
                        reply: ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
                        blob: echoed.clone(),
                    }
                    .encode(&mut sock)
                    .unwrap();
                    sock.flush().unwrap();
                }
                other => panic!("expected Request, got {other:?}"),
            }
        });

        let wrote = client
            .call_with_blob(
                ControlRequest::WriteFile {
                    path: "/tmp/f".into(),
                },
                &content,
            )
            .unwrap();
        assert_eq!(wrote, ReplyOk::Meta(meta()));

        let read = client
            .call_full(
                ControlRequest::ReadFile {
                    path: "/tmp/f".into(),
                    max_bytes: u64::MAX,
                },
                &[],
            )
            .unwrap();
        assert_eq!(read.reply, ReplyOk::FileMeta { meta: meta() });
        assert_eq!(read.blob, content, "the blob is the file's content");
    }

    #[test]
    fn an_error_reply_becomes_a_matching_io_error() {
        let client = client_with_peer(no_events(), |mut sock| {
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { req_id, .. } => {
                    ControlServerMsg::Response {
                        req_id,
                        reply: ControlReply::Err(WireError::new(
                            WireErrorKind::FileTooLarge,
                            "/big is 900 MB, over the 10 MB limit",
                        )),
                    }
                    .encode(&mut sock)
                    .unwrap();
                    sock.flush().unwrap();
                }
                other => panic!("unexpected message {other:?}"),
            }
        });

        let e = client
            .call(ControlRequest::ReadFile {
                path: "/big".into(),
                max_bytes: 10 * 1024 * 1024,
            })
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
        assert!(e.to_string().contains("900 MB"));
    }

    #[test]
    fn events_reach_the_sink_interleaved_with_replies() {
        let (tx, rx) = mpsc::channel();
        let sink: EventSink = Box::new(move |e| tx.send(e).unwrap());
        let client = client_with_peer(sink, |mut sock| {
            ControlServerMsg::Event(ControlEvent::Watch {
                id: 1,
                paths: vec!["/a".into()],
            })
            .encode(&mut sock)
            .unwrap();
            match ControlClientMsg::read(&mut sock).unwrap() {
                ControlClientMsg::Request { req_id, .. } => {
                    ControlServerMsg::Event(ControlEvent::WatchOverflow { id: 1 })
                        .encode(&mut sock)
                        .unwrap();
                    reply_to(&mut sock, req_id, ReplyOk::Pong);
                }
                other => panic!("unexpected message {other:?}"),
            }
            ControlServerMsg::Event(ControlEvent::Preempted {
                workspace: "w1".into(),
                by: "other".into(),
            })
            .encode(&mut sock)
            .unwrap();
            sock.flush().unwrap();
        });

        assert_eq!(client.call(ControlRequest::Ping).unwrap(), ReplyOk::Pong);
        let mut got = Vec::new();
        for _ in 0..3 {
            got.push(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(
            got,
            vec![
                ControlEvent::Watch {
                    id: 1,
                    paths: vec!["/a".into()]
                },
                ControlEvent::WatchOverflow { id: 1 },
                ControlEvent::Preempted {
                    workspace: "w1".into(),
                    by: "other".into()
                },
            ]
        );
    }

    #[test]
    fn request_ids_start_at_one_and_increase() {
        let (tx, rx) = mpsc::channel();
        let client = client_with_peer(no_events(), move |mut sock| {
            for _ in 0..4 {
                match ControlClientMsg::read(&mut sock).unwrap() {
                    ControlClientMsg::Request { req_id, .. } => {
                        tx.send(req_id).unwrap();
                        reply_to(&mut sock, req_id, ReplyOk::Pong);
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
        });
        for _ in 0..4 {
            client.call(ControlRequest::Ping).unwrap();
        }
        let ids: Vec<u64> = (0..4).map(|_| rx.recv().unwrap()).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
    }

    #[test]
    fn a_control_version_mismatch_names_both_versions() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = ControlClientMsg::read(&mut sock);
            let mut ok = hello_ok();
            ok.control_version = CONTROL_VERSION + 7;
            ok.build = "from-the-future".into();
            ControlServerMsg::HelloOk(ok).encode(&mut sock).unwrap();
            sock.flush().unwrap();
        });

        let sock = TcpStream::connect(addr).unwrap();
        let e = ControlClient::over_tcp(sock, &hello(), no_events()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        let msg = e.to_string();
        assert!(msg.contains("from-the-future"), "names the peer: {msg}");
        assert!(
            msg.contains(&format!("v{}", CONTROL_VERSION + 7)),
            "names their version: {msg}"
        );
        assert!(
            msg.contains(&format!("v{CONTROL_VERSION}")),
            "names ours: {msg}"
        );
        assert!(
            is_dialect_refusal(&msg),
            "and the GUI can tell this apart from an unreachable host, which is what \
             decides whether it may offer to replace the far end's binary: {msg}"
        );
    }

    #[test]
    fn other_connect_failures_are_not_dialect_refusals() {
        for other in [
            "Connection refused (os error 61)",
            "ssh: handshake failed: no matching key exchange method",
            "the remote tty7-server did not start: exit status 127",
            "could not resolve the remote home directory: Permission denied",
            "control peer answered the handshake with Bye instead of HELLO_OK",
        ] {
            assert!(!is_dialect_refusal(other), "{other}");
        }
        assert!(is_dialect_refusal(&dialect_refusal("26.7.6", 2, 3)));
    }

    #[test]
    fn a_dialect_refusal_parses_back_into_its_parts() {
        let wrapped = format!("java answered: {}", dialect_refusal("26.7.7-nightly", 4, 5));
        assert_eq!(
            parse_dialect_refusal(&wrapped),
            Some(DialectRefusal {
                peer_build: "26.7.7-nightly".into(),
                peer: 4,
                ours: 5,
            }),
            "the GUI reads the build and both versions back out to say which side is behind"
        );
        for other in [
            "Connection refused (os error 61)",
            "control peer answered the handshake with Bye instead of HELLO_OK",
        ] {
            assert_eq!(parse_dialect_refusal(other), None, "{other}");
        }
    }

    #[test]
    fn a_handshake_answered_with_the_wrong_frame_is_invalid_data() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = ControlClientMsg::read(&mut sock);
            ControlServerMsg::Event(ControlEvent::WatchOverflow { id: 1 })
                .encode(&mut sock)
                .unwrap();
            sock.flush().unwrap();
        });
        let sock = TcpStream::connect(addr).unwrap();
        let e = ControlClient::over_tcp(sock, &hello(), no_events()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn closing_an_idle_client_returns_promptly() {
        let client = client_with_peer(no_events(), |mut sock| {
            let _ = ControlClientMsg::read(&mut sock);
            thread::sleep(Duration::from_secs(30));
        });
        assert_eq!(client.call(ControlRequest::Ping).unwrap_err().kind(), {
            io::ErrorKind::TimedOut
        });

        let started = Instant::now();
        client.close();
        assert!(
            started.elapsed() < CLOSE_GRACE * 2,
            "close() took {:?}; it must not wait on a peer that will never speak",
            started.elapsed()
        );
    }

    #[test]
    fn dropping_an_idle_client_returns_promptly() {
        let client = client_with_peer(no_events(), |mut sock| {
            let _ = ControlClientMsg::read(&mut sock);
            thread::sleep(Duration::from_secs(30));
        });
        let started = Instant::now();
        drop(client);
        assert!(
            started.elapsed() < CLOSE_GRACE * 2,
            "drop took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn close_reaps_the_reader_when_the_link_can_be_shut_down() {
        let client = client_with_peer(no_events(), |mut sock| {
            let _ = ControlClientMsg::read(&mut sock);
            thread::sleep(Duration::from_secs(30));
        });
        let started = Instant::now();
        client.close();
        assert!(
            started.elapsed() < CLOSE_GRACE,
            "reader should have been reaped, not waited out: {:?}",
            started.elapsed()
        );
        assert!(!client.is_connected());
    }

    #[test]
    fn a_malformed_frame_tears_the_connection_down() {
        let client = client_with_peer(no_events(), |mut sock| {
            let _ = ControlClientMsg::read(&mut sock);
            write_frame(&mut sock, 64, &[0u8; 16]).unwrap();
            sock.flush().unwrap();
            thread::sleep(Duration::from_secs(2));
        });
        let e = client.call(ControlRequest::Ping).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert!(!client.is_connected());
    }

    /// What a wait makes of a link that is slow, and of one that has stopped.
    mod slow_link {
        use super::*;

        /// Far above the pause between two pieces, so that a busy machine does
        /// not turn a slow link into a stopped one.
        const LIMIT: Duration = Duration::from_secs(1);
        const PAUSE: Duration = Duration::from_millis(10);

        fn read_big() -> ControlRequest {
            ControlRequest::ReadFile {
                path: "/big".into(),
                max_bytes: u64::MAX,
            }
        }

        fn stat() -> ControlRequest {
            ControlRequest::Stat { path: "/f".into() }
        }

        fn next_request(sock: &mut TcpStream) -> Option<u64> {
            match ControlClientMsg::read(sock) {
                Ok(ControlClientMsg::Request { req_id, .. }) => Some(req_id),
                Ok(ControlClientMsg::RequestBlob { req_id, .. }) => Some(req_id),
                Ok(ControlClientMsg::Cancel { req_id }) => Some(req_id),
                _ => None,
            }
        }

        fn big_answer(req_id: u64) -> Vec<u8> {
            let mut wire = Vec::new();
            ControlServerMsg::ResponseBlob {
                req_id,
                reply: ControlReply::Ok(ReplyOk::FileMeta { meta: meta() }),
                blob: vec![7; 200_000],
            }
            .encode(&mut wire)
            .unwrap();
            wire
        }

        /// Not a pause of a fixed length after each piece: there are machines
        /// where ten milliseconds of sleep take fifty, and those add up.
        fn sleep_until(when: Instant) {
            thread::sleep(when.saturating_duration_since(Instant::now()));
        }

        /// Sends `wire` a piece at a time, over `time` or longer, and says when
        /// the last piece was about to go, unless the client is gone before.
        fn trickle(sock: &mut TcpStream, wire: &[u8], time: Duration) -> Instant {
            let pieces = (time.as_millis() / PAUSE.as_millis()) as usize;
            let mut last = Instant::now();
            let mut next = last;
            for piece in wire.chunks(wire.len().div_ceil(pieces)) {
                last = Instant::now();
                if sock.write_all(piece).is_err() {
                    break;
                }
                next += PAUSE;
                sleep_until(next);
            }
            last
        }

        /// `err` is of a request with the usual limit that ran out of time,
        /// not before it was up since `from`, nor long after.
        fn assert_timed_out(err: io::Error, from: Instant) {
            let took = from.elapsed();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(took >= LIMIT && took < LIMIT * 10, "after {took:?}");
        }

        #[test]
        fn a_request_does_not_time_out_while_its_answer_is_coming_in() {
            let client = client_with_peer(no_events(), |mut sock| {
                let req_id = next_request(&mut sock).unwrap();
                trickle(&mut sock, &big_answer(req_id), LIMIT * 3);
                next_request(&mut sock);
            });
            let got = client.call_with_deadline(read_big(), &[], LIMIT).unwrap();
            assert_eq!(got.blob.len(), 200_000);
        }

        /// The time to the first byte and the time between two each are less
        /// than the limit, and together they are more.
        #[test]
        fn a_request_does_not_time_out_between_two_pieces_of_its_answer() {
            let client = client_with_peer(no_events(), |mut sock| {
                let req_id = next_request(&mut sock).unwrap();
                let wire = big_answer(req_id);
                for piece in wire.chunks(wire.len().div_ceil(2)) {
                    thread::sleep(LIMIT * 2);
                    sock.write_all(piece).unwrap();
                }
                next_request(&mut sock);
            });
            client
                .call_with_deadline(read_big(), &[], LIMIT * 3)
                .unwrap();
        }

        #[test]
        fn a_request_does_not_time_out_behind_a_part_of_a_stream() {
            let client = client_with_peer(no_events(), |mut sock| {
                let req_id = next_request(&mut sock).unwrap();
                let mut part = Vec::new();
                ControlServerMsg::Event(ControlEvent::GitChunk {
                    id: 1,
                    bytes: vec![7; 60_000],
                })
                .encode(&mut part)
                .unwrap();
                trickle(&mut sock, &part, LIMIT * 3 / 2);
                trickle(&mut sock, &big_answer(req_id), LIMIT * 5 / 2);
                next_request(&mut sock);
            });
            let got = client.call_with_deadline(read_big(), &[], LIMIT).unwrap();
            assert_eq!(got.blob.len(), 200_000);
        }

        #[test]
        fn a_request_does_not_time_out_behind_the_answer_to_another() {
            let (begun, has_begun) = mpsc::channel();
            let client = Arc::new(client_with_peer(no_events(), move |mut sock| {
                let big = next_request(&mut sock).unwrap();
                let wire = big_answer(big);
                sock.write_all(&wire[..1000]).unwrap();
                begun.send(()).unwrap();
                let small = next_request(&mut sock).unwrap();
                trickle(&mut sock, &wire[1000..], LIMIT * 3);
                // And then it still has the time it had.
                thread::sleep(LIMIT / 2);
                reply_to(&mut sock, small, ReplyOk::Pong);
                next_request(&mut sock);
            }));
            let reading = Arc::clone(&client);
            let big =
                thread::spawn(move || reading.call_with_deadline(read_big(), &[], LIMIT * 60));
            has_begun.recv().unwrap();
            let ping = client.call_with_deadline(ControlRequest::Ping, &[], LIMIT);
            assert_eq!(ping.unwrap().reply, ReplyOk::Pong);
            assert_eq!(
                client.last_rtt(),
                None,
                "how long the big answer took is not how far the peer is"
            );
            assert_eq!(big.join().unwrap().unwrap().blob.len(), 200_000);
        }

        #[test]
        fn a_request_times_out_when_its_answer_stops_half_way() {
            let (stopped, stopped_at) = mpsc::channel();
            let client = client_with_peer(no_events(), move |mut sock| {
                let req_id = next_request(&mut sock).unwrap();
                let wire = big_answer(req_id);
                let last = trickle(&mut sock, &wire[..wire.len() / 2], LIMIT * 2);
                stopped.send(last).unwrap();
                next_request(&mut sock);
            });
            let err = client
                .call_with_deadline(read_big(), &[], LIMIT)
                .unwrap_err();
            assert_timed_out(err, stopped_at.recv().unwrap());
        }

        #[test]
        fn answers_that_come_in_one_after_the_other_are_all_waited_for() {
            let client = Arc::new(client_with_peer(no_events(), |mut sock| {
                let asked: Vec<_> = (0..3).map(|_| next_request(&mut sock).unwrap()).collect();
                let wire: Vec<_> = asked.into_iter().flat_map(big_answer).collect();
                trickle(&mut sock, &wire, LIMIT * 9 / 2);
                next_request(&mut sock);
            }));
            let reads = [(); 3].map(|()| {
                let client = Arc::clone(&client);
                thread::spawn(move || client.call_with_deadline(read_big(), &[], LIMIT))
            });
            for read in reads {
                assert_eq!(read.join().unwrap().unwrap().blob.len(), 200_000);
            }
        }

        /// The write returns with the last of the file still on its way, and
        /// what is sent next arrives after that.
        #[test]
        fn a_request_is_given_time_behind_a_file_on_its_way() {
            let (left, has_left) = mpsc::channel();
            let client = Arc::new(client_with_peer(no_events(), move |mut sock| {
                let file = next_request(&mut sock).unwrap();
                left.send(()).unwrap();
                let small = next_request(&mut sock).unwrap();
                thread::sleep(LIMIT * 2);
                reply_to(&mut sock, file, ReplyOk::Meta(meta()));
                reply_to(&mut sock, small, ReplyOk::Pong);
                let small = next_request(&mut sock).unwrap();
                assert_eq!(next_request(&mut sock), Some(small), "cancelled");
            }));
            let sending = Arc::clone(&client);
            let file = thread::spawn(move || {
                let req = ControlRequest::WriteFile { path: "/f".into() };
                sending.call_with_deadline(req, &vec![7; SEND_PIECE * 4], LIMIT * 60)
            });
            has_left.recv().unwrap();
            client.call_with_deadline(stat(), &[], LIMIT).unwrap();
            file.join().unwrap().unwrap();
            let from = Instant::now();
            let err = client.call_with_deadline(stat(), &[], LIMIT).unwrap_err();
            assert_timed_out(err, from);
        }

        /// Bytes that come in are not a sign of life for a request that they
        /// have nothing to do with.
        #[test]
        fn a_request_nobody_answers_times_out_on_a_busy_link() {
            let client = client_with_peer(no_events(), |mut sock| {
                next_request(&mut sock).unwrap();
                let event = ControlServerMsg::Event(ControlEvent::WatchOverflow { id: 1 });
                let until = Instant::now() + LIMIT * 20;
                while Instant::now() < until && event.encode(&mut sock).is_ok() {
                    thread::sleep(PAUSE);
                }
                next_request(&mut sock);
            });
            let from = Instant::now();
            let err = client.call_with_deadline(stat(), &[], LIMIT).unwrap_err();
            assert_timed_out(err, from);
        }

        /// Or the silence after it would pass for a message that has stopped,
        /// and put off the end of the requests that are waiting.
        #[test]
        fn a_message_that_was_handed_on_is_over() {
            let client = client_with_peer(no_events(), |mut sock| {
                let req_id = next_request(&mut sock).unwrap();
                reply_to(&mut sock, req_id, ReplyOk::Pong);
                next_request(&mut sock);
            });
            client.ping().unwrap();
            let give_up = Instant::now() + LIMIT * 20;
            while client.inner.traffic().partly_in().is_some() {
                assert!(Instant::now() < give_up, "never over");
                thread::sleep(PAUSE);
            }
        }

        /// There is hardly a moment when none of them is partly in.
        #[test]
        fn a_request_nobody_answers_times_out_behind_one_big_message_after_another() {
            let client = client_with_peer(no_events(), |mut sock| {
                next_request(&mut sock).unwrap();
                // For somebody who has given up on them.
                let wire = big_answer(u64::MAX).repeat(40);
                trickle(&mut sock, &wire, LIMIT * 20);
                next_request(&mut sock);
            });
            let from = Instant::now();
            let err = client.call_with_deadline(stat(), &[], LIMIT).unwrap_err();
            assert_timed_out(err, from);
        }
    }

    /// Which errors leave it open whether a file was changed.
    mod unanswered_changes {
        use super::*;

        fn changes() -> Vec<ControlRequest> {
            let path = || "/home/me/f".to_string();
            vec![
                ControlRequest::WriteFile { path: path() },
                ControlRequest::CreateFileNew { path: path() },
                ControlRequest::CreateDir {
                    path: path(),
                    recursive: false,
                },
                ControlRequest::Rename {
                    from: path(),
                    to: path(),
                },
                ControlRequest::Remove {
                    path: path(),
                    recursive: true,
                },
            ]
        }

        fn read(sock: &mut TcpStream) -> Option<u64> {
            match ControlClientMsg::read(sock) {
                Ok(ControlClientMsg::Request { req_id, .. })
                | Ok(ControlClientMsg::RequestBlob { req_id, .. }) => Some(req_id),
                _ => None,
            }
        }

        fn failure(client: &ControlClient, req: ControlRequest) -> io::Error {
            client
                .call_with_deadline(req, &[], Duration::from_millis(50))
                .unwrap_err()
        }

        #[test]
        fn a_change_that_is_not_answered_in_time_may_have_been_made() {
            let client = client_with_peer(no_events(), |mut sock| {
                let _ = io::copy(&mut sock, &mut io::sink());
            });
            for req in changes() {
                let what = format!("{req:?}");
                let e = failure(&client, req);
                assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{what}");
                assert!(Unanswered::is(&e), "{what}");
                assert!(!WireError::refused(&e), "{what}");
                // For those that show the error as it is.
                assert!(e.to_string().ends_with("may have been done all the same"));
            }
            let e = failure(&client, ControlRequest::Stat { path: "/f".into() });
            assert!(!Unanswered::is(&e), "a question changes nothing");
        }

        #[test]
        fn a_change_the_link_went_down_on_may_have_been_made() {
            for req in changes() {
                let what = format!("{req:?}");
                let client = client_with_peer(no_events(), |mut sock| {
                    read(&mut sock);
                });
                let e = client.call_full(req.clone(), &[]).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::ConnectionReset, "{what}");
                assert!(Unanswered::is(&e), "{what}");
                let e = client.call_full(req, &[]).unwrap_err();
                assert!(!Unanswered::is(&e), "{what}: never sent");
            }
        }

        /// Whatever it gives as the reason: a disk of its own that is on a
        /// network can time out or hang up on it.
        #[test]
        fn a_change_the_peer_refused_was_not_made() {
            for kind in [
                io::ErrorKind::NotFound,
                io::ErrorKind::TimedOut,
                io::ErrorKind::ConnectionReset,
            ] {
                let client = client_with_peer(no_events(), move |mut sock| {
                    while let Some(req_id) = read(&mut sock) {
                        let reply = ControlReply::Err(WireError::from_io(&kind.into()));
                        ControlServerMsg::Response { req_id, reply }
                            .encode(&mut sock)
                            .unwrap();
                    }
                });
                for req in changes() {
                    let what = format!("{req:?}");
                    let e = client.call_full(req, &[]).unwrap_err();
                    assert_eq!(e.kind(), kind, "{what}");
                    assert!(!Unanswered::is(&e), "{what}");
                }
            }
        }
    }
}
